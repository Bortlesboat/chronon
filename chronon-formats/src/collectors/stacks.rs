//! Shared stack aggregation for collapsed-format collectors.
//!
//! Both flamegraph and stackcollapse collectors need to aggregate identical
//! stacks and produce `"frame1;frame2;...;frameN" -> count` mappings. This
//! module provides the common data structures for that.

use std::hash::{BuildHasher, Hasher};
use std::rc::Rc;

use hashbrown::HashTable;
use rustc_hash::{FxBuildHasher, FxHashMap};

use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::opcode_labels::OpcodeLabels;
use super::utils::{RcStrPtrCache, StringHashCache};

const FRAME_BUF_CAPACITY: usize = 32;

/// Returns true for any frame whose file is part of the stdlib importlib package.
///
/// Matches the frozen `importlib` bootstrap modules
/// (`<frozen importlib._bootstrap>`, `<frozen importlib._bootstrap_external>`)
/// and any path that lives inside an `importlib/` directory. Both checks use
/// word boundaries: unrelated names like `<frozen importlib_resources>`,
/// `<frozen importlib.user_module>`, or `/home/me/importlibrary/foo.py` are
/// preserved. Synthetic frames (`file_name == "~"`) never match, so
/// `<import …>` frames emitted by `--track-imports` survive this filter.
#[inline]
#[must_use]
pub fn is_importlib_frame(file: &str) -> bool {
    if let Some(rest) = file.strip_prefix("<frozen importlib") {
        // CPython only emits two frozen submodules under this prefix:
        // `_bootstrap` and `_bootstrap_external`. Restrict the dotted-branch
        // to those exact names so future or third-party freezes named like
        // `<frozen importlib.user_module>` aren't silently dropped. The bare
        // `<frozen importlib>` form (closing `>`) also matches.
        return rest == ">"
            || rest.starts_with("._bootstrap>")
            || rest.starts_with("._bootstrap_external>");
    }
    // Match path components rather than substrings to avoid hitting things
    // like `/home/me/importlibrary/foo.py`.
    let bytes = file.as_bytes();
    let needle = b"importlib/";
    bytes
        .windows(needle.len())
        .enumerate()
        .any(|(i, w)| w == needle && (i == 0 || bytes[i - 1] == b'/'))
}

/// Per-collector filter knobs applied while iterating frames.
///
/// `Default` is "filter nothing"; collectors flip individual fields based on
/// CLI flags before recording.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameFilters {
    /// Drop native frames marked as Python runtime internals.
    pub python_runtime: bool,
    /// Drop importlib bootstrap frames (synthetic `<import …>` frames pass through).
    pub importlib: bool,
}

impl FrameFilters {
    /// True iff this frame should be dropped under the current filter set.
    /// Synthetic frames (e.g. `<import …>`) always pass through.
    #[inline]
    pub fn skip_frame(&self, frame: &FrameRef<'_>) -> bool {
        skip_frame_with_importlib(*self, frame, |file_name| {
            is_importlib_frame(file_name.as_ref())
        })
    }
}

#[inline]
fn skip_frame_with_importlib(
    filters: FrameFilters,
    frame: &FrameRef<'_>,
    mut is_importlib: impl FnMut(&Rc<str>) -> bool,
) -> bool {
    match frame {
        FrameRef::Python(pf) => {
            filters.importlib && !pf.is_synthetic() && is_importlib(&pf.file_name)
        }
        FrameRef::Native(nf) => {
            filters.python_runtime && matches!(nf.symbol.as_ref(), Some(s) if s.should_ignore)
        }
    }
}

/// Caps [`ImportlibFrameCache`]. Code-object-cache generation changes re-read
/// the same filenames into fresh `Rc<str>` allocations, so without a bound the
/// pointer-keyed map grows for the whole run. On overflow we clear and rebuild;
/// each entry is a pure function of the filename, so the only cost is re-scanning.
const IMPORTLIB_CACHE_CAP: usize = 4096;

/// Memoizes [`is_importlib_frame`] per filename, keyed by `Rc<str>` pointer so
/// repeated frames skip the path scan.
#[derive(Default)]
pub(crate) struct ImportlibFrameCache {
    map: RcStrPtrCache<bool>,
}

impl ImportlibFrameCache {
    /// Same verdict as [`FrameFilters::skip_frame`], but memoized per filename.
    #[inline]
    pub(crate) fn skip_frame(&mut self, filters: FrameFilters, frame: &FrameRef<'_>) -> bool {
        skip_frame_with_importlib(filters, frame, |file_name| {
            self.is_importlib_frame(file_name)
        })
    }

