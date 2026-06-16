//! Unified frame formatting.

#[cfg(feature = "native")]
use std::borrow::Cow;

#[cfg(any(feature = "native", test))]
use chronon::FrameRef;
#[cfg(feature = "native")]
use chronon::NativeFrame;
use chronon::{FrameInfo, StackFrame, StackFrameRef};
use chronon_formats::collectors::is_importlib_frame;
use colored::Colorize;

use super::opcode_names;
use super::source::SourceProvider;
use super::PythonVersion;

/// Filters applied while rendering frames for the `dump` command.
#[derive(Copy, Clone, Debug, Default)]
pub struct DisplayFilters {
    pub runtime: bool,
    pub importlib: bool,
}

impl DisplayFilters {
    #[must_use]
    pub fn new(runtime: bool, importlib: bool) -> Self {
        Self { runtime, importlib }
    }

    /// Clear filters that only act on Python frames — they're dead weight in
    /// native-only mode and would silently drift if new ones get added.
    #[cfg(feature = "native")]
    #[must_use]
    pub fn for_native_only(mut self) -> Self {
        self.importlib = false;
        self
    }
}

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

pub fn format_start_location(lineno: i32, column: i32) -> String {
    if lineno < 0 {
        return String::new();
    }
    let mut loc = format!("{lineno}").green().to_string();
    if column >= 0 {
        // Editors use 1-based column numbers.
        loc += &format!(":{}", column + 1).bright_black().to_string();
    }
    loc
}

fn frame_label(index: usize) -> String {
    format!("Frame {index}").bright_black().bold().to_string()
}

pub struct FormattedFrame {
    text: String,
    has_source: bool,
}

impl FormattedFrame {
    fn new(text: String, has_source: bool) -> Self {
        Self { text, has_source }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn has_source(&self) -> bool {
        self.has_source
    }

    #[cfg(feature = "native")]
    fn into_text(self) -> String {
        self.text
    }
}

pub struct FrameFormatter<'a> {
    source_provider: Option<&'a mut SourceProvider>,
    show_source: bool,
    /// Python (major, minor) version for opcode name resolution.
    python_version: Option<PythonVersion>,
    show_opcodes: bool,
    source_context: usize,
}

impl<'a> FrameFormatter<'a> {
    pub fn new() -> Self {
        Self {
            source_provider: None,
            show_source: false,
            python_version: None,
            show_opcodes: false,
            source_context: 0,
        }
    }

    pub fn with_source(mut self, provider: &'a mut SourceProvider) -> Self {
        self.source_provider = Some(provider);
        self.show_source = true;
        self
    }

    pub fn with_python_version(mut self, version: PythonVersion) -> Self {
        self.python_version = Some(version);
        self
    }

    pub fn with_opcodes(mut self, show: bool) -> Self {
        self.show_opcodes = show;
        self
    }

    pub fn with_source_context(mut self, lines: usize) -> Self {
        self.source_context = lines;
        self
    }

    pub fn should_skip_frame_with_filter(
        frame: &StackFrameRef<'_>,
        filters: DisplayFilters,
    ) -> bool {
        if filters.runtime {
            if let StackFrameRef::Hybrid(StackFrame::Native(nf)) = frame {
                if nf.should_ignore {
                    return true;
                }
            }
        }
        if filters.importlib {
            if let Some(py) = frame.as_python() {
                if !py.is_synthetic() && is_importlib_frame(py.file_name.as_ref()) {
                    return true;
                }
            }
        }
        false
    }

    pub fn format_frame_info_detailed(
        &mut self,
        index: usize,
        frame: &FrameInfo,
    ) -> FormattedFrame {
        let base = self.format_frame_info_basic(index, frame);

        if self.show_source {
            if let Some(ref mut provider) = self.source_provider {
                if let Some(source_line) = provider.get_highlighted_context(
                    frame.file_name.as_ref(),
                    &frame.location,
                    self.source_context,
                ) {
                    return FormattedFrame::new(format!("{base}\n{source_line}"), true);
                }
            }
        }

        FormattedFrame::new(base, false)
    }

