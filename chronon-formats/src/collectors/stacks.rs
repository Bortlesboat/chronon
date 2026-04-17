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
use super::utils::FNV_PRIME;

const FRAME_BUF_CAPACITY: usize = 32;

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
                crate::output::formatting::write_unsymbolized_frame(*pc, buf);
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
    full_filenames: bool,
}

impl PointerHashedCounts {
    pub(crate) fn new() -> Self {
        Self {
            stacks: FxHashMap::with_capacity_and_hasher(4096, FxBuildHasher),
            hash_buf: 0,
            frame_buf: Vec::with_capacity(FRAME_BUF_CAPACITY),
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
    fn insert_and_reset_buffer(&mut self) {
        let data = std::mem::replace(&mut self.frame_buf, Vec::with_capacity(FRAME_BUF_CAPACITY));
        self.stacks.insert(self.hash_buf, (data, 1));
    }

    #[inline]
    fn hash_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filter_python_runtime: bool,
    ) -> bool {
        let mut seen_visible = false;
        for frame_ref in frames {
            match frame_ref {
                FrameRef::Python(pf) => {
                    // Always skip frozen importlib frames — they create
                    // noisy towers in flamegraphs and are never useful.
                    if pf.file_name.starts_with("<frozen importlib") {
                        continue;
                    }
                    self.hash_python_frame(pf);
                    seen_visible = true;
                }
                FrameRef::Native(nf) => {
                    if filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    self.hash_native_frame(nf);
                    seen_visible = true;
                }
            }
        }
        seen_visible
    }

    #[inline]
    fn collect_frames<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        filter_python_runtime: bool,
    ) {
        self.frame_buf.clear();
        for frame_ref in frames {
            match frame_ref {
                FrameRef::Python(pf) => {
                    if pf.file_name.starts_with("<frozen importlib") {
                        continue;
                    }
                    self.push_python_frame(pf);
                }
                FrameRef::Native(nf) => {
                    if filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    self.push_native_frame(nf);
                }
            }
        }
    }

    #[inline]
    pub(crate) fn record_frame_list(
        &mut self,
        frame_list: &FrameList,
        filter_python_runtime: bool,
        opcode_labels: Option<&OpcodeLabels>,
    ) {
        if frame_list.is_empty() {
            return;
        }

        self.hash_buf = 0;

        // First pass: compute hash
        let seen = if let Some(labels) = opcode_labels {
            self.hash_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filter_python_runtime,
            )
        } else {
            self.hash_frames(
                frame_list.iter_all_flamegraph_order(),
                filter_python_runtime,
            )
        };
        if !seen {
            return;
        }

        // Check if we've seen this stack before
        if self.try_increment_existing() {
            return;
        }

        // Second pass: collect frame data
        if let Some(labels) = opcode_labels {
            self.collect_frames(
                labels.expand_flamegraph(frame_list.iter_all_flamegraph_order()),
                filter_python_runtime,
            );
        } else {
            self.collect_frames(
                frame_list.iter_all_flamegraph_order(),
                filter_python_runtime,
            );
        }
        if self.frame_buf.is_empty() {
            return;
        }
        self.insert_and_reset_buffer();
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
        counts.record_frame_list(&frame_list, false, None);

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
            counts.record_frame_list(&frame_list, false, None);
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
        counts.record_frame_list(&make_frame_list(&frames_a), false, None);
        counts.record_frame_list(&make_frame_list(&frames_b), false, None);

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
        counts.record_frame_list(&make_frame_list(&frames), false, None);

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
        counts.record_frame_list(&frame_list, false, None);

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
        counts.record_frame_list(&frame_list_a, false, None);
        counts.record_frame_list(&frame_list_b, false, None);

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
