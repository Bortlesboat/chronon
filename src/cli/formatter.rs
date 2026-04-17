//! Unified frame formatting.

#[cfg(feature = "native")]
use std::borrow::Cow;

#[cfg(any(feature = "native", test))]
use chronon::FrameRef;
#[cfg(feature = "native")]
use chronon::NativeFrame;
use chronon::{FrameInfo, StackFrame, StackFrameRef};
use colored::Colorize;

use super::opcode_names;
use super::output::symbols;
use super::source::SourceProvider;
use super::PythonVersion;

struct NativeFrameDisplay<'a> {
    func_name: &'a str,
    file: Option<&'a str>,
    module: &'a str,
    line: Option<u32>,
    column: Option<u32>,
    function_start_line: Option<u32>,
    function_start_column: Option<u32>,
    offset: Option<u64>,
}

pub fn format_func_name(name: &str, is_native: bool) -> String {
    if name == "<module>" {
        name.bright_black().italic().to_string()
    } else if is_native || name == "<native>" {
        name.magenta().italic().to_string()
    } else if name.starts_with('<') && name.ends_with('>') {
        name.bright_black().to_string()
    } else {
        name.yellow().bold().to_string()
    }
}

pub fn format_file_path(path: &str, is_synthetic: bool) -> String {
    if is_synthetic {
        "~".bright_black().italic().to_string()
    } else if let Some(last_slash) = path.rfind('/') {
        let (dir, name) = path.split_at(last_slash + 1);
        format!("{}{}", dir.bright_black(), name.blue())
    } else {
        path.blue().to_string()
    }
}

pub fn format_location(lineno: i32, column: i32, end_lineno: i32, end_column: i32) -> String {
    if lineno < 0 {
        return String::new();
    }
    let mut loc = format!("{lineno}").green().to_string();
    if column >= 0 {
        loc += &format!(":{column}").bright_black().to_string();
    }
    if end_lineno >= 0 && end_lineno != lineno {
        loc += &format!("-{end_lineno}:{end_column}")
            .bright_black()
            .to_string();
    } else if end_column >= 0 && column >= 0 {
        loc += &format!("-{end_column}").bright_black().to_string();
    }
    loc
}

fn frame_connector(is_last: bool) -> &'static str {
    if is_last {
        symbols::FRAME_END
    } else {
        symbols::FRAME_CONNECTOR
    }
}

pub struct FrameFormatter<'a> {
    source_provider: Option<&'a mut SourceProvider>,
    show_source: bool,
    filter_python_runtime: bool,
    /// Python (major, minor) version for opcode name resolution.
    python_version: Option<PythonVersion>,
}

impl<'a> FrameFormatter<'a> {
    pub fn new() -> Self {
        Self {
            source_provider: None,
            show_source: false,
            filter_python_runtime: false,
            python_version: None,
        }
    }

    pub fn with_source(mut self, provider: &'a mut SourceProvider) -> Self {
        self.source_provider = Some(provider);
        self.show_source = true;
        self
    }

    pub fn with_filter_python_runtime(mut self, filter: bool) -> Self {
        self.filter_python_runtime = filter;
        self
    }

    pub fn with_python_version(mut self, version: PythonVersion) -> Self {
        self.python_version = Some(version);
        self
    }

    pub fn should_skip_frame_with_filter(frame: &StackFrameRef<'_>, filter: bool) -> bool {
        if !filter {
            return false;
        }
        match frame {
            StackFrameRef::Hybrid(StackFrame::Native(nf)) => nf.should_ignore,
            _ => false,
        }
    }

    pub fn format_frame_info(&mut self, index: usize, frame: &FrameInfo, is_last: bool) -> String {
        let base = self.format_frame_info_basic(index, frame, is_last);

        if self.show_source {
            if let Some(ref mut provider) = self.source_provider {
                if let Some(source_line) = provider.get_highlighted_line(
                    frame.file_name.as_ref(),
                    frame.location.lineno,
                    frame.location.column,
                    frame.location.end_column,
                ) {
                    return format!("{base}\n{source_line}");
                }
            }
        }

        base
    }

