//! Shared stack aggregation for collapsed-format collectors.
//!
//! Both flamegraph and stackcollapse collectors need to aggregate identical
//! stacks and produce `"frame1;frame2;...;frameN" -> count` mappings. This
//! module provides the common data structures for that.

use std::hash::{BuildHasher, Hasher};
use std::rc::Rc;

use hashbrown::HashTable;
use rustc_hash::{FxBuildHasher, FxHashMap};

use chronon_unwind::{FrameInfo, FrameList, FrameRef};
use chronon_unwind::{NativeFrame, UnresolvedFrameIdentity};

use super::frame_key::{RcStrPtrCache, StringHashCache};
use super::opcode_labels::OpcodeLabels;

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
#[derive(Copy, Clone, Default)]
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
    pub(super) fn skip_frame(&self, frame: &FrameRef<'_>) -> bool {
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
            filters.python_runtime && matches!(nf.symbol(), Some(s) if s.should_ignore)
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

/// One frame as stored in a stack slot. The derived `PartialEq` is the only
/// definition of frame identity, so [`FrameData::hash_into`] must hash exactly
/// the fields it compares. `Rc<str>` equality short-circuits on `Rc::ptr_eq`
/// (because `str: Eq`), so frames that share an allocation skip the byte walk.
#[derive(Clone, PartialEq)]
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
    NativeUnresolved(UnresolvedFrameIdentity<Rc<str>>),
}

impl FrameData {
    /// Mix this frame into `hasher`. Every field compared by the derived
    /// `PartialEq` is hashed here, and nothing else.
    #[inline]
    fn hash_into(&self, hasher: &mut impl Hasher, string_hashes: &mut StringHashCache) {
        match self {
            Self::Python {
                func_name,
                file_name,
                basename_start,
                lineno,
                is_synthetic,
            } => {
                hasher.write_u8(0);
                hasher.write_u64(string_hashes.hash_str(func_name));
                hasher.write_u64(string_hashes.hash_str(file_name));
                hasher.write_usize(*basename_start);
                hasher.write_i32(*lineno);
                hasher.write_u8(u8::from(*is_synthetic));
            }
            Self::Native {
                func_name,
                module,
                basename_start,
                line,
            } => {
                hasher.write_u8(1);
                hasher.write_u64(string_hashes.hash_str(func_name));
                hasher.write_u64(string_hashes.hash_str(module));
                hasher.write_usize(*basename_start);
                hasher.write_i32(line.unwrap_or(i32::MIN));
                hasher.write_u8(u8::from(line.is_some()));
            }
            Self::NativeUnresolved(UnresolvedFrameIdentity::Address(pc)) => {
                hasher.write_u8(2);
                hasher.write_u64(*pc);
            }
            Self::NativeUnresolved(UnresolvedFrameIdentity::ModuleOffset { module, offset }) => {
                hasher.write_u8(3);
                hasher.write_u64(string_hashes.hash_str(module));
                hasher.write_u64(*offset);
            }
        }
    }
}

struct StackSlot {
    frames: Box<[FrameData]>,
    count: u64,
    hash: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct StackCountHandle(usize);

impl FrameData {
    #[inline]
    pub(super) fn write_collapsed(&self, buf: &mut String) {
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
            FrameData::NativeUnresolved(UnresolvedFrameIdentity::Address(pc)) => {
                crate::output::formatting::write_unsymbolized_native_frame_collapsed(
                    UnresolvedFrameIdentity::Address(*pc),
                    buf,
                )
            }
            FrameData::NativeUnresolved(UnresolvedFrameIdentity::ModuleOffset {
                module,
                offset,
            }) => crate::output::formatting::write_unsymbolized_native_frame_collapsed(
                UnresolvedFrameIdentity::ModuleOffset {
                    module: module.as_ref(),
                    offset: *offset,
                },
                buf,
            ),
        }
    }
}

pub(crate) struct StackCounts {
    stack_index: HashTable<usize>,
    stack_slots: Vec<StackSlot>,
    frame_buf: Vec<FrameData>,
    importlib_cache: ImportlibFrameCache,
    string_hashes: StringHashCache,
    full_filenames: bool,
    sample_count: u64,
}

