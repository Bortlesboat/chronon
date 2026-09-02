//! Gecko frame conversion.

use std::io;

use chronon_process::{FrameInfo, FrameList, FrameRef, NativeFrame};

use super::thread::{self, ThreadData as InternalThreadData};
use super::{Category, GeckoCollector, StackIdx, StringIdx};

impl GeckoCollector {
    pub(super) fn build_stack_idx<'a>(
        thread: &mut InternalThreadData,
        frame_data: impl DoubleEndedIterator<Item = &'a FrameData>,
    ) -> io::Result<Option<StackIdx>> {
        let mut prefix: Option<StackIdx> = None;
        for fd in frame_data.rev() {
            prefix = Some(match fd {
                FrameData::Python {
                    name_idx,
                    file_idx,
                    line,
                    column,
                } => thread.intern_stack_frame(
                    thread::GeckoFrameArgs {
                        name_idx: *name_idx,
                        file_idx: *file_idx,
                        resource_name_idx: *file_idx,
                        line: *line,
                        column: *column,
                        func_line: *line,
                        func_column: None,
                        address: None,
                        category: Category::Python,
                    },
                    prefix,
                )?,
                FrameData::Native {
                    name_idx,
                    file_idx,
                    resource_name_idx,
                    line,
                    column,
                    function_start_line,
                    function_start_column,
                    address,
                    category,
                } => thread.intern_stack_frame(
                    thread::GeckoFrameArgs {
                        name_idx: *name_idx,
                        file_idx: *file_idx,
                        resource_name_idx: *resource_name_idx,
                        line: *line,
                        column: *column,
                        func_line: *function_start_line,
                        func_column: *function_start_column,
                        address: *address,
                        category: *category,
                    },
                    prefix,
                )?,
            });
        }
        Ok(prefix)
    }

    fn collect_frame_data_into<'a>(
        &mut self,
        frames: impl Iterator<Item = FrameRef<'a>>,
        out: &mut Vec<FrameData>,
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

    pub(super) fn collect_frame_list_data(
        &mut self,
        frame_list: &FrameList,
        out: &mut Vec<FrameData>,
    ) -> io::Result<()> {
        match self.opcode_labels.clone() {
            Some(labels) => {
                self.collect_frame_data_into(labels.expand_stack(frame_list.iter_all()), out)
            }
            None => self.collect_frame_data_into(frame_list.iter_all(), out),
        }
    }

    fn python_frame_data(&mut self, frame: &FrameInfo) -> io::Result<FrameData> {
        let name_idx = self.strings.intern(&frame.func_name)?;
        let file_idx = if self.options.full_filenames || frame.basename_start() == 0 {
            self.strings.intern(&frame.file_name)?
        } else {
            self.strings.intern_str(frame.basename())?
        };
        Ok(FrameData::Python {
            name_idx,
            file_idx,
            line: frame.location.line(),
            column: frame.location.column(),
        })
    }

    fn native_frame_data(&mut self, frame: &NativeFrame) -> io::Result<FrameData> {
        let category = if matches!(frame.kind, chronon_process::NativeFrameKind::Kernel) {
            Category::Kernel
        } else {
            Category::Native
        };
        let (
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
        ) = if let Some(sym) = frame.symbol() {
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
            (
                name_idx,
                file_idx,
                resource_name_idx,
                line,
                column,
                function_start_line,
                function_start_column,
                address,
            )
        } else {
            let name = FrameRef::Native(frame).display_name();
            let name_idx = self.strings.intern_str(name.as_ref())?;
            let module_idx = match frame.module_name() {
                Some(module) => self.strings.intern_str(module)?,
                None => self.strings.intern_str("<unknown>")?,
            };
            (
                name_idx,
                module_idx,
                module_idx,
                None,
                None,
                None,
                None,
                frame.module_offset(),
            )
        };

        Ok(FrameData::Native {
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            function_start_line,
            function_start_column,
            address,
            category,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum FrameData {
    Python {
        name_idx: StringIdx,
        file_idx: StringIdx,
        /// `None` when the source position is unknown.
        line: Option<i32>,
        column: Option<i32>,
    },
    Native {
        name_idx: StringIdx,
        file_idx: StringIdx,
        resource_name_idx: StringIdx,
        line: Option<i32>,
        column: Option<i32>,
        function_start_line: Option<i32>,
        function_start_column: Option<i32>,
        address: Option<u64>,
        category: Category,
    },
}
