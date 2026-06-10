//! Shared stack aggregation for collapsed-format collectors.
//!
//! Both flamegraph and stackcollapse collectors need to aggregate identical
//! stacks and produce `"frame1;frame2;...;frameN" -> count` mappings. This
//! module provides the common data structures for that.

use std::rc::Rc;

use rustc_hash::{FxBuildHasher, FxHashMap};

use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::opcode_labels::OpcodeLabels;
use super::utils::{RcStrPtrCache, FNV_PRIME};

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
struct ImportlibFrameCache {
    map: RcStrPtrCache<bool>,
}

impl ImportlibFrameCache {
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
        basename_start: u16,
        lineno: i32,
        is_synthetic: bool,
    },
    Native {
        func_name: Rc<str>,
        module: Rc<str>,
        basename_start: u16,
        line: Option<i32>,
    },
    Unsymbolized {
        pc: u64,
    },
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
                let basename = &file_name[*basename_start as usize..];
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
                let basename = &module[*basename_start as usize..];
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

/// Two-phase stack aggregation optimised for the hot sampling path.
///
/// During collection, stacks are keyed by a hash of their `Rc` pointer
/// addresses (not string content), making the common case — re-seeing an
/// identical stack — an O(1) lookup with no string formatting at all.
/// Yes, we hash pointers. No, we are not sorry.
///
/// Because distinct `Rc` allocations can carry identical string content,
/// the pointer-hash is *not* a correctness invariant: [`into_collapsed_counts`]
/// performs a final string-keyed merge that sums any entries whose rendered
/// output is identical, so no samples are lost.
pub(crate) struct PointerHashedCounts {
    stacks: FxHashMap<u64, (Vec<FrameData>, u64)>,
    hash_buf: u64,
    frame_buf: Vec<FrameData>,
    importlib_cache: ImportlibFrameCache,
    full_filenames: bool,
}

impl PointerHashedCounts {
    pub(crate) fn new() -> Self {
        Self {
            stacks: FxHashMap::with_capacity_and_hasher(4096, FxBuildHasher),
            hash_buf: 0,
            frame_buf: Vec::with_capacity(FRAME_BUF_CAPACITY),
            importlib_cache: ImportlibFrameCache::default(),
            full_filenames: false,
        }
    }

    pub(crate) fn set_full_filenames(&mut self, full_filenames: bool) {
        self.full_filenames = full_filenames;
    }

    #[inline]
    fn hash_mix(&mut self, value: u64) {
        self.hash_buf = self.hash_buf.wrapping_mul(FNV_PRIME);
        self.hash_buf ^= value;
    }

    // Hash by Rc pointer identity, not string content. You will not catch
    // me formatting strings in a sampling loop. Two distinct Rc's with the
    // same text will land in different buckets here, but that's fine:
    // into_collapsed_counts() merges by rendered string so nothing is lost.
    // See test_into_collapsed_counts_sums_on_string_collision.

    #[inline]
    fn hash_python_frame(&mut self, f: &FrameInfo) {
        self.hash_mix(f.func_name.as_ptr() as u64);
        self.hash_mix(f.file_name.as_ptr() as u64);
        self.hash_mix(f.location.lineno as u64);
    }