    fn format_frame_info_basic(&self, index: usize, frame: &FrameInfo, is_last: bool) -> String {
        let connector = frame_connector(is_last);
        let func_display = format_func_name(frame.func_name.as_ref(), false);
        let file_display = format_file_path(frame.file_name.as_ref(), frame.is_synthetic());
        let loc = &frame.location;
        let loc_display = format_location(loc.lineno, loc.column, loc.end_lineno, loc.end_column);

        let opcode_display = match frame.opcode {
            Some(op) => {
                let name = self
                    .python_version
                    .and_then(|v| opcode_names::opcode_name(v.major, v.minor, op))
                    .unwrap_or_default();
                if name.is_empty() {
                    format!(" {}", format!("op={op}").bright_black().italic())
                } else {
                    format!(" {}", name.to_string().bright_black().italic())
                }
            }
            None => String::new(),
        };

        let index_display = format!("{index:>3}").bright_black();
        let separator = symbols::ARROW.bright_black();

        if loc_display.is_empty() {
            format!(
                "      {} {} {} {} {}{}",
                connector.bright_black(),
                index_display,
                func_display,
                separator,
                file_display,
                opcode_display
            )
        } else {
            format!(
                "      {} {} {} {} {}:{}{}",
                connector.bright_black(),
                index_display,
                func_display,
                separator,
                file_display,
                loc_display,
                opcode_display
            )
        }
    }

    pub fn format_stack_frame(
        &mut self,
        index: usize,
        frame: &StackFrameRef<'_>,
        is_last: bool,
    ) -> String {
        match *frame {
            StackFrameRef::Python(f) => self.format_frame_info(index, f, is_last),
            StackFrameRef::Hybrid(sf) => match sf {
                StackFrame::Python(f) => self.format_frame_info(index, f, is_last),
                StackFrame::Native(f) => Self::format_native_frame(index, f, is_last),
            },
        }
    }

    #[cfg(any(feature = "native", test))]
    pub fn should_skip_frame_ref_with_filter(frame: &FrameRef<'_>, filter: bool) -> bool {
        if !filter {
            return false;
        }
        match frame {
            FrameRef::Native(nf) => {
                nf.is_python_runtime || nf.symbol.as_ref().is_some_and(|sym| sym.should_ignore)
            }
            FrameRef::Python(_) => false,
        }
    }

    #[cfg(feature = "native")]
    pub fn format_frame_ref(
        &mut self,
        index: usize,
        frame: &FrameRef<'_>,
        is_last: bool,
    ) -> String {
        match frame {
            FrameRef::Python(f) => self.format_frame_info(index, f, is_last),
            FrameRef::Native(f) => Self::format_native_frame_ref(index, f, is_last),
        }
    }

    fn format_native_frame(
        index: usize,
        frame: &chronon::NativeFrameInfo,
        is_last: bool,
    ) -> String {
        Self::format_native_parts(
            index,
            NativeFrameDisplay {
                func_name: frame.func_name.as_ref(),
                file: frame.file.as_deref(),
                module: frame.module.as_ref(),
                line: frame.line,
                column: frame.column,
                function_start_line: frame.function_start_line,
                function_start_column: frame.function_start_column,
                offset: frame.offset,
            },
            is_last,
        )
    }

    #[cfg(feature = "native")]
    fn format_native_frame_ref(index: usize, frame: &NativeFrame, is_last: bool) -> String {
        let func_name = frame.symbol.as_ref().map_or_else(
            || Cow::Owned(format!("<0x{:x}>", frame.pc)),
            |sym| Cow::Borrowed(sym.name.as_ref()),
        );

        Self::format_native_parts(
            index,
            NativeFrameDisplay {
                func_name: func_name.as_ref(),
                file: frame.symbol.as_ref().and_then(|sym| sym.file.as_deref()),
                module: frame
                    .symbol
                    .as_ref()
                    .map_or("<unknown>", |sym| sym.module.as_ref()),
                line: frame.symbol.as_ref().and_then(|sym| sym.line),
                column: frame.symbol.as_ref().and_then(|sym| sym.column),
                function_start_line: frame
                    .symbol
                    .as_ref()
                    .and_then(|sym| sym.function_start_line),
                function_start_column: frame
                    .symbol
                    .as_ref()
                    .and_then(|sym| sym.function_start_column),
                offset: frame.symbol.as_ref().map(|sym| sym.offset),
            },
            is_last,
        )
    }

