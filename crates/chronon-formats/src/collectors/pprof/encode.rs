//! Deterministic translation from interned Chronon stacks to pprof protobuf data.
//!
//! Chronon frame IDs are zero-based and scoped to an input frame table. The
//! pprof wire format instead uses one-based function and location IDs, with zero
//! reserved for absence. Encoding performs that translation, coalesces stacks
//! that resolve to the same emitted locations, and sorts samples so hash-table
//! iteration cannot change the resulting protobuf bytes.

#[cfg(any(feature = "pyroscope", test))]
use chronon_model::TraceContext;
use prost::Message as _;
use rustc_hash::FxHashMap;

use super::frames::ProfileFrame;
#[cfg(any(feature = "pyroscope", test))]
use super::proto::Label;
use super::proto::{Function, Line, Location, Mapping, Profile, Sample, ValueType};
use super::stacks::StackTable;
use super::units::Nanos;
#[cfg(any(feature = "pyroscope", test))]
use super::weighted::{StackWeights, WeightedStacks};

const NANOSECONDS: &str = "nanoseconds";
const SAMPLES: &str = "samples";
const COUNT: &str = "count";

/// Local counts produce `[count, nanoseconds]`; Pyroscope weights produce `[nanoseconds]`.
pub(crate) enum ProfileStacks<'a> {
    Counted(&'a StackTable),
    #[cfg(any(feature = "pyroscope", test))]
    Weighted(&'a WeightedStacks),
}

/// Borrowed aggregates; stack frame IDs index `frames`.
pub(crate) struct ProfileData<'a> {
    /// Profile start in microseconds since the Unix epoch.
    pub(crate) start: super::units::Micros,
    pub(crate) duration: super::units::Micros,
    pub(crate) sample_interval: Nanos,
    pub(crate) frames: &'a [ProfileFrame],
    pub(crate) stacks: ProfileStacks<'a>,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct StringId(i64);

impl StringId {
    fn get(self) -> i64 {
        self.0
    }

    fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct FunctionId(u64);

impl FunctionId {
    fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
struct LocationId(u64);

impl LocationId {
    fn get(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct FunctionKey {
    name: StringId,
    filename: StringId,
    start_line: i64,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct LocationKey {
    function_id: FunctionId,
    line: i64,
}

/// Pprof tables plus the location ID corresponding to each input frame.
struct ResolvedFrames {
    functions: Vec<Function>,
    locations: Vec<Location>,
    frame_to_location: Vec<LocationId>,
}

/// Saturating aggregate for stacks that collapse to one emitted location path.
#[derive(Default)]
struct SampleTotals {
    count: i64,
    weight: Nanos,
}

/// Encodes one self-contained pprof profile.
///
/// Frames are interned into pprof functions and locations, then stacks that resolve
/// to the same sequence of locations are coalesced by summing their sampled time.
/// Local profiles store `[count, nanoseconds]`; Pyroscope profiles store only
/// `[nanoseconds]`. Nonpositive stack weights are omitted. Samples are sorted by
/// location IDs so hash iteration cannot change the encoded bytes. The encoder
/// emits one synthetic mapping because input frames are already symbolized and
/// therefore do not retain raw executable mappings or ASLR-dependent addresses.
pub(crate) fn encode_pprof(snapshot: ProfileData<'_>, sample_type: &'static str) -> Vec<u8> {
    let mut strings = StringTable::new();
    let sample_type_id = strings.index(sample_type);
    let sample_type = ValueType {
        r#type: sample_type_id.get(),
        unit: strings.index(NANOSECONDS).get(),
    };
    let period_type = sample_type.clone();
    let include_sample_count = matches!(snapshot.stacks, ProfileStacks::Counted(_));
    let mut sample_types = Vec::with_capacity(usize::from(include_sample_count) + 1);
    if include_sample_count {
        sample_types.push(ValueType {
            r#type: strings.index(SAMPLES).get(),
            unit: strings.index(COUNT).get(),
        });
    }
    sample_types.push(sample_type);

    let ResolvedFrames {
        functions,
        locations,
        frame_to_location,
    } = resolve_frames(snapshot.frames, &mut strings);
    let mut samples = match snapshot.stacks {
        ProfileStacks::Counted(stacks) => {
            build_counted_samples(stacks, &frame_to_location, snapshot.sample_interval)
        }
        #[cfg(any(feature = "pyroscope", test))]
        ProfileStacks::Weighted(stacks) => {
            let mut samples: Vec<_> =
                build_weighted_samples(&stacks.unlabelled, &frame_to_location, &[]).collect();
            // Sorted so label strings get the same table indexes on every run.
            let mut span_stacks: Vec<_> = stacks.by_span.iter().collect();
            span_stacks.sort_unstable_by_key(|(span, _)| **span);
            for (span, stacks) in span_stacks {
                let labels = span_labels(*span, &mut strings);
                samples.extend(build_weighted_samples(stacks, &frame_to_location, &labels));
            }
            samples
        }
    };
    samples.sort_unstable_by(|a, b| {
        a.location_id.cmp(&b.location_id).then_with(|| {
            let (a, b) = (a.label.iter(), b.label.iter());
            a.map(|label| label.str).cmp(b.map(|label| label.str))
        })
    });

    let default_sample_type = sample_type_id.get();
    let profile = Profile {
        sample_type: sample_types,
        sample: samples,
        mapping: vec![Mapping {
            id: 1,
            memory_start: 0,
            memory_limit: 0,
            file_offset: 0,
            filename: 0,
            build_id: 0,
            has_functions: true,
            has_filenames: true,
            has_line_numbers: true,
            has_inline_frames: false,
        }],
        location: locations,
        function: functions,
        string_table: strings.into_vec(),
        drop_frames: 0,
        keep_frames: 0,
        time_nanos: snapshot.start.as_nanos().get(),
        duration_nanos: snapshot.duration.as_nanos().get(),
        period_type: Some(period_type),
        period: snapshot.sample_interval.get(),
        comment: Vec::new(),
        default_sample_type,
    };

    profile.encode_to_vec()
}

/// Build pprof function and location tables for the input frame table.
///
/// Equal `(name, filename, start_line)` tuples share a function. Equal
/// `(function, line)` tuples share a location. The returned translation remains
/// indexed by the original [`super::units::FrameId`] values.
fn resolve_frames(frames: &[ProfileFrame], strings: &mut StringTable) -> ResolvedFrames {
    let mut functions = Vec::new();
    let mut locations = Vec::new();
    let mut function_ids: FxHashMap<FunctionKey, FunctionId> = FxHashMap::default();
    let mut location_ids: FxHashMap<LocationKey, LocationId> = FxHashMap::default();
    let mut frame_to_location = Vec::with_capacity(frames.len());
    for frame in frames {
        let name = strings.index(&frame.name);
        let filename = strings.index(&frame.file);
        let function_id = *function_ids
            .entry(FunctionKey {
                name,
                filename,
                start_line: frame.start_line,
            })
            .or_insert_with(|| {
                let id = FunctionId(functions.len() as u64 + 1);
                functions.push(Function {
                    id: id.get(),
                    name: name.get(),
                    // system_name is the raw/mangled linker symbol; we have no mangled
                    // form, so leave it empty rather than duplicating the display name.
                    system_name: 0,
                    filename: filename.get(),
                    start_line: frame.start_line,
                });
                id
            });
        let location_id = *location_ids
            .entry(LocationKey {
                function_id,
                line: frame.line,
            })
            .or_insert_with(|| {
                let id = LocationId(locations.len() as u64 + 1);
                locations.push(Location {
                    id: id.get(),
                    mapping_id: 1,
                    // Frames are already symbolized (mapping.has_functions = true), so
                    // the raw PC is redundant and, being ASLR-varying, only fragments
                    // the server's cross-run location dedup. Emit 0 like the reference SDK.
                    address: 0,
                    line: vec![Line {
                        function_id: function_id.get(),
                        line: frame.line,
                    }],
                    is_folded: false,
                });
                id
            });
        frame_to_location.push(location_id);
    }

    ResolvedFrames {
        functions,
        locations,
        frame_to_location,
    }
}

/// Build local samples with exact count and sampled-time values.
fn build_counted_samples(
    stacks: &StackTable,
    frame_to_location: &[LocationId],
    sample_interval: Nanos,
) -> Vec<Sample> {
    let stacks = stacks.iter(sample_interval.get());
    let mut sample_totals: FxHashMap<Vec<u64>, SampleTotals> =
        FxHashMap::with_capacity_and_hasher(stacks.len(), Default::default());
    for (frames, count, weight) in stacks {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        let weight = Nanos(weight);
        if !weight.is_positive() {
            continue;
        }
        let locations = frames
            .iter()
            .map(|id| frame_to_location[id.index()].get())
            .collect();
        let totals = sample_totals.entry(locations).or_default();
        totals.count = totals.count.saturating_add(count);
        totals.weight += weight;
    }
    sample_totals
        .into_iter()
        .map(|(location_ids, totals)| Sample {
            location_id: location_ids,
            value: vec![totals.count, totals.weight.get()],
            label: Vec::new(),
        })
        .collect()
}

/// Build time-only samples for Pyroscope, coalescing equal emitted locations.
#[cfg(any(feature = "pyroscope", test))]
fn build_weighted_samples<'a>(
    stacks: &StackWeights,
    frame_to_location: &[LocationId],
    labels: &'a [Label],
) -> impl Iterator<Item = Sample> + 'a {
    let mut sample_weights: FxHashMap<Vec<u64>, Nanos> = FxHashMap::default();
    for (frames, &weight) in stacks {
        if !weight.is_positive() {
            continue;
        }
        let locations = frames
            .iter()
            .map(|id| frame_to_location[id.index()].get())
            .collect();
        *sample_weights.entry(locations).or_default() += weight;
    }
    sample_weights
        .into_iter()
        .map(move |(location_ids, weight)| Sample {
            location_id: location_ids,
            value: vec![weight.get()],
            label: labels.to_vec(),
        })
}

/// The labels Pyroscope stores per sample to link profiles to traces.
#[cfg(any(feature = "pyroscope", test))]
fn span_labels(span: TraceContext, strings: &mut StringTable) -> [Label; 2] {
    let span_id = format!("{:016x}", u64::from_be_bytes(span.span_id));
    let trace_id = format!("{:032x}", u128::from_be_bytes(span.trace_id));
    [("span_id", span_id), ("trace_id", trace_id)].map(|(key, value)| Label {
        key: strings.index(key).get(),
        str: strings.index(&value).get(),
        ..Label::default()
    })
}

/// Deduplicated pprof strings with the required empty value at index zero.
#[derive(Default)]
struct StringTable {
    indexes: FxHashMap<String, StringId>,
}

impl StringTable {
    fn new() -> Self {
        let mut table = Self::default();
        table.indexes.insert(String::new(), StringId(0));
        table
    }

    fn index(&mut self, value: &str) -> StringId {
        if let Some(index) = self.indexes.get(value) {
            return *index;
        }
        let index = StringId(self.indexes.len() as i64);
        self.indexes.insert(value.to_string(), index);
        index
    }

    /// Materialize strings in wire-index order, independent of hash iteration.
    fn into_vec(self) -> Vec<String> {
        let mut values = vec![String::new(); self.indexes.len()];
        for (value, index) in self.indexes {
            values[index.index()] = value;
        }
        values
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chronon_model::{FrameInfo, FrameList, LocationInfo};

    use super::super::frames::{FrameInterner, ProfileFrame};
    use super::super::proto::Profile;
    use super::super::stacks::StackTable;
    use super::super::units::{FrameId, Micros, Nanos};
    use super::*;
    use crate::collectors::FrameFilters;

    fn frame(func: &str) -> FrameInfo {
        FrameInfo {
            file_name: "app.py".into(),
            location: LocationInfo {
                lineno: 7,
                end_lineno: 7,
                column: 0,
                end_column: 0,
            },
            func_name: func.into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }
    }

    #[test]
    fn pprof_encoder_emits_pyroscope_profile_contract() {
        use super::super::proto::{Function, Line, Location, Mapping, Sample, ValueType};

        // GIVEN
        let mut interner = FrameInterner::new(FrameFilters::default(), false);
        let stack = FrameList::owned(vec![frame("leaf"), frame("caller")]);
        let mut ids = Vec::new();
        assert!(interner.intern_stack(&stack, None, &mut ids));
        let mut stacks = WeightedStacks::default();
        stacks.add(&ids, None, Nanos(1_000_000));
        let frames = interner.frames;
        let snapshot = ProfileData {
            start: Micros(1_000_000),
            duration: Micros(10_000_000),
            sample_interval: Nanos(1_000_000),
            frames: &frames,
            stacks: ProfileStacks::Weighted(&stacks),
        };

        // WHEN
        let bytes = encode_pprof(snapshot, "cpu");
        let profile = Profile::decode(bytes.as_slice()).unwrap();

        // THEN
        assert_eq!(
            profile,
            Profile {
                sample_type: vec![ValueType { r#type: 1, unit: 2 }],
                sample: vec![Sample {
                    location_id: vec![1, 2],
                    value: vec![1_000_000],
                    label: Vec::new(),
                }],
                mapping: vec![Mapping {
                    id: 1,
                    memory_start: 0,
                    memory_limit: 0,
                    file_offset: 0,
                    filename: 0,
                    build_id: 0,
                    has_functions: true,
                    has_filenames: true,
                    has_line_numbers: true,
                    has_inline_frames: false,
                }],
                location: vec![
                    Location {
                        id: 1,
                        mapping_id: 1,
                        address: 0,
                        line: vec![Line {
                            function_id: 1,
                            line: 7,
                        }],
                        is_folded: false,
                    },
                    Location {
                        id: 2,
                        mapping_id: 1,
                        address: 0,
                        line: vec![Line {
                            function_id: 2,
                            line: 7,
                        }],
                        is_folded: false,
                    },
                ],
                function: vec![
                    Function {
                        id: 1,
                        name: 3,
                        system_name: 0,
                        filename: 4,
                        start_line: 0,
                    },
                    Function {
                        id: 2,
                        name: 5,
                        system_name: 0,
                        filename: 4,
                        start_line: 0,
                    },
                ],
                string_table: vec![
                    String::new(),
                    "cpu".to_string(),
                    "nanoseconds".to_string(),
                    "leaf".to_string(),
                    "app.py".to_string(),
                    "caller".to_string(),
                ],
                drop_frames: 0,
                keep_frames: 0,
                time_nanos: 1_000_000_000,
                duration_nanos: 10_000_000_000,
                period_type: Some(ValueType { r#type: 1, unit: 2 }),
                period: 1_000_000,
                comment: Vec::new(),
                default_sample_type: 1,
            }
        );
    }

    #[test]
    fn encoder_coalesces_exact_counts_when_sampled_time_saturates() {
        // GIVEN
        let duplicate = ProfileFrame {
            name: Arc::from("work"),
            file: Arc::from("app.py"),
            line: 7,
            start_line: 0,
        };
        let interval = Nanos(i64::MAX);
        let mut stacks = StackTable::new();
        let first = stacks.intern(&[FrameId(0)]);
        let second = stacks.intern(&[FrameId(1)]);
        stacks.record(first, 2);
        stacks.record(second, 3);
        let frames = vec![duplicate.clone(), duplicate];
        let snapshot = ProfileData {
            start: Micros(1),
            duration: Micros(1),
            sample_interval: interval,
            frames: &frames,
            stacks: ProfileStacks::Counted(&stacks),
        };

        // WHEN
        let bytes = encode_pprof(snapshot, "wall");
        let profile = Profile::decode(bytes.as_slice()).unwrap();

        // THEN
        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![5, i64::MAX]);
    }

    #[test]
    fn weighted_samples_carry_span_labels() {
        // GIVEN
        let frames = vec![ProfileFrame {
            name: Arc::from("work"),
            file: Arc::from("app.py"),
            line: 7,
            start_line: 0,
        }];
        let span = TraceContext {
            trace_id: [0x11; 16],
            span_id: [0x0a; 8],
        };
        let mut stacks = WeightedStacks::default();
        stacks.add(&[FrameId(0)], None, Nanos(1));
        stacks.add(&[FrameId(0)], Some(span), Nanos(1));
        let snapshot = ProfileData {
            start: Micros(1),
            duration: Micros(1),
            sample_interval: Nanos(1),
            frames: &frames,
            stacks: ProfileStacks::Weighted(&stacks),
        };

        // WHEN
        let bytes = encode_pprof(snapshot, "cpu");
        let profile = Profile::decode(bytes.as_slice()).unwrap();

        // THEN
        let string = |id: i64| profile.string_table[id as usize].as_str();
        let labels: Vec<Vec<_>> = profile
            .sample
            .iter()
            .map(|sample| {
                let labels = sample.label.iter();
                labels
                    .map(|label| (string(label.key), string(label.str)))
                    .collect()
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                vec![],
                vec![
                    ("span_id", "0a0a0a0a0a0a0a0a"),
                    ("trace_id", "11111111111111111111111111111111"),
                ],
            ]
        );
    }
}