    #[cfg(feature = "native")]
    fn format_frame_info(&mut self, index: usize, frame: &FrameInfo) -> String {
        self.format_frame_info_detailed(index, frame).into_text()
    }

    fn format_frame_info_basic(&self, index: usize, frame: &FrameInfo) -> String {
        let func_display = format_func_name(frame.func_name.as_ref(), false);
        let file_display = format_file_path(frame.file_name.as_ref(), frame.is_synthetic());
        let loc = &frame.location;
        let loc_display = format_start_location(loc.lineno, loc.column);

        let opcode_display = match (self.show_opcodes, frame.opcode) {
            (false, _) => String::new(),
            (true, Some(op)) => {
                let name = self
                    .python_version
                    .and_then(|v| opcode_names::opcode_name(v.major, v.minor, op))
                    .unwrap_or_default();
                if name.is_empty() {
                    format!(" {}", format!("opcode:{op}").bright_black().italic())
                } else {
                    format!(" {}", format!("opcode:{name}").bright_black().italic())
                }
            }
            (true, None) => String::new(),
        };

        let index_display = frame_label(index);
        let separator = "@".bright_black();

        if loc_display.is_empty() {
            format!(
                "      {}  {} {} {}{}",
                index_display, func_display, separator, file_display, opcode_display
            )
        } else {
            format!(
                "      {}  {} {} {}:{}{}",
                index_display, func_display, separator, file_display, loc_display, opcode_display
            )
        }
    }

    pub fn format_stack_frame_detailed(
        &mut self,
        index: usize,
        frame: &StackFrameRef<'_>,
    ) -> FormattedFrame {
        match *frame {
            StackFrameRef::Python(f) => self.format_frame_info_detailed(index, f),
            StackFrameRef::Hybrid(sf) => match sf {
                StackFrame::Python(f) => self.format_frame_info_detailed(index, f),
                StackFrame::Native(f) => {
                    FormattedFrame::new(Self::format_native_frame(index, f), false)
                }
            },
        }
    }

    #[cfg(any(feature = "native", test))]
    pub fn should_skip_frame_ref_with_filter(
        frame: &FrameRef<'_>,
        filters: DisplayFilters,
    ) -> bool {
        match frame {
            FrameRef::Native(nf) => {
                filters.runtime
                    && (nf.is_python_runtime
                        || nf.symbol.as_ref().is_some_and(|sym| sym.should_ignore))
            }
            FrameRef::Python(pf) => {
                filters.importlib && !pf.is_synthetic() && is_importlib_frame(pf.file_name.as_ref())
            }
        }
    }

    #[cfg(feature = "native")]
    pub fn format_frame_ref(&mut self, index: usize, frame: &FrameRef<'_>) -> String {
        match frame {
            FrameRef::Python(f) => self.format_frame_info(index, f),
            FrameRef::Native(f) => Self::format_native_frame_ref(index, f),
        }
    }