    #[inline]
    fn is_importlib_frame(&mut self, file_name: &Rc<str>) -> bool {
        if let Some(decision) = self.map.get(file_name) {
            return *decision;
        }
        if self.map.len() >= IMPORTLIB_CACHE_CAP {
            self.map.clear();
        }
        *self.map.get_or_insert_with(file_name, is_importlib_frame)
    }
}

#[derive(Clone)]
pub(crate) enum FrameData {
    Python {
        func_name: Rc<str>,
        file_name: Rc<str>,
        basename_start: usize,
        lineno: i32,
        is_synthetic: bool,
    },
    Native {
        func_name: Rc<str>,
        module: Rc<str>,
        basename_start: usize,
        line: Option<i32>,
    },
    Unsymbolized {
        pc: u64,
    },
}

impl FrameData {
    fn matches_frame(&self, other: &FrameRef<'_>, full_filenames: bool) -> bool {
        match (self, other) {
            (
                Self::Python {
                    func_name,
                    file_name,
                    basename_start,
                    lineno,
                    is_synthetic,
                },
                FrameRef::Python(frame),
            ) => {
                (Rc::ptr_eq(func_name, &frame.func_name) || func_name == &frame.func_name)
                    && (Rc::ptr_eq(file_name, &frame.file_name) || file_name == &frame.file_name)
                    && *basename_start
                        == if full_filenames {
                            0
                        } else {
                            frame.basename_start
                        }
                    && *lineno == frame.location.lineno
                    && *is_synthetic == frame.is_synthetic()
            }
            (
                Self::Native {
                    func_name,
                    module,
                    basename_start,
                    line,
                },
                FrameRef::Native(NativeFrame {
                    symbol: Some(symbol),
                    ..
                }),
            ) => {
                (Rc::ptr_eq(func_name, &symbol.name) || func_name == &symbol.name)
                    && (Rc::ptr_eq(module, &symbol.module) || module == &symbol.module)
                    && *basename_start
                        == if full_filenames {
                            0
                        } else {
                            symbol.module_basename_start
                        }
                    && *line == symbol.line.and_then(|line| i32::try_from(line).ok())
            }
            (Self::Unsymbolized { pc }, FrameRef::Native(frame)) => {
                frame.symbol.is_none() && *pc == frame.pc
            }
            _ => false,
        }
    }
}

struct StackSlot {
    frames: Vec<FrameData>,
    count: u64,
    hash: u64,
}

impl FrameData {
    #[inline]
    pub(crate) fn write_collapsed(&self, buf: &mut String) {
        match self {
            FrameData::Python {
                func_name,
                file_name,
                basename_start,
                lineno,
                is_synthetic,
            } => {
                let basename = &file_name[*basename_start..];
                crate::output::formatting::write_python_frame_collapsed(
                    func_name,
                    basename,
                    *lineno,
                    *is_synthetic,
                    buf,
                );
            }
            FrameData::Native {
                func_name,
                module,
                basename_start,
                line,
            } => {
                let basename = &module[*basename_start..];
                crate::output::formatting::write_native_frame_collapsed(
                    func_name, basename, *line, buf,
                );
            }
            FrameData::Unsymbolized { pc } => {
                let _ = crate::collectors::utils::write_unknown_pc_name(buf, *pc);
            }
        }
    }
}

pub(crate) struct StackCounts {
    stacks: HashTable<StackSlot>,
    frame_buf: Vec<FrameData>,
    importlib_cache: ImportlibFrameCache,
    string_hashes: StringHashCache,
    full_filenames: bool,
}

impl StackCounts {
    pub(crate) fn new() -> Self {
        Self {
            stacks: HashTable::with_capacity(4096),
            frame_buf: Vec::with_capacity(FRAME_BUF_CAPACITY),
            importlib_cache: ImportlibFrameCache::default(),
            string_hashes: StringHashCache::default(),
            full_filenames: false,
        }
    }

    pub(crate) fn set_full_filenames(&mut self, full_filenames: bool) {
        self.full_filenames = full_filenames;
    }

    #[inline]
    fn push_python_frame(&mut self, f: &FrameInfo) {
        self.frame_buf.push(FrameData::Python {
            func_name: f.func_name.clone(),
            file_name: f.file_name.clone(),
            basename_start: if self.full_filenames {
                0
            } else {
                f.basename_start
            },
            lineno: f.location.lineno,
            is_synthetic: f.is_synthetic(),
        });
    }

