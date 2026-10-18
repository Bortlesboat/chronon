//! Local-variable formatting for the dump command.

mod bindings;
mod layout;

use crate::cli::value_render::Formatter;
use bindings::{inline_arguments, push_omitted_marker, render_bindings_section};
use layout::{ARGUMENTS_TITLE, GLOBALS_TITLE, LOCALS_TITLE};

pub(in crate::cli::commands) fn format_frame_locals(
    locals: &chronon_unwind::FrameLocals,
    no_truncate: bool,
    width: usize,
    formatter: &mut Formatter,
) -> Vec<String> {
    let bindings = locals.variables();
    if formatter.exhausted() || (bindings.is_empty() && !locals.truncated()) {
        return Vec::new();
    }

    let mut lines = Vec::new();

    let has_args = bindings.iter().any(|binding| binding.is_argument());
    let has_vars = bindings.iter().any(|binding| !binding.is_argument());

    if has_args {
        let args = bindings.iter().filter(|binding| binding.is_argument());
        if let Some(line) = inline_arguments(args.clone(), width, formatter) {
            let _ = formatter.push(&mut lines, line);
        } else {
            let _ = render_bindings_section(
                &mut lines,
                ARGUMENTS_TITLE,
                args,
                width,
                no_truncate,
                formatter,
            );
        }
    }

    if has_vars || locals.truncated() {
        if !lines.is_empty() {
            let _ = formatter.push(&mut lines, String::new());
        }
        let title = if locals.is_globals_namespace() {
            GLOBALS_TITLE
        } else {
            LOCALS_TITLE
        };
        let _ = render_bindings_section(
            &mut lines,
            title,
            bindings.iter().filter(|binding| !binding.is_argument()),
            width,
            no_truncate,
            formatter,
        );
        if locals.truncated() {
            let _ = push_omitted_marker(
                &mut lines,
                locals.is_globals_namespace(),
                locals.coverage(),
                formatter,
            );
        }
    }

    lines
}