impl StackCounts {
    pub(super) fn new() -> Self {
        Self {
            stack_index: HashTable::with_capacity(4096),
            stack_slots: Vec::with_capacity(4096),
            frame_buf: Vec::with_capacity(FRAME_BUF_CAPACITY),
            importlib_cache: ImportlibFrameCache::default(),
            string_hashes: StringHashCache::default(),
            full_filenames: false,
            sample_count: 0,
        }
    }

    pub(super) fn set_full_filenames(&mut self, full_filenames: bool) {
        self.full_filenames = full_filenames;
    }

    /// `--full-filenames` keeps the whole path, so the basename split collapses to 0.
    #[inline]
    fn basename_offset(&self, basename_start: usize) -> usize {
        if self.full_filenames {
            0
        } else {
            basename_start
        }
    }

    #[inline]
    fn python_frame(&self, f: &FrameInfo) -> FrameData {
        FrameData::Python {
            func_name: f.func_name.clone(),
            file_name: f.file_name.clone(),
            basename_start: self.basename_offset(f.basename_start),
            lineno: f.location.lineno,
            is_synthetic: f.is_synthetic(),
        }
    }

    #[inline]
    fn native_frame(&self, nf: &NativeFrame) -> FrameData {
        match nf.symbol() {
            Some(sym) => FrameData::Native {
                func_name: sym.name.clone(),
                module: Rc::clone(sym.module_rc()),
                basename_start: self.basename_offset(sym.module_basename_start()),
                line: sym.line().and_then(|line| i32::try_from(line).ok()),
            },
            None => FrameData::NativeUnresolved(nf.unresolved_identity().map_module(Rc::clone)),
        }
    }

