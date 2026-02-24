//! Flamegraph collector - aggregates stacks for flamegraph SVG output.

use std::rc::Rc;

use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::output::write_flamegraph_svg;
use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::Collector;

const FRAME_BUF_CAPACITY: usize = 32;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

#[derive(Clone)]
enum FrameData {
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
    fn write_collapsed(&self, buf: &mut String) {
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

struct PointerHashedCounts {
    stacks: FxHashMap<u64, (Vec<FrameData>, u64)>,
    hash_buf: u64,
    frame_buf: Vec<FrameData>,
}

impl PointerHashedCounts {
    fn new() -> Self {
        Self {
            stacks: FxHashMap::with_capacity_and_hasher(4096, FxBuildHasher),
            hash_buf: 0,
            frame_buf: Vec::with_capacity(FRAME_BUF_CAPACITY),
        }
    }

    #[inline]
    fn hash_mix(&mut self, value: u64) {
        self.hash_buf = self.hash_buf.wrapping_mul(FNV_PRIME);
        self.hash_buf ^= value;
    }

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
            basename_start: f.basename_start,
            lineno: f.location.lineno,
            is_synthetic: f.is_synthetic(),
        });
    }

    #[inline]
    fn push_native_frame(&mut self, nf: &NativeFrame) {
        if let Some(ref sym) = nf.symbol {
            // Path index won't exceed u16::MAX
            let basename_start = super::utils::basename_start_index(&sym.module) as u16;
            self.frame_buf.push(FrameData::Native {
                func_name: sym.name.clone(),
                module: sym.module.clone(),
                basename_start,
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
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
    fn record_frame_list(&mut self, frame_list: &FrameList, filter_python_runtime: bool) {
        if frame_list.is_empty() {
            return;
        }

        self.hash_buf = 0;
        let mut seen_visible_frame = false;

        // First pass: compute hash
        for frame_ref in frame_list.iter_all_flamegraph_order() {
            match frame_ref {
                FrameRef::Python(pf) => {
                    self.hash_python_frame(pf);
                    seen_visible_frame = true;
                }
                FrameRef::Native(nf) => {
                    if filter_python_runtime
                        && matches!(nf.symbol.as_ref(), Some(sym) if sym.should_ignore)
                    {
                        continue;
                    }
                    self.hash_native_frame(nf);
                    seen_visible_frame = true;
                }
            }
        }
        if !seen_visible_frame {
            return;
        }

        // Check if we've seen this stack before
        if self.try_increment_existing() {
            return;
        }

        // Second pass: collect frame data
        self.frame_buf.clear();
        for frame_ref in frame_list.iter_all_flamegraph_order() {
            match frame_ref {
                FrameRef::Python(pf) => self.push_python_frame(pf),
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
        if self.frame_buf.is_empty() {
            return;
        }
        self.insert_and_reset_buffer();
    }

    fn is_empty(&self) -> bool {
        self.stacks.is_empty()
    }

    fn into_collapsed_counts(self) -> FxHashMap<String, u64> {
        let mut result = FxHashMap::with_capacity_and_hasher(self.stacks.len(), FxBuildHasher);
        let mut buf = String::with_capacity(4096);

        for (_, (frames, count)) in self.stacks {
            for (i, frame) in frames.iter().enumerate() {
                if i > 0 {
                    buf.push(';');
                }
                frame.write_collapsed(&mut buf);
            }
            result.insert(buf.clone(), count);
            buf.clear();
        }

        result
    }
}

/// Flamegraph collector - aggregates identical stacks and writes SVG output.
pub struct FlamegraphCollector {
    stack_counts: PointerHashedCounts,
    sample_count: u64,
    pid: i32,
    filter_python_runtime: bool,
}

impl FlamegraphCollector {
    /// Create a new flamegraph collector.
    #[must_use]
    pub fn new(pid: i32) -> Self {
        Self {
            stack_counts: PointerHashedCounts::new(),
            sample_count: 0,
            pid,
            filter_python_runtime: false,
        }
    }

    /// Set whether to filter Python runtime frames.
    #[must_use]
    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }
}

impl Collector for FlamegraphCollector {
    fn collect(
        &mut self,
        _thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) -> std::io::Result<()> {
        self.stack_counts
            .record_frame_list(frame_list, self.filter_python_runtime);
        self.sample_count += 1;
        Ok(())
    }

    fn finish(self: Box<Self>, output: &str) -> std::io::Result<()> {
        if self.stack_counts.is_empty() {
            return Ok(());
        }
        let final_counts = self.stack_counts.into_collapsed_counts();
        write_flamegraph_svg(&final_counts, output, self.pid, self.sample_count)
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}