    #[inline]
    fn push_native_frame(&mut self, nf: &NativeFrame) {
        if let Some(ref sym) = nf.symbol {
            let basename_start = if self.full_filenames {
                0
            } else {
                sym.module_basename_start
            };
            self.frame_buf.push(FrameData::Native {
                func_name: sym.name.clone(),
                module: sym.module.clone(),
                basename_start,
                line: sym.line.and_then(|line| i32::try_from(line).ok()),
            });
        } else {
            self.frame_buf.push(FrameData::Unsymbolized { pc: nf.pc });
        }
    }

    #[inline]
    fn collect_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) {
        self.frame_buf.clear();
        for frame_ref in frames {
            if self.importlib_cache.skip_frame(filters, &frame_ref) {
                continue;
            }
            match frame_ref {
                FrameRef::Python(pf) => self.push_python_frame(pf),
                FrameRef::Native(nf) => self.push_native_frame(nf),
            }
        }
    }

    #[inline]
    fn frame_list_hash<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) -> Option<u64> {
        let mut hasher = FxBuildHasher.build_hasher();
        let mut seen = false;
        for frame in frames {
            if self.importlib_cache.skip_frame(filters, &frame) {
                continue;
            }
            seen = true;
            match frame {
                FrameRef::Python(frame) => {
                    hasher.write_u8(0);
                    hasher.write_u64(self.string_hashes.hash_str(&frame.func_name));
                    hasher.write_u64(self.string_hashes.hash_str(&frame.file_name));
                    hasher.write_usize(if self.full_filenames {
                        0
                    } else {
                        frame.basename_start
                    });
                    hasher.write_i32(frame.location.lineno);
                    hasher.write_u8(u8::from(frame.is_synthetic()));
                }
                FrameRef::Native(frame) => match &frame.symbol {
                    Some(symbol) => {
                        hasher.write_u8(1);
                        hasher.write_u64(self.string_hashes.hash_str(&symbol.name));
                        hasher.write_u64(self.string_hashes.hash_str(&symbol.module));
                        hasher.write_usize(if self.full_filenames {
                            0
                        } else {
                            symbol.module_basename_start
                        });
                        let line = symbol.line.and_then(|line| i32::try_from(line).ok());
                        hasher.write_i32(line.unwrap_or(i32::MIN));
                        hasher.write_u8(u8::from(line.is_some()));
                    }
                    None => {
                        hasher.write_u8(2);
                        hasher.write_u64(frame.pc);
                    }
                },
            }
        }
        seen.then(|| hasher.finish())
    }

    /// Returns true if the sample was recorded (or aggregated into an
    /// existing entry). Returns false when every frame was filtered out, so
    /// callers can avoid inflating their `sample_count` with empty samples.
    #[inline]
    #[must_use]
    pub(crate) fn record_frame_list(
        &mut self,
        frame_list: &FrameList,
        filters: FrameFilters,
        opcode_labels: Option<&OpcodeLabels>,
    ) -> bool {
        self.record_frame_list_count(frame_list, filters, opcode_labels, 1) != 0
    }

    #[inline]
    #[must_use]
    pub(crate) fn record_frame_list_count(
        &mut self,
        frame_list: &FrameList,
        filters: FrameFilters,
        opcode_labels: Option<&OpcodeLabels>,
        count: u64,
    ) -> u64 {
        if count == 0 || frame_list.is_empty() {
            return 0;
        }

        let hash = if let Some(labels) = opcode_labels {
            self.frame_list_hash(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filters,
            )
        } else {
            self.frame_list_hash(frame_list.iter_all_flamegraph_order(), filters)
        };
        let Some(hash) = hash else { return 0 };
        let full_filenames = self.full_filenames;
        let stacks = &mut self.stacks;
        let importlib_cache = &mut self.importlib_cache;
        if let Some(slot) = stacks.find_mut(hash, |slot| {
            stack_matches_frame_list(
                &slot.frames,
                frame_list,
                filters,
                opcode_labels,
                full_filenames,
                importlib_cache,
            )
        }) {
            slot.count += count;
            return count;
        }

        if let Some(labels) = opcode_labels {
            self.collect_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filters,
            );
        } else {
            self.collect_frames(frame_list.iter_all_flamegraph_order(), filters);
        }
        let frames = std::mem::replace(&mut self.frame_buf, Vec::with_capacity(FRAME_BUF_CAPACITY));
        self.stacks.insert_unique(
            hash,
            StackSlot {
                frames,
                count,
                hash,
            },
            |slot| slot.hash,
        );
        count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.stacks.is_empty()
    }

    pub(crate) fn to_collapsed_counts(&self) -> FxHashMap<String, u64> {
        let mut result = FxHashMap::with_capacity_and_hasher(self.stacks.len(), FxBuildHasher);
        let mut buf = String::with_capacity(4096);

        for slot in &self.stacks {
            for (i, frame) in slot.frames.iter().enumerate() {
                if i > 0 {
                    buf.push(';');
                }
                frame.write_collapsed(&mut buf);
            }
            *result.entry(buf.clone()).or_insert(0) += slot.count;
            buf.clear();
        }

        result
    }

    #[cfg(test)]
    pub(crate) fn into_collapsed_counts(self) -> FxHashMap<String, u64> {
        self.to_collapsed_counts()
    }
}

