//! Local-variable formatting for the dump command.

mod bindings;
mod layout;

use crate::cli::value_render::output_width;
use bindings::{inline_arguments, push_omitted_marker, render_bindings_section};
use layout::{continuation_connector, ARGUMENTS_TITLE, GLOBALS_TITLE, LOCALS_TITLE};

pub(in crate::cli::commands) fn format_frame_locals(
    locals: &chronon_unwind::FrameLocals,
    is_last_frame: bool,
    no_truncate: bool,
) -> Vec<String> {
    if locals.bindings.is_empty() && !locals.truncated() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let connector = continuation_connector(is_last_frame);
    let width = output_width();

    let has_args = locals.bindings.iter().any(|binding| binding.is_argument);
    let has_vars = locals.bindings.iter().any(|binding| !binding.is_argument);

    if has_args {
        let args = locals.bindings.iter().filter(|binding| binding.is_argument);
        if let Some(line) = inline_arguments(connector, args.clone(), width) {
            lines.push(line);
        } else {
            render_bindings_section(
                &mut lines,
                connector,
                ARGUMENTS_TITLE,
                args,
                width,
                no_truncate,
            );
        }
    }

    if has_vars || locals.truncated() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let title = if locals.is_globals_namespace() {
            GLOBALS_TITLE
        } else {
            LOCALS_TITLE
        };
        render_bindings_section(
            &mut lines,
            connector,
            title,
            locals
                .bindings
                .iter()
                .filter(|binding| !binding.is_argument),
            width,
            no_truncate,
        );
        if locals.truncated() {
            push_omitted_marker(&mut lines, connector, locals.is_globals_namespace());
        }
    }

    lines
}
