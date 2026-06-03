//! Local-variable formatting for the dump command.

mod bindings;
mod layout;
mod multiline;
mod scan;
mod style;
mod tokens;

use bindings::{inline_arguments, render_bindings_section};
use layout::{continuation_connector, output_width, ARGUMENTS_TITLE, LOCALS_TITLE};

pub fn format_frame_locals(
    locals: &chronon::python::FrameLocals,
    is_last_frame: bool,
) -> Vec<String> {
    if locals.bindings.is_empty() {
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
            render_bindings_section(&mut lines, connector, ARGUMENTS_TITLE, args, width);
        }
    }

    if has_vars {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        render_bindings_section(
            &mut lines,
            connector,
            LOCALS_TITLE,
            locals
                .bindings
                .iter()
                .filter(|binding| !binding.is_argument),
            width,
        );
    }

    lines
}