fn stack_matches_frame_list(
    stored: &[FrameData],
    frame_list: &FrameList,
    filters: FrameFilters,
    opcode_labels: Option<&OpcodeLabels>,
    full_filenames: bool,
    importlib_cache: &mut ImportlibFrameCache,
) -> bool {
    let frames = frame_list.iter_all_flamegraph_order();
    match opcode_labels {
        Some(labels) => stack_matches_frames(
            stored,
            labels.expand_flamegraph(frames),
            filters,
            full_filenames,
            importlib_cache,
        ),
        None => stack_matches_frames(stored, frames, filters, full_filenames, importlib_cache),
    }
}

fn stack_matches_frames<'a>(
    stored: &[FrameData],
    frames: impl Iterator<Item = FrameRef<'a>>,
    filters: FrameFilters,
    full_filenames: bool,
    importlib_cache: &mut ImportlibFrameCache,
) -> bool {
    let mut stored = stored.iter();
    for frame in frames {
        if importlib_cache.skip_frame(filters, &frame) {
            continue;
        }
        if !stored
            .next()
            .is_some_and(|data| data.matches_frame(&frame, full_filenames))
        {
            return false;
        }
    }
    stored.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_unwind::native::{
        HybridFrame, HybridStack, NativeSymbol, NativeSymbolFlags, SourceLocation,
    };
    use chronon_unwind::types::{FrameInfo, LocationInfo};

    fn make_frame(func: &str, file: &str, lineno: i32) -> FrameInfo {
        FrameInfo::new(
            file,
            LocationInfo {
                lineno,
                end_lineno: lineno,
                column: 0,
                end_column: 0,
            },
            func,
            None,
            false,
        )
    }

    fn make_frame_list(frames: &[FrameInfo]) -> chronon_unwind::types::FrameList {
        chronon_unwind::types::FrameList::owned(frames.to_vec())
    }

    fn make_native_frame_list(line: u32) -> FrameList {
        let frame = NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(
                NativeSymbol::with_flags(
                    "native",
                    SourceLocation {
                        line: Some(line),
                        ..SourceLocation::default()
                    },
                    "libexample.so",
                    0,
                    NativeSymbolFlags::default(),
                )
                .into(),
            ),
            is_python_runtime: false,
        };
        FrameList::from_hybrid(HybridStack::with_frames(vec![HybridFrame::Native(frame)]))
    }

    #[test]
    fn is_importlib_frame_matches_expected_inputs() {
        for matches in [
            "<frozen importlib._bootstrap>",
            "<frozen importlib._bootstrap_external>",
            "<frozen importlib>",
            "importlib/_bootstrap.py",
            "/usr/lib/python3.15/importlib/_bootstrap_external.py",
            "/srv/py/importlib/util.py",
        ] {
            assert!(is_importlib_frame(matches), "expected match: {matches}");
        }
    }

    #[test]
    fn is_importlib_frame_preserves_lookalikes_and_synthetics() {
        // Synthetic frames (`~`), lookalike frozen prefixes (importlib_resources),
        // non-bootstrap dotted frozen modules, and lookalike paths must survive
        // so `<import …>` markers and user code aren't accidentally dropped.
        for preserved in [
            "~",
            "<frozen importlib_resources>",
            "<frozen importlib_metadata>",
            "<frozen importlibrary>",
            "<frozen importlib.util>",
            "<frozen importlib.user_module>",
            "/home/me/importlibrary/foo.py",
            "/srv/myimportlib/x.py",
            "app/main.py",
        ] {
            assert!(!is_importlib_frame(preserved), "must preserve: {preserved}");
        }
    }

    #[test]
    fn test_new_is_empty() {
        // GIVEN
        let counts = StackCounts::new();

        // WHEN / THEN
        assert!(counts.is_empty());
    }

    #[test]
    fn test_record_single_frame_list() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frames = vec![make_frame("func_a", "a.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        assert!(counts.record_frame_list(&frame_list, FrameFilters::default(), None));

        // THEN
        assert!(!counts.is_empty());
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(collapsed.len(), 1);
        let (stack, &count) = collapsed.iter().next().unwrap();
        assert_eq!(count, 1);
        assert!(stack.contains("func_a"));
    }

    #[test]
    fn test_identical_stacks_aggregate() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frames = vec![make_frame("func_a", "a.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        for _ in 0..50 {
            assert!(counts.record_frame_list(&frame_list, FrameFilters::default(), None));
        }

        // THEN
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(collapsed.len(), 1);
        let &count = collapsed.values().next().unwrap();
        assert_eq!(count, 50);
    }

    #[test]
    fn repeated_filtered_stacks_use_the_same_visible_key() {
        let mut counts = StackCounts::new();
        let frames = vec![
            make_frame(
                "bootstrap",
                "/usr/lib/python3.15/importlib/_bootstrap.py",
                1,
            ),
            make_frame("main", "/srv/app.py", 2),
        ];
        let frame_list = make_frame_list(&frames);
        let filters = FrameFilters {
            importlib: true,
            ..FrameFilters::default()
        };

        assert!(counts.record_frame_list(&frame_list, filters, None));
        assert!(counts.record_frame_list(&frame_list, filters, None));

        assert_eq!(counts.stacks.len(), 1);
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(collapsed.values().next(), Some(&2));
        assert!(collapsed.keys().next().unwrap().contains("main"));
        assert!(!collapsed.keys().next().unwrap().contains("bootstrap"));
    }

    #[test]
    fn test_distinct_stacks_separate() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frames_a = vec![make_frame("func_a", "a.py", 1)];
        let frames_b = vec![make_frame("func_b", "b.py", 2)];

        // WHEN
        assert!(counts.record_frame_list(
            &make_frame_list(&frames_a),
            FrameFilters::default(),
            None
        ));
        assert!(counts.record_frame_list(
            &make_frame_list(&frames_b),
            FrameFilters::default(),
            None
        ));

        // THEN
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(collapsed.len(), 2);
        for &count in collapsed.values() {
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn test_collapsed_format_semicolons() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frames = vec![
            make_frame("outer", "outer.py", 1),
            make_frame("middle", "middle.py", 2),
            make_frame("inner", "inner.py", 3),
        ];

        // WHEN
        assert!(counts.record_frame_list(&make_frame_list(&frames), FrameFilters::default(), None));

        // THEN
        let collapsed = counts.into_collapsed_counts();
        let stack = collapsed.keys().next().unwrap();
        let semicolons = stack.chars().filter(|&c| c == ';').count();
        assert_eq!(semicolons, 2, "3 frames should produce 2 semicolons");
    }

    #[test]
    fn test_empty_frame_list_ignored() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frame_list = make_frame_list(&[]);

        // WHEN
        assert!(!counts.record_frame_list(&frame_list, FrameFilters::default(), None));

        // THEN
        assert!(counts.is_empty());
    }

    #[test]
    fn content_equal_stacks_with_distinct_allocations_are_deduplicated() {
        // GIVEN -- two separate FrameList allocations with identical content.
        let mut counts = StackCounts::new();
        let frames_a = vec![make_frame("func", "f.py", 1)];
        let frame_list_a = make_frame_list(&frames_a);
        let frames_b = vec![make_frame("func", "f.py", 1)];
        let frame_list_b = make_frame_list(&frames_b);
        assert!(
            !std::rc::Rc::ptr_eq(&frames_a[0].func_name, &frames_b[0].func_name),
            "Test requires separate Rc allocations to exercise string collision"
        );

        // WHEN
        assert!(counts.record_frame_list(&frame_list_a, FrameFilters::default(), None));
        assert!(counts.record_frame_list(&frame_list_b, FrameFilters::default(), None));

        // THEN
        assert_eq!(counts.stacks.len(), 1);
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(
            collapsed.len(),
            1,
            "Same string content should collapse to one entry"
        );
        let &count = collapsed.values().next().unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn native_lines_outside_i32_range_use_the_stored_none_hash() {
        let mut counts = StackCounts::new();
        let first = make_native_frame_list(i32::MAX as u32 + 1);
        let second = make_native_frame_list(u32::MAX);

        assert!(counts.record_frame_list(&first, FrameFilters::default(), None));
        assert!(counts.record_frame_list(&second, FrameFilters::default(), None));

        assert_eq!(counts.stacks.len(), 1);
        assert_eq!(counts.into_collapsed_counts().values().next(), Some(&2));
    }
}