    #[inline]
    fn hash_native_frame(&mut self, f: &NativeFrame) {
        if let Some(ref sym) = f.symbol {
            self.hash_mix(sym.name.as_ptr() as u64);
            self.hash_mix(sym.module.as_ptr() as u64);
        } else {
            self.hash_mix(f.pc);
        }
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
                line: sym.line.map(|l| l as i32),
            });
        } else {
            self.frame_buf.push(FrameData::Unsymbolized { pc: nf.pc });
        }
    }

    #[inline]
    fn try_increment_existing(&mut self) -> bool {
        self.stacks
            .get_mut(&self.hash_buf)
            .map(|(_, count)| *count += 1)
            .is_some()
    }

    #[inline]
    fn skip_frame(&mut self, filters: FrameFilters, frame: &FrameRef<'_>) -> bool {
        skip_frame_with_importlib(filters, frame, |file_name| {
            self.importlib_cache.is_importlib_frame(file_name)
        })
    }

    #[inline]
    fn insert_and_reset_buffer(&mut self) {
        let data = std::mem::replace(&mut self.frame_buf, Vec::with_capacity(FRAME_BUF_CAPACITY));
        self.stacks.insert(self.hash_buf, (data, 1));
    }

    #[inline]
    fn hash_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) -> bool {
        let mut seen_visible = false;
        for frame_ref in frames {
            if self.skip_frame(filters, &frame_ref) {
                continue;
            }
            match frame_ref {
                FrameRef::Python(pf) => self.hash_python_frame(pf),
                FrameRef::Native(nf) => self.hash_native_frame(nf),
            }
            seen_visible = true;
        }
        seen_visible
    }

    #[inline]
    fn collect_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filters: FrameFilters,
    ) {
        self.frame_buf.clear();
        for frame_ref in frames {
            if self.skip_frame(filters, &frame_ref) {
                continue;
            }
            match frame_ref {
                FrameRef::Python(pf) => self.push_python_frame(pf),
                FrameRef::Native(nf) => self.push_native_frame(nf),
            }
        }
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
        if frame_list.is_empty() {
            return false;
        }

        self.hash_buf = 0;

        // First pass: compute hash
        let seen = if let Some(labels) = opcode_labels {
            self.hash_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filters,
            )
        } else {
            self.hash_frames(frame_list.iter_all_flamegraph_order(), filters)
        };
        if !seen {
            return false;
        }

        // Check if we've seen this stack before
        if self.try_increment_existing() {
            return true;
        }

        // Second pass: collect frame data
        if let Some(labels) = opcode_labels {
            self.collect_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filters,
            );
        } else {
            self.collect_frames(frame_list.iter_all_flamegraph_order(), filters);
        }
        if self.frame_buf.is_empty() {
            return false;
        }
        self.insert_and_reset_buffer();
        true
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.stacks.is_empty()
    }

    pub(crate) fn to_collapsed_counts(&self) -> FxHashMap<String, u64> {
        let mut result = FxHashMap::with_capacity_and_hasher(self.stacks.len(), FxBuildHasher);
        let mut buf = String::with_capacity(4096);

        for (frames, count) in self.stacks.values() {
            for (i, frame) in frames.iter().enumerate() {
                if i > 0 {
                    buf.push(';');
                }
                frame.write_collapsed(&mut buf);
            }
            *result.entry(buf.clone()).or_insert(0) += *count;
            buf.clear();
        }

        result
    }

    #[cfg(test)]
    pub(crate) fn into_collapsed_counts(self) -> FxHashMap<String, u64> {
        self.to_collapsed_counts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let counts = PointerHashedCounts::new();

        // WHEN / THEN
        assert!(counts.is_empty());
    }

    #[test]
    fn test_record_single_frame_list() {
        // GIVEN
        let mut counts = PointerHashedCounts::new();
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
        let mut counts = PointerHashedCounts::new();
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
    fn test_distinct_stacks_separate() {
        // GIVEN
        let mut counts = PointerHashedCounts::new();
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
        let mut counts = PointerHashedCounts::new();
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
        let mut counts = PointerHashedCounts::new();
        let frame_list = make_frame_list(&[]);

        // WHEN
        assert!(!counts.record_frame_list(&frame_list, FrameFilters::default(), None));

        // THEN
        assert!(counts.is_empty());
    }

    #[test]
    fn test_into_collapsed_counts_sums_on_string_collision() {
        // GIVEN -- two separate FrameList allocations with identical string
        // content but fresh Rc<str> pointers, so they hash to different
        // pointer-hash keys but collapse to the same output string.
        let mut counts = PointerHashedCounts::new();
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
        let collapsed = counts.into_collapsed_counts();
        assert_eq!(
            collapsed.len(),
            1,
            "Same string content should collapse to one entry"
        );
        let &count = collapsed.values().next().unwrap();
        assert_eq!(count, 2, "Counts from both pointer-hash entries should sum");
    }
}
