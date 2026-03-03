//! Local-variable formatting for the dump command.

use chronon::NodeKind;
use colored::Colorize;

fn continuation_connector(is_last_frame: bool) -> &'static str {
    if is_last_frame {
        " "
    } else {
        "│"
    }
}

fn style_value(value: &str, kind: NodeKind) -> colored::ColoredString {
    match kind {
        NodeKind::None | NodeKind::Bool => value.magenta(),
        NodeKind::Int | NodeKind::Float => value.yellow(),
        NodeKind::String | NodeKind::Bytes => value.green(),
        NodeKind::List | NodeKind::Tuple | NodeKind::Dict | NodeKind::Set => value.bright_blue(),
        NodeKind::Generic => value.normal(),
    }
}

pub fn format_frame_locals(
    locals: &chronon::python::FrameLocals,
    is_last_frame: bool,
) -> Vec<String> {
    if locals.bindings.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let connector = continuation_connector(is_last_frame).bright_black();

    let args: Vec<_> = locals.bindings.iter().filter(|b| b.is_argument).collect();
    let vars: Vec<_> = locals.bindings.iter().filter(|b| !b.is_argument).collect();

    if !args.is_empty() {
        lines.push(format!(
            "      {}     {}",
            connector,
            "Arguments:".bright_black().italic()
        ));
        for binding in args {
            lines.push(format!(
                "      {}       {}: {}",
                connector,
                binding.name.cyan(),
                style_value(&binding.value, binding.kind)
            ));
        }
    }

    if !vars.is_empty() {
        lines.push(format!(
            "      {}     {}",
            connector,
            "Locals:".bright_black().italic()
        ));
        for binding in vars {
            lines.push(format!(
                "      {}       {}: {}",
                connector,
                binding.name.cyan(),
                style_value(&binding.value, binding.kind)
            ));
        }
    }

    lines
}
