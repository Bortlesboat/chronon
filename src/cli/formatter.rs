//! Unified frame formatting.

use chronon::{FrameInfo, FrameRef, NativeFrame};
use chronon_formats::collectors::is_importlib_frame;
use chronon_formats::opcodes;

use super::source::SourceSnapshot;
use super::PythonVersion;

/// Filters applied while rendering frames for the `dump` command.
#[derive(Copy, Clone, Default)]
pub(super) struct DisplayFilters {
    pub(super) runtime: bool,
    pub(super) importlib: bool,
}

impl DisplayFilters {
    #[must_use]
    pub(super) fn new(runtime: bool, importlib: bool) -> Self {
        Self { runtime, importlib }
    }

    /// Clear filters that only act on Python frames, they're dead weight in
    /// native-only mode and would silently drift if new ones get added.
    #[must_use]
    pub(super) fn for_native_only(mut self) -> Self {
        self.importlib = false;
        self
    }
}

/// Apply a style using the dump's resolved color option.
pub(super) fn style_text(text: &str, style: &str, color: bool) -> String {
    if color && !text.is_empty() {
        format!("\x1b[{style}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn format_func_name(name: &str, is_native: bool, color: bool) -> String {
    if name == "<module>" {
        style_text(name, "3;90", color)
    } else if is_native || name == "<native>" {
        style_text(name, "3;35", color)
    } else if name.starts_with('<') && name.ends_with('>') {
        style_text(name, "90", color)
    } else {
        style_text(name, "1;33", color)
    }
}

fn format_file_path(path: &str, is_synthetic: bool, color: bool) -> String {
    if is_synthetic {
        style_text("~", "3;90", color)
    } else if let Some(last_slash) = path.rfind('/') {
        let (dir, name) = path.split_at(last_slash + 1);
        format!(
            "{}{}",
            style_text(dir, "90", color),
            style_text(name, "34", color)
        )
    } else {
        style_text(path, "34", color)
    }
}

fn format_start_location(lineno: i32, column: i32, color: bool) -> String {
    if lineno < 0 {
        return String::new();
    }
    let mut loc = style_text(&lineno.to_string(), "32", color);
    if column >= 0 {
        // Editors use 1-based column numbers.
        loc += &style_text(&format!(":{}", column + 1), "90", color);
    }
    loc
}

fn frame_label(index: usize, color: bool) -> String {
    style_text(&format!("Frame {index}"), "1;90", color)
}

/// Rendered frame plus whether source context was appended.
pub(super) struct FormattedFrame {
    text: String,
    has_source: bool,
}

impl FormattedFrame {
    fn new(text: String, has_source: bool) -> Self {
        Self { text, has_source }
    }

    pub(super) fn has_source(&self) -> bool {
        self.has_source
    }

    pub(super) fn into_text(self) -> String {
        self.text
    }
}

/// Stateful dump formatter with optional source and opcode context.
pub(super) struct FrameFormatter<'a> {
    color: bool,
    source: Option<&'a SourceSnapshot>,
    /// Python (major, minor) version for opcode name resolution.
    python_version: Option<PythonVersion>,
    show_opcodes: bool,
    source_context: usize,
    source_bytes: usize,
    source_limit_reported: bool,
}

impl<'a> FrameFormatter<'a> {
    pub(super) fn new(color: bool) -> Self {
        Self {
            color,
            source: None,
            python_version: None,
            show_opcodes: false,
            source_context: 0,
            source_bytes: 8 << 20,
            source_limit_reported: false,
        }
    }

    pub(super) fn with_source(mut self, source: &'a SourceSnapshot) -> Self {
        self.source = Some(source);
        self
    }

    pub(super) fn with_python_version(mut self, version: PythonVersion) -> Self {
        self.python_version = Some(version);
        self
    }

    pub(super) fn with_opcodes(mut self, show: bool) -> Self {
        self.show_opcodes = show;
        self
    }

    pub(super) fn with_source_context(mut self, lines: usize) -> Self {
        self.source_context = lines;
        self
    }

    fn format_frame_info_detailed(&mut self, index: usize, frame: &FrameInfo) -> FormattedFrame {
        let mut text = self.format_frame_info_basic(index, frame);
        let mut has_source = false;
        if let Some(source) = self.source {
            if let Some(context) = source.get_highlighted_context(
                frame.file_name.as_ref(),
                &frame.location,
                self.source_context,
                &mut self.source_bytes,
                self.color,
            ) {
                text.push('\n');
                text.push_str(&context);
                has_source = true;
            }
            if self.source_bytes == 0 && !self.source_limit_reported {
                text.push_str(
                    "\n          ... remaining source context omitted: format limit reached",
                );
                self.source_limit_reported = true;
            }
        }
        FormattedFrame::new(text, has_source)
    }

    fn format_frame_info_basic(&self, index: usize, frame: &FrameInfo) -> String {
        let func_display = format_func_name(frame.func_name.as_ref(), false, self.color);
        let file_display =
            format_file_path(frame.file_name.as_ref(), frame.is_synthetic(), self.color);
        let loc = &frame.location;
        let loc_display = format_start_location(loc.lineno, loc.column, self.color);

        let opcode_display = match (self.show_opcodes, frame.opcode) {
            (false, _) | (true, None) => String::new(),
            (true, Some(op)) => {
                let name = self
                    .python_version
                    .and_then(|v| opcodes::opcode_name(v.major, v.minor, op))
                    .unwrap_or_default();
                if name.is_empty() {
                    format!(
                        " {}",
                        style_text(&format!("opcode:{op}"), "3;90", self.color)
                    )
                } else {
                    format!(
                        " {}",
                        style_text(&format!("opcode:{name}"), "3;90", self.color)
                    )
                }
            }
        };

        let index_display = frame_label(index, self.color);
        let separator = style_text("@", "90", self.color);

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

    pub(super) fn should_skip_frame_ref_with_filter(
        frame: &FrameRef<'_>,
        filters: DisplayFilters,
    ) -> bool {
        match frame {
            FrameRef::Native(nf) => {
                filters.runtime
                    && (nf.is_python_runtime
                        || nf.symbol().is_some_and(|sym| sym.is_python_runtime))
            }
            FrameRef::Python(pf) => {
                filters.importlib && !pf.is_synthetic() && is_importlib_frame(pf.file_name.as_ref())
            }
        }
    }

    pub(super) fn format_frame_ref_detailed(
        &mut self,
        index: usize,
        frame: &FrameRef<'_>,
    ) -> FormattedFrame {
        match frame {
            FrameRef::Python(f) => self.format_frame_info_detailed(index, f),
            FrameRef::Native(f) => {
                FormattedFrame::new(self.format_native_frame_ref(index, f), false)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn format_frame_ref(&mut self, index: usize, frame: &FrameRef<'_>) -> String {
        self.format_frame_ref_detailed(index, frame).into_text()
    }

    fn format_native_frame_ref(&self, index: usize, frame: &NativeFrame) -> String {
        let frame_ref = FrameRef::Native(frame);
        let func_name = frame_ref.display_name();
        let symbol = frame.symbol();
        let file = symbol.and_then(|sym| sym.file());
        let module = frame_ref.module_or_unknown();
        let line = symbol.and_then(|sym| sym.line());
        let column = symbol.and_then(|sym| sym.column());
        let function_start_line = symbol.and_then(|sym| sym.function_start_line());
        let function_start_column = symbol.and_then(|sym| sym.function_start_column());
        let offset = frame.module_offset();
        let index_display = frame_label(index, self.color);
        let func_display = format_func_name(&func_name, true, self.color);
        let source_display = if let Some(file) = file {
            let file_display = format_file_path(file, false, self.color);
            match (line, column) {
                (Some(line), Some(column)) => format!(
                    " ({file_display}:{}:{})",
                    style_text(&line.to_string(), "32", self.color),
                    style_text(&column.to_string(), "90", self.color)
                ),
                (Some(line), None) => {
                    format!(
                        " ({file_display}:{})",
                        style_text(&line.to_string(), "32", self.color)
                    )
                }
                (None, _) => format!(" ({file_display})"),
            }
        } else {
            String::new()
        };
        let function_start_display = match (function_start_line, function_start_column) {
            (Some(line), Some(column)) => {
                style_text(&format!(" [start {line}:{column}]"), "90", self.color)
            }
            (Some(line), None) => style_text(&format!(" [start {line}]"), "90", self.color),
            _ => String::new(),
        };
        let module_display = match offset {
            Some(offset) => style_text(&format!(" [{module} +0x{offset:x}]"), "90", self.color),
            None => style_text(&format!(" [{module}]"), "90", self.color),
        };

        format!(
            "      {}  {}{}{}{}",
            index_display, func_display, source_display, function_start_display, module_display
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chronon::LocationInfo;
    use chronon_unwind::{NativeFrameResolution, NativeSymbol, SourceLocation};

    fn make_native_frame(
        is_python_runtime: bool,
        symbol_is_python_runtime: Option<bool>,
    ) -> NativeFrame {
        NativeFrame {
            pc: 0x1234,
            resolution: symbol_is_python_runtime.map_or(
                NativeFrameResolution::Unknown,
                |is_python_runtime| {
                    let source = SourceLocation {
                        line: Some(42),
                        ..Default::default()
                    };
                    let symbol = if is_python_runtime {
                        NativeSymbol::python_runtime("test_symbol", source, "libtest.dylib", 0x10)
                    } else {
                        NativeSymbol::new("test_symbol", source, "libtest.dylib", 0x10)
                    };
                    NativeFrameResolution::Symbol(symbol.into())
                },
            ),
            is_python_runtime,
            kind: Default::default(),
        }
    }

    fn make_python_frame() -> FrameInfo {
        FrameInfo {
            file_name: "test.py".into(),
            location: LocationInfo::default(),
            func_name: "worker".into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }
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
        FrameInfo {
            file_name: "<frozen importlib._bootstrap>".into(),
            location: LocationInfo::default(),
            func_name: "_find_and_load_unlocked".into(),
            opcode: None,
            entry_frame: Default::default(),
            basename_start: 0,
        }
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
    fn formats_native_frame_ref_with_column_start_and_offset() {
        let frame = NativeFrame {
            pc: 0x1234,
            resolution: NativeFrameResolution::Symbol(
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
                )
                .into(),
            ),
            is_python_runtime: false,
            kind: Default::default(),
        };

        let rendered = FrameFormatter::new(false).format_frame_ref(0, &FrameRef::Native(&frame));

        assert!(rendered.contains("src/native.c:42:7"));
        assert!(rendered.contains("[start 40:3]"));
        assert!(rendered.contains("[libnative.so +0x123]"));
    }

    #[test]
    fn start_location_displays_column_one_based() {
        assert_eq!(format_start_location(355, 16, false), "355:17");
    }

    #[test]
    fn explicit_color_preserves_python_and_native_frame_text() {
        let mut python = make_python_frame();
        python.opcode = Some(42);
        let native = make_native_frame(false, Some(false));
        for frame in [FrameRef::Python(&python), FrameRef::Native(&native)] {
            let plain = FrameFormatter::new(false)
                .with_opcodes(true)
                .format_frame_ref(0, &frame);
            let colored = FrameFormatter::new(true)
                .with_opcodes(true)
                .format_frame_ref(0, &frame);
            assert!(!plain.contains('\x1b'));
            assert!(colored.contains('\x1b'));
            assert_eq!(chronon_test_support::strip_ansi(&colored), plain);
            assert_eq!(
                FrameFormatter::new(false)
                    .with_opcodes(true)
                    .format_frame_ref(0, &frame),
                plain
            );
        }
    }
}