    fn format_native_parts(index: usize, parts: NativeFrameDisplay<'_>, is_last: bool) -> String {
        let NativeFrameDisplay {
            func_name,
            file,
            module,
            line,
            column,
            function_start_line,
            function_start_column,
            offset,
        } = parts;
        let connector = frame_connector(is_last);
        let index_display = format!("{index:>3}").bright_black();
        let func_display = format_func_name(func_name, true);
        let source_display = if let Some(file) = file {
            let file_display = format_file_path(file, false);
            match (line, column) {
                (Some(line), Some(column)) => format!(
                    " ({file_display}:{}:{})",
                    line.to_string().green(),
                    column.to_string().bright_black()
                ),
                (Some(line), None) => format!(" ({file_display}:{})", line.to_string().green()),
                (None, _) => format!(" ({file_display})"),
            }
        } else {
            String::new()
        };
        let function_start_display = match (function_start_line, function_start_column) {
            (Some(line), Some(column)) => format!(" [start {line}:{column}]")
                .bright_black()
                .to_string(),
            (Some(line), None) => format!(" [start {line}]").bright_black().to_string(),
            _ => String::new(),
        };
        let module_display = match offset {
            Some(offset) => format!(" [{module} +0x{offset:x}]")
                .bright_black()
                .to_string(),
            None => format!(" [{module}]").bright_black().to_string(),
        };

        format!(
            "      {} {} {}{}{}{}",
            connector.bright_black(),
            index_display,
            func_display,
            source_display,
            function_start_display,
            module_display
        )
    }
}

impl Default for FrameFormatter<'_> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon::{LocationInfo, NativeSymbol, SourceLocation};

    fn make_native_frame(is_python_runtime: bool, should_ignore: Option<bool>) -> NativeFrame {
        NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: should_ignore.map(|should_ignore| {
                NativeSymbol::new(
                    "test_symbol",
                    SourceLocation {
                        line: Some(42),
                        ..Default::default()
                    },
                    "libtest.dylib",
                    0x10,
                    false,
                    should_ignore,
                )
            }),
            is_python_runtime,
        }
    }

    fn make_python_frame() -> FrameInfo {
        FrameInfo::new("test.py", LocationInfo::default(), "worker", None, false)
    }

    #[test]
    fn should_skip_native_frame_ref_for_python_runtime_without_symbol() {
        let frame = make_native_frame(true, None);
        assert!(FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&frame),
            true,
        ));
    }

    #[test]
    fn should_skip_native_frame_ref_for_ignorable_symbol() {
        let frame = make_native_frame(false, Some(true));
        assert!(FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&frame),
            true,
        ));
    }

    #[test]
    fn should_keep_visible_frame_refs_when_filtering() {
        let native = make_native_frame(false, Some(false));
        let python = make_python_frame();

        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&native),
            true,
        ));
        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&python),
            true,
        ));
    }

    #[test]
    fn should_not_skip_any_frame_refs_when_filter_disabled() {
        let runtime_native = make_native_frame(true, Some(true));
        let python = make_python_frame();

        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&runtime_native),
            false,
        ));
        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&python),
            false,
        ));
    }

    #[test]
    fn formats_native_frame_ref_with_column_start_and_offset() {
        colored::control::set_override(false);

        let frame = NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(NativeSymbol {
                name: "native_func".into(),
                file: Some("src/native.c".into()),
                line: Some(42),
                column: Some(7),
                function_start_line: Some(40),
                function_start_column: Some(3),
                module: "libnative.so".into(),
                module_basename_start: 0,
                file_basename_start: 4,
                offset: 0x123,
                is_eval_frame: false,
                should_ignore: false,
            }),
            is_python_runtime: false,
        };

        let rendered = FrameFormatter::new().format_frame_ref(0, &FrameRef::Native(&frame), true);

        assert!(rendered.contains("src/native.c:42:7"));
        assert!(rendered.contains("[start 40:3]"));
        assert!(rendered.contains("[libnative.so +0x123]"));
    }
}
