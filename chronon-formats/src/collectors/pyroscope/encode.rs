use std::rc::Rc;
use std::sync::Arc;

use prost::Message as _;
use rustc_hash::{FxHashMap, FxHashSet};

use chronon_process::{FrameInfo, FrameRef};
use chronon_process::{NativeFrame, NativeSymbol};

use crate::collectors::frame_key::{
    intern_frame as intern_frame_key, FrameKeyRef, FrameKeyTable, StringHashCache,
};
use crate::collectors::FrameFilters;

use super::config::ProfileTypeSpec;
use super::error::{PyroscopeError, Result as PyroscopeResult};
use super::proto::{Function, Line, Location, Mapping, Profile, Sample, ValueType};
use super::units::{FrameId, Nanos};
use super::window::WindowSnapshot;

const NANOSECONDS: &str = "nanoseconds";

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

/// Encodes one completed upload window as a self-contained pprof profile.
///
/// Frames are interned into pprof functions and locations, then stacks that resolve
/// to the same sequence of locations are coalesced by summing their sampled time.
pub(super) fn encode_pprof(
    snapshot: &WindowSnapshot,
    spec: ProfileTypeSpec,
) -> PyroscopeResult<Vec<u8>> {
    let mut strings = StringTable::new();
    let sample_type_id = strings.index(spec.sample_type);
    let sample_type = ValueType {
        r#type: sample_type_id.get(),
        unit: strings.index(NANOSECONDS).get(),
    };
    let period_type = sample_type.clone();

    let mut functions: Vec<Function> = Vec::new();
    let mut locations: Vec<Location> = Vec::new();
    let mut function_ids: FxHashMap<FunctionKey, FunctionId> = FxHashMap::default();
    let mut location_ids: FxHashMap<LocationKey, LocationId> = FxHashMap::default();
    let mut frame_to_location: Vec<LocationId> = Vec::with_capacity(snapshot.frames.len());
    for frame in snapshot.frames.iter() {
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

    // Sort by resolved location ids so the same window always encodes to the same
    // bytes, independent of hash-map iteration order.
    let mut sample_weights: FxHashMap<Vec<LocationId>, Nanos> = FxHashMap::default();
    for (stack, weight) in snapshot
        .stacks
        .iter()
        .filter(|(_, weight)| weight.is_positive())
    {
        let locations = stack
            .iter()
            .map(|id| frame_to_location[id.index()])
            .collect();
        *sample_weights.entry(locations).or_default() += *weight;
    }
    let mut samples: Vec<Sample> = sample_weights
        .into_iter()
        .map(|(location_ids, weight)| Sample {
            location_id: location_ids.into_iter().map(LocationId::get).collect(),
            value: vec![weight.get()],
            label: Vec::new(),
        })
        .collect();
    samples.sort_unstable_by(|a, b| a.location_id.cmp(&b.location_id));

    let default_sample_type = sample_type_id.get();
    let profile = Profile {
        sample_type: vec![sample_type],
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

    let mut bytes = Vec::with_capacity(profile.encoded_len());
    profile.encode(&mut bytes).map_err(PyroscopeError::Encode)?;
    Ok(bytes)
}

/// Discards frames unused by a completed window and remaps its stacks to dense ids.
///
/// This keeps each queued window self-contained and prevents the uploader from
/// retaining the collector's full, process-lifetime frame table.
pub(super) fn compact_window(
    frames: &[RemoteFrame],
    stacks: FxHashMap<Vec<FrameId>, Nanos>,
) -> (Vec<RemoteFrame>, FxHashMap<Vec<FrameId>, Nanos>) {
    let mut used: Vec<FrameId> = stacks
        .keys()
        .flatten()
        .copied()
        .collect::<FxHashSet<_>>()
        .into_iter()
        .collect();
    used.sort_unstable();
    let remap: FxHashMap<FrameId, FrameId> = used
        .iter()
        .enumerate()
        .map(|(compact_id, id)| (*id, FrameId(compact_id as u32)))
        .collect();
    let compact_frames = used.iter().map(|id| frames[id.index()].clone()).collect();

    let compact_stacks = stacks
        .into_iter()
        .map(|(mut stack, weight)| {
            for id in &mut stack {
                *id = remap[id];
            }
            (stack, weight)
        })
        .collect();
    (compact_frames, compact_stacks)
}

#[derive(Default)]
struct StringTable {
    indexes: FxHashMap<String, StringId>,
}

impl StringTable {
    fn new() -> Self {
        let mut table = Self::default();
        // pprof requires string_table[0] to be the empty string.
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

    fn into_vec(self) -> Vec<String> {
        let mut values = vec![String::new(); self.indexes.len()];
        for (value, index) in self.indexes {
            values[index.index()] = value;
        }
        values
    }
}

pub(super) struct FrameInterner {
    filters: FrameFilters,
    preprocessor: crate::collectors::stacks::FramePreprocessor,
    full_filenames: bool,
    ids: FrameKeyTable,
    string_hashes: StringHashCache,
    pub(super) frames: Vec<RemoteFrame>,
}

impl FrameInterner {
    pub(super) fn new(filters: FrameFilters, full_filenames: bool) -> Self {
        Self {
            filters,
            preprocessor: crate::collectors::stacks::FramePreprocessor::default(),
            full_filenames,
            ids: FrameKeyTable::new(),
            string_hashes: StringHashCache::default(),
            frames: Vec::with_capacity(256),
        }
    }

    pub(super) fn intern_stack<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        stack: &mut Vec<FrameId>,
    ) -> bool {
        stack.clear();
        for frame in frames {
            if self.preprocessor.skip_frame(self.filters, &frame) {
                continue;
            }
            let id = self.intern_frame(&frame);
            stack.push(id);
        }
        !stack.is_empty()
    }

    fn intern_frame(&mut self, frame: &FrameRef<'_>) -> FrameId {
        let key = match frame {
            FrameRef::Python(frame) => FrameKeyRef::from_python(frame),
            FrameRef::Native(frame) => FrameKeyRef::from_native_frame(frame),
        };
        let frames = &mut self.frames;
        let full_filenames = self.full_filenames;
        let id = intern_frame_key(&mut self.ids, &mut self.string_hashes, &key, || {
            let id = frames.len() as u32;
            frames.push(RemoteFrame::from_frame(frame, full_filenames));
            id
        });
        FrameId(id)
    }
}

#[derive(Clone)]
pub(super) struct RemoteFrame {
    pub(super) name: Arc<str>,
    pub(super) file: Arc<str>,
    pub(super) line: i64,
    pub(super) start_line: i64,
}

impl RemoteFrame {
    fn from_frame(frame: &FrameRef<'_>, full_filenames: bool) -> Self {
        match frame {
            FrameRef::Python(frame) => Self::from_python(frame, full_filenames),
            FrameRef::Native(frame) => Self::from_native(frame, full_filenames),
        }
    }

    fn from_python(frame: &FrameInfo, full_filenames: bool) -> Self {
        Self {
            name: arc_from_rc(&frame.func_name),
            file: arc_display_path(&frame.file_name, frame.basename_start(), full_filenames),
            line: frame.location.line().map_or(0, i64::from),
            start_line: 0,
        }
    }

    fn from_native(frame: &NativeFrame, full_filenames: bool) -> Self {
        match frame.symbol() {
            Some(symbol) => Self::from_native_symbol(symbol, full_filenames),
            None => Self {
                name: Arc::from(FrameRef::Native(frame).display_name().as_ref()),
                file: Arc::from(frame.module_name().unwrap_or("")),
                line: 0,
                start_line: 0,
            },
        }
    }

    fn from_native_symbol(symbol: &NativeSymbol, full_filenames: bool) -> Self {
        let (file, basename) = symbol.file().map_or_else(
            || (symbol.module(), symbol.module_basename_start()),
            |file| (file, symbol.file_basename_start()),
        );
        Self {
            name: arc_from_rc(&symbol.name),
            file: arc_display_path(file, basename, full_filenames),
            line: symbol.line().map_or(0, i64::from),
            start_line: symbol.function_start_line().map_or(0, i64::from),
        }
    }
}

fn arc_from_rc(value: &Rc<str>) -> Arc<str> {
    Arc::from(value.as_ref())
}

fn arc_display_path(value: &str, basename: usize, full: bool) -> Arc<str> {
    if full {
        Arc::from(value)
    } else {
        Arc::from(&value[basename..])
    }
}

#[cfg(test)]
mod tests {
    use chronon_process::{FrameList, LocationInfo};

    use super::super::config::PyroscopeProfileKind;
    use super::super::proto::Profile;
    use super::super::units::{Micros, Nanos};
    use super::super::window::WindowSnapshot;
    use super::*;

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

        let mut interner = FrameInterner::new(FrameFilters::default(), false);
        let stack = FrameList::owned(vec![frame("leaf"), frame("caller")]);
        let mut ids = Vec::new();
        assert!(interner.intern_stack(stack.iter_all(), &mut ids));
        let mut stacks = FxHashMap::default();
        stacks.insert(ids, Nanos(1_000_000));
        let snapshot = WindowSnapshot {
            start: Micros(1_000_000),
            duration: Micros(10_000_000),
            sample_interval: Nanos(1_000_000),
            frames: interner.frames,
            stacks,
            sample_count: 1,
        };

        let bytes = encode_pprof(&snapshot, PyroscopeProfileKind::ProcessCpu.spec()).unwrap();
        let profile = Profile::decode(bytes.as_slice()).unwrap();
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
    fn encoder_coalesces_stacks_with_the_same_emitted_locations() {
        let duplicate = RemoteFrame {
            name: Arc::from("work"),
            file: Arc::from("app.py"),
            line: 7,
            start_line: 0,
        };
        let mut stacks = FxHashMap::default();
        stacks.insert(vec![FrameId(0)], Nanos(10));
        stacks.insert(vec![FrameId(1)], Nanos(20));
        let snapshot = WindowSnapshot {
            start: Micros(1),
            duration: Micros(1),
            sample_interval: Nanos(1),
            frames: vec![duplicate.clone(), duplicate],
            stacks,
            sample_count: 2,
        };

        let bytes = encode_pprof(&snapshot, PyroscopeProfileKind::Wall.spec()).unwrap();
        let profile = Profile::decode(bytes.as_slice()).unwrap();

        assert_eq!(profile.sample.len(), 1);
        assert_eq!(profile.sample[0].value, vec![30]);
    }
}