    fn format_native_frame(index: usize, frame: &chronon::NativeFrameInfo) -> String {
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
        )
    }

    #[cfg(feature = "native")]
    fn format_native_frame_ref(index: usize, frame: &NativeFrame) -> String {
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
        )
    }

    fn format_native_parts(index: usize, parts: NativeFrameDisplay<'_>) -> String {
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
        let index_display = frame_label(index);
        let func_display = format_func_name(func_name, true);
        let source_display = if let Some(file) = file {
            let file_display = format_file_path(file, false);
            match (line, column) {
                (Some(line), Some(column)) => format!(
                    " ({file_display}:{}:{})",
                    line.to_string().green(),
                    column.to_string().bright_black()
                ),
                (Some(line), None) => {
                    format!(" ({file_display}:{})", line.to_string().green())
                }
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
            "      {}  {}{}{}{}",
            index_display, func_display, source_display, function_start_display, module_display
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
                .into()
            }),
            is_python_runtime,
        }
    }

    fn make_python_frame() -> FrameInfo {
        FrameInfo::new("test.py", LocationInfo::default(), "worker", None, false)
    }

    fn runtime_only() -> DisplayFilters {
        DisplayFilters::new(true, false)
    }

    fn importlib_only() -> DisplayFilters {
        DisplayFilters::new(false, true)
    }

    #[test]
    fn should_skip_native_frame_ref_for_python_runtime_without_symbol() {
        let frame = make_native_frame(true, None);
        assert!(FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&frame),
            runtime_only(),
        ));
    }

    #[test]
    fn should_skip_native_frame_ref_for_ignorable_symbol() {
        let frame = make_native_frame(false, Some(true));
        assert!(FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&frame),
            runtime_only(),
        ));
    }

    #[test]
    fn should_keep_visible_frame_refs_when_filtering() {
        let native = make_native_frame(false, Some(false));
        let python = make_python_frame();

        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&native),
            runtime_only(),
        ));
        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&python),
            runtime_only(),
        ));
    }

    #[test]
    fn should_not_skip_any_frame_refs_when_filter_disabled() {
        let runtime_native = make_native_frame(true, Some(true));
        let python = make_python_frame();

        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Native(&runtime_native),
            DisplayFilters::default(),
        ));
        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&python),
            DisplayFilters::default(),
        ));
    }

    fn make_importlib_frame() -> FrameInfo {
        FrameInfo::new(
            "<frozen importlib._bootstrap>",
            LocationInfo::default(),
            "_find_and_load_unlocked",
            None,
            false,
        )
    }

    #[test]
    fn importlib_filter_drops_real_and_preserves_synthetic_for_frame_ref() {
        let real = make_importlib_frame();
        let synth = FrameInfo::synthetic("<import foo.bar>");
        assert!(FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&real),
            importlib_only(),
        ));
        assert!(!FrameFormatter::should_skip_frame_ref_with_filter(
            &FrameRef::Python(&synth),
            importlib_only(),
        ));
    }

    #[test]
    fn importlib_filter_drops_real_and_preserves_synthetic_for_stack_frame_ref() {
        // Exercise both Python and Hybrid(Python) — the Hybrid arm is the only
        // one that goes through StackFrame::as_python, so a regression there
        // would only be caught by the Hybrid case.
        let real = make_importlib_frame();
        let synth = FrameInfo::synthetic("<import foo.bar>");
        let real_hybrid = StackFrame::Python(make_importlib_frame());
        let synth_hybrid = StackFrame::Python(FrameInfo::synthetic("<import baz>"));
        assert!(FrameFormatter::should_skip_frame_with_filter(
            &StackFrameRef::Python(&real),
            importlib_only(),
        ));
        assert!(!FrameFormatter::should_skip_frame_with_filter(
            &StackFrameRef::Python(&synth),
            importlib_only(),
        ));
        assert!(FrameFormatter::should_skip_frame_with_filter(
            &StackFrameRef::Hybrid(&real_hybrid),
            importlib_only(),
        ));
        assert!(!FrameFormatter::should_skip_frame_with_filter(
            &StackFrameRef::Hybrid(&synth_hybrid),
            importlib_only(),
        ));
    }

    #[test]
    fn formats_native_frame_ref_with_column_start_and_offset() {
        colored::control::set_override(false);

        let frame = NativeFrame {
            pc: 0x1234,
            sp: 0,
            symbol: Some(
                NativeSymbol::new(
                    "native_func",
                    SourceLocation {
                        file: Some("src/native.c".into()),
                        line: Some(42),
                        column: Some(7),
                        function_start_line: Some(40),
                        function_start_column: Some(3),
                    },
                    "libnative.so",
                    0x123,
                    false,
                    false,
                )
                .into(),
            ),
            is_python_runtime: false,
        };

        let rendered = FrameFormatter::new().format_frame_ref(0, &FrameRef::Native(&frame));

        assert!(rendered.contains("src/native.c:42:7"));
        assert!(rendered.contains("[start 40:3]"));
        assert!(rendered.contains("[libnative.so +0x123]"));
    }

    #[test]
    fn start_location_displays_column_one_based() {
        colored::control::set_override(false);
        assert_eq!(format_start_location(355, 16), "355:17");
    }
}
