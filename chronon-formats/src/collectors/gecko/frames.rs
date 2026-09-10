//! Gecko frame conversion.

use std::io;

use chronon_process::{FrameInfo, FrameList, FrameRef, NativeFrame};

use super::thread::{GeckoFrame, ThreadData as InternalThreadData};
use super::{Category, GeckoCollector, StackIdx};

impl GeckoCollector {
    /// Intern leaf-first frame data as a root-prefix Gecko stack.
    pub(super) fn build_stack_idx<'a>(
        thread: &mut InternalThreadData,
        frame_data: impl DoubleEndedIterator<Item = &'a GeckoFrame>,
    ) -> io::Result<Option<StackIdx>> {
        let mut prefix: Option<StackIdx> = None;
        for frame in frame_data.rev() {
            prefix = Some(thread.intern_stack_frame(*frame, prefix)?);
        }
        Ok(prefix)
    }

    fn collect_frame_data_into<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        out: &mut Vec<GeckoFrame>,
    ) -> io::Result<()> {
        out.clear();
        let (lower_bound, _) = frames.size_hint();
        out.reserve(lower_bound);

        for frame_ref in frames {
            if self.preprocessor.skip_frame(self.filters, &frame_ref) {
                continue;
            }
            let frame_data = match frame_ref {
                FrameRef::Python(pf) => self.python_frame_data(pf),
                FrameRef::Native(nf) => self.native_frame_data(nf),
            }?;
            out.push(frame_data);
        }
        Ok(())
    }

    /// Convert and filter a leaf-first unwinder stack without interning it into
    /// a thread table.
    pub(super) fn collect_frame_list_data(
        &mut self,
        frame_list: &FrameList,
        out: &mut Vec<GeckoFrame>,
    ) -> io::Result<()> {
        match self.opcode_labels.clone() {
            Some(labels) => {
                self.collect_frame_data_into(labels.expand_stack(frame_list.iter_all()), out)
            }
            None => self.collect_frame_data_into(frame_list.iter_all(), out),
        }
    }

    fn python_frame_data(&mut self, frame: &FrameInfo) -> io::Result<GeckoFrame> {
        let name_idx = self.strings.intern(&frame.func_name)?;
        let file_idx = if self.options.full_filenames || frame.basename_start() == 0 {
            self.strings.intern(&frame.file_name)?
        } else {
            self.strings.intern_str(frame.basename())?
        };
        Ok(GeckoFrame {
            name_idx,
            file_idx,
            resource_name_idx: file_idx,
            line: frame.location.line(),
            column: frame.location.column(),
            func_line: frame.location.line(),
            func_column: None,
            address: None,
            category: Category::Python,
        })
    }

    fn native_frame_data(&mut self, frame: &NativeFrame) -> io::Result<GeckoFrame> {
        let category = if matches!(frame.kind, chronon_process::NativeFrameKind::Kernel) {
            Category::Kernel
        } else {
            Category::Native
        };
        if let Some(sym) = frame.symbol() {
            let name_idx = self.strings.intern(&sym.name)?;
            let (resource_name_idx, file_idx) = if self.options.full_filenames {
                let resource_name_idx = self.strings.intern(sym.module_rc())?;
                let file_idx = if let Some(file) = sym.file_rc() {
                    self.strings.intern(file)?
                } else {
                    resource_name_idx
                };
                (resource_name_idx, file_idx)
            } else {
                let module_basename = &sym.module()[sym.module_basename_start()..];
                let resource_name_idx = self.strings.intern_str(module_basename)?;
                let file_idx = if let Some(file) = sym.file() {
                    self.strings
                        .intern_str(&file[sym.file_basename_start()..])?
                } else {
                    resource_name_idx
                };
                (resource_name_idx, file_idx)
            };
            let line = sym.line().and_then(|line| i32::try_from(line).ok());
            let column = sym.column().and_then(|column| i32::try_from(column).ok());
            let function_start_line = sym
                .function_start_line()
                .and_then(|line| i32::try_from(line).ok());
            let function_start_column = sym
                .function_start_column()
                .and_then(|column| i32::try_from(column).ok());
            let address = Some(sym.offset);
            Ok(GeckoFrame {
                name_idx,
                file_idx,
                resource_name_idx,
                line,
                column,
                func_line: function_start_line,
                func_column: function_start_column,
                address,
                category,
            })
        } else {
            let name = FrameRef::Native(frame).display_name();
            let name_idx = self.strings.intern_str(name.as_ref())?;
            let module_idx = match frame.module_name() {
                Some(module) => self.strings.intern_str(module)?,
                None => self.strings.intern_str("<unknown>")?,
            };
            Ok(GeckoFrame {
                name_idx,
                file_idx: module_idx,
                resource_name_idx: module_idx,
                line: None,
                column: None,
                func_line: None,
                func_column: None,
                address: frame.module_offset(),
                category,
            })
        }
    }
}
