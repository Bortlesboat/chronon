//! Unified frame formatting.

use chronon::{FrameInfo, StackFrame, StackFrameRef};
use colored::Colorize;

use super::output::symbols;
use super::source::SourceProvider;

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
}

impl<'a> FrameFormatter<'a> {
    pub fn new() -> Self {
        Self {
            source_provider: None,
            show_source: false,
            filter_python_runtime: false,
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
        let base = Self::format_frame_info_basic(index, frame, is_last);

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

    fn format_frame_info_basic(index: usize, frame: &FrameInfo, is_last: bool) -> String {
        let connector = frame_connector(is_last);
        let func_display = format_func_name(frame.func_name.as_ref(), false);
        let file_display = format_file_path(frame.file_name.as_ref(), frame.is_synthetic());
        let loc = &frame.location;
        let loc_display = format_location(loc.lineno, loc.column, loc.end_lineno, loc.end_column);

        let opcode_display = match frame.opcode {
            Some(op) => format!(" {}", format!("op={op}").bright_black().italic()),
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

    fn format_native_frame(
        index: usize,
        frame: &chronon::NativeFrameInfo,
        is_last: bool,
    ) -> String {
        let connector = frame_connector(is_last);
        let index_display = format!("{index:>3}").bright_black();
        let func_display = format_func_name(frame.func_name.as_ref(), true);
        let module_display = format!(" [{}]", frame.module.as_ref())
            .bright_black()
            .to_string();
        let loc_display = if let Some(line) = frame.line {
            format!(":{line}").green().to_string()
        } else {
            String::new()
        };

        format!(
            "      {} {} {}{}{}",
            connector.bright_black(),
            index_display,
            func_display,
            module_display,
            loc_display
        )
    }
}

impl Default for FrameFormatter<'_> {
    fn default() -> Self {
        Self::new()
    }
}