    /// Build the filtered frame list into `frame_buf` and hash it in the same
    /// pass. Returns `None` when every frame was filtered out.
    #[inline]
    fn collect_frames_hashed<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) -> Option<u64> {
        self.frame_buf.clear();
        let mut hasher = FxBuildHasher.build_hasher();
        for frame_ref in frames {
            if self.importlib_cache.skip_frame(filters, &frame_ref) {
                continue;
            }
            let frame = match frame_ref {
                FrameRef::Python(pf) => self.python_frame(pf),
                FrameRef::Native(nf) => self.native_frame(nf),
            };
            frame.hash_into(&mut hasher, &mut self.string_hashes);
            self.frame_buf.push(frame);
        }
        (!self.frame_buf.is_empty()).then(|| hasher.finish())
    }

    #[inline]
    pub(super) fn record_frame_list(
        &mut self,
        frame_list: &FrameList,
        filters: FrameFilters,
        opcode_labels: Option<&OpcodeLabels>,
    ) {
        self.record_frame_list_count(frame_list, filters, opcode_labels, 1);
    }

    #[inline]
    pub(super) fn record_frame_list_count(
        &mut self,
        frame_list: &FrameList,
        filters: FrameFilters,
        opcode_labels: Option<&OpcodeLabels>,
        count: u64,
    ) -> u64 {
        if count == 0 {
            return 0;
        }
        let Some(handle) = self.prepare_frame_list(frame_list, filters, opcode_labels) else {
            return 0;
        };
        self.record_prepared_count(handle, count);
        count
    }

    pub(crate) fn prepare_frame_list(
        &mut self,
        frame_list: &FrameList,
        filters: FrameFilters,
        opcode_labels: Option<&OpcodeLabels>,
    ) -> Option<StackCountHandle> {
        if frame_list.is_empty() {
            return None;
        }
        let hash = if let Some(labels) = opcode_labels {
            self.collect_frames_hashed(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filters,
            )
        } else {
            self.collect_frames_hashed(frame_list.iter_all_flamegraph_order(), filters)
        };
        let hash = hash?;
        let frame_buf = &self.frame_buf;
        let stack_index = &self.stack_index;
        let stack_slots = &self.stack_slots;
        if let Some(&slot_index) = stack_index.find(hash, |&slot_index| {
            stack_slots[slot_index].frames.as_ref() == frame_buf
        }) {
            return Some(StackCountHandle(slot_index));
        }

        let mut frames = Vec::with_capacity(self.frame_buf.len());
        frames.append(&mut self.frame_buf);
        let slot_index = self.stack_slots.len();
        self.stack_slots.push(StackSlot {
            frames: frames.into_boxed_slice(),
            count: 0,
            hash,
        });
        let stack_slots = &self.stack_slots;
        self.stack_index
            .insert_unique(hash, slot_index, |&index| stack_slots[index].hash);
        Some(StackCountHandle(slot_index))
    }

    pub(crate) fn record_prepared_count(&mut self, handle: StackCountHandle, count: u64) {
        self.stack_slots[handle.0].count += count;
        self.sample_count += count;
    }

    pub(super) fn sample_count(&self) -> u64 {
        self.sample_count
    }

    pub(super) fn is_empty(&self) -> bool {
        self.sample_count == 0
    }

    pub(crate) fn to_collapsed_counts(&self) -> FxHashMap<String, u64> {
        let mut result = FxHashMap::with_capacity_and_hasher(self.stack_slots.len(), FxBuildHasher);
        let mut buf = String::with_capacity(4096);

        for slot in self.stack_slots.iter().filter(|slot| slot.count != 0) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon_unwind::{FrameInfo, LocationInfo};
    use chronon_unwind::{
        HybridFrame, NativeFrameResolution, NativeSymbol, NativeSymbolFlags, SourceLocation,
    };

    fn make_frame(func: &str, file: &str, lineno: i32) -> FrameInfo {
        FrameInfo {
            file_name: file.into(),
            location: LocationInfo {
                lineno,
                end_lineno: lineno,
                column: 0,
                end_column: 0,
            },
            func_name: func.into(),
            opcode: None,
            is_entry: false,
            basename_start: file.rfind('/').map_or(0, |index| index + 1),
        }
    }

    fn make_frame_list(frames: &[FrameInfo]) -> chronon_unwind::FrameList {
        chronon_unwind::FrameList::owned(frames.to_vec())
    }

    fn make_native_frame_list(line: u32) -> FrameList {
        let frame = NativeFrame {
            pc: 0x1234,
            resolution: NativeFrameResolution::Symbol(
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
            kind: Default::default(),
        };
        FrameList::from_hybrid(vec![HybridFrame::Native(frame)])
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
    fn test_record_single_frame_list() {
        // GIVEN
        let mut counts = StackCounts::new();
        let frames = vec![make_frame("func_a", "a.py", 1)];
        let frame_list = make_frame_list(&frames);

        // WHEN
        counts.record_frame_list(&frame_list, FrameFilters::default(), None);

        // THEN
        assert!(!counts.is_empty());
        let collapsed = counts.to_collapsed_counts();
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
            counts.record_frame_list(&frame_list, FrameFilters::default(), None);
        }

        // THEN
        let collapsed = counts.to_collapsed_counts();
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

        counts.record_frame_list(&frame_list, filters, None);
        counts.record_frame_list(&frame_list, filters, None);

        assert_eq!(counts.stack_slots.len(), 1);
        let collapsed = counts.to_collapsed_counts();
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
        counts.record_frame_list(&make_frame_list(&frames_a), FrameFilters::default(), None);
        counts.record_frame_list(&make_frame_list(&frames_b), FrameFilters::default(), None);

        // THEN
        let collapsed = counts.to_collapsed_counts();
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
        counts.record_frame_list(&make_frame_list(&frames), FrameFilters::default(), None);

        // THEN
        let collapsed = counts.to_collapsed_counts();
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
        counts.record_frame_list(&frame_list, FrameFilters::default(), None);

        // THEN
        assert!(counts.stack_slots.is_empty());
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
        counts.record_frame_list(&frame_list_a, FrameFilters::default(), None);
        counts.record_frame_list(&frame_list_b, FrameFilters::default(), None);

        // THEN
        assert_eq!(counts.stack_slots.len(), 1);
        let collapsed = counts.to_collapsed_counts();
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

        counts.record_frame_list(&first, FrameFilters::default(), None);
        counts.record_frame_list(&second, FrameFilters::default(), None);

        assert_eq!(counts.stack_slots.len(), 1);
        assert_eq!(counts.to_collapsed_counts().values().next(), Some(&2));
    }
}
