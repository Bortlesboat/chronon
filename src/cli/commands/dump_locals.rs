//! Local-variable formatting for the dump command.

use chronon::NodeKind;
use chronon_python_engine::LocalBinding;
use colored::{ColoredString, Colorize};
use std::borrow::Cow;
use std::fmt::{self, Write};

const DEFAULT_OUTPUT_WIDTH: usize = 120;
const MIN_OUTPUT_WIDTH: usize = 80;
const MAX_OUTPUT_WIDTH: usize = 240;
const MIN_VALUE_WIDTH: usize = 24;
const MAX_INLINE_ARGUMENT_WIDTH: usize = 120;
const INLINE_ARG_VALUE_LIMIT: usize = 64;
const FRAME_INDENT: &str = "      ";
const SECTION_INDENT: &str = "       ";
const BINDING_INDENT: &str = "         ";
const ARGUMENTS_TITLE: &str = "Arguments:";
const LOCALS_TITLE: &str = "Locals:";
const ELLIPSIS: &str = "...";

#[derive(Debug)]
enum Token<'a> {
    Ellipsis,
    Str { text: &'a str, truncated: bool },
    Bytes { text: &'a str, truncated: bool },
    Number(&'a str),
    Constant(&'a str),
    DictKey(&'a str),
    Delimiter(char),
    Separator(char),
    Generic(&'a str),
    Raw(&'a str),
}

fn write_literal(
    f: &mut fmt::Formatter<'_>,
    text: &str,
    truncated: bool,
    colorize: impl Fn(&str) -> ColoredString,
) -> fmt::Result {
    if truncated {
        let body = &text[..text.len() - ELLIPSIS.len()];
        write!(f, "{}{}", colorize(body), ELLIPSIS.bright_black().italic())
    } else {
        write!(f, "{}", colorize(text))
    }
}

impl fmt::Display for Token<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Ellipsis => write!(f, "{}", ELLIPSIS.bright_black().italic()),
            Token::Str { text, truncated } => write_literal(f, text, *truncated, |s| s.green()),
            Token::Bytes { text, truncated } => {
                write_literal(f, text, *truncated, |s| s.bright_green())
            }
            Token::Number(s) => write!(f, "{}", s.yellow()),
            Token::Constant(s) => write!(f, "{}", s.magenta().bold()),
            Token::DictKey(s) => write!(f, "{}", s.bright_cyan()),
            Token::Delimiter(ch) => write!(f, "{}", ch.to_string().bright_blue().bold()),
            Token::Separator(ch) => write!(f, "{}", ch.to_string().bright_black()),
            Token::Generic(s) => write!(f, "{}", style_generic_value(s)),
            Token::Raw(s) => write!(f, "{s}"),
        }
    }
}

struct ContainerTokenizer<'a> {
    value: &'a str,
    pos: usize,
}

impl<'a> ContainerTokenizer<'a> {
    fn peek_is_dict_key(&self, abs_end: usize) -> bool {
        self.value[abs_end..].trim_start().starts_with(':')
    }

    fn emit(
        &mut self,
        rest: &'a str,
        end: usize,
        make_token: impl FnOnce(&'a str) -> Token<'a>,
    ) -> Token<'a> {
        let text = &rest[..end];
        let is_key = self.peek_is_dict_key(self.pos + end);
        self.pos += end;
        if is_key {
            Token::DictKey(text)
        } else {
            make_token(text)
        }
    }
}

impl<'a> Iterator for ContainerTokenizer<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        if self.pos >= self.value.len() {
            return None;
        }

        let rest: &'a str = &self.value[self.pos..];

        if rest.starts_with(ELLIPSIS) {
            self.pos += ELLIPSIS.len();
            return Some(Token::Ellipsis);
        }

        if rest.starts_with("b\"") || rest.starts_with("b'") {
            let (end, closed) = scan_quoted_rel(rest, 1);
            return Some(self.emit(rest, end, |text| Token::Bytes {
                text,
                truncated: !closed && text.ends_with(ELLIPSIS),
            }));
        }

        let ch = rest.chars().next()?;

        if ch == '"' || ch == '\'' {
            let (end, closed) = scan_quoted_rel(rest, 0);
            return Some(self.emit(rest, end, |text| Token::Str {
                text,
                truncated: !closed && text.ends_with(ELLIPSIS),
            }));
        }

        if starts_number_rel(rest) {
            let end = scan_number_rel(rest);
            return Some(self.emit(rest, end, Token::Number));
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let end = scan_ascii_word_rel(rest);
            return Some(self.emit(rest, end, |word| {
                if matches!(word, "None" | "True" | "False") {
                    Token::Constant(word)
                } else {
                    Token::Raw(word)
                }
            }));
        }

        if matches!(ch, '[' | ']' | '(' | ')' | '{' | '}') {
            self.pos += ch.len_utf8();
            return Some(Token::Delimiter(ch));
        }

        if matches!(ch, ',' | ':') {
            self.pos += ch.len_utf8();
            return Some(Token::Separator(ch));
        }

        if ch == '<' {
            let end = scan_angle_rel(rest);
            return Some(self.emit(rest, end, Token::Generic));
        }

        let len = ch.len_utf8();
        let text = &rest[..len];
        self.pos += len;
        Some(Token::Raw(text))
    }
}

fn tokenize_container(value: &str) -> ContainerTokenizer<'_> {
    ContainerTokenizer { value, pos: 0 }
}

fn scan_quoted_rel(slice: &str, quote_at: usize) -> (usize, bool) {
    let Some(quote) = slice[quote_at..].chars().next() else {
        return (slice.len(), false);
    };
    let after_quote = quote_at + quote.len_utf8();
    let mut escaped = false;

    for (offset, ch) in slice[after_quote..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == quote {
            return (after_quote + offset + ch.len_utf8(), true);
        }
    }

    (slice.len(), false)
}

fn scan_while(slice: &str, pred: impl Fn(char) -> bool) -> usize {
    slice
        .char_indices()
        .find(|(_, ch)| !pred(*ch))
        .map(|(i, _)| i)
        .unwrap_or(slice.len())
}

fn scan_number_rel(slice: &str) -> usize {
    scan_while(slice, |ch| {
        ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.' | '_' | 'e' | 'E')
    })
}

fn scan_ascii_word_rel(slice: &str) -> usize {
    scan_while(slice, |ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn scan_angle_rel(slice: &str) -> usize {
    slice.find('>').map(|p| p + 1).unwrap_or(slice.len())
}

fn starts_number_rel(slice: &str) -> bool {
    let mut chars = slice.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_digit() => true,
        Some('-') => chars.next().is_some_and(|ch| ch.is_ascii_digit()),
        _ => false,
    }
}

fn is_truncated_quoted(text: &str, quote_at: usize) -> bool {
    text.ends_with(ELLIPSIS) && !scan_quoted_rel(text, quote_at).1
}

fn output_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(MIN_OUTPUT_WIDTH, MAX_OUTPUT_WIDTH))
        .unwrap_or(DEFAULT_OUTPUT_WIDTH)
}

fn chars_count(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> Cow<'_, str> {
    if chars_count(value) <= max_chars {
        return Cow::Borrowed(value);
    }
    if max_chars <= ELLIPSIS.len() {
        return Cow::Owned(ELLIPSIS[..max_chars].to_string());
    }
    let target = max_chars - ELLIPSIS.len();
    let byte_end = value
        .char_indices()
        .nth(target)
        .map(|(i, _)| i)
        .unwrap_or(value.len());
    let mut out = String::with_capacity(byte_end + ELLIPSIS.len());
    out.push_str(&value[..byte_end]);
    out.push_str(ELLIPSIS);
    Cow::Owned(out)
}

fn style_binding_name(name: &str) -> String {
    name.cyan().bold().to_string()
}

fn style_section_title(title: &str) -> String {
    match title {
        ARGUMENTS_TITLE => ARGUMENTS_TITLE.cyan().bold().underline().to_string(),
        LOCALS_TITLE => LOCALS_TITLE.yellow().bold().underline().to_string(),
        _ => title.white().bold().to_string(),
    }
}

fn style_separator(value: &str) -> String {
    value.bright_black().to_string()
}

fn style_delimiter(value: &str) -> String {
    value.bright_blue().bold().to_string()
}

fn style_truncation(value: &str) -> String {
    value.bright_black().italic().to_string()
}

fn style_generic_value(value: &str) -> String {
    if value == "<?>" || value == "<recursion>" {
        return style_truncation(value);
    }

    if let Some(inner) = value.strip_prefix('<').and_then(|v| v.strip_suffix('>')) {
        if let Some((type_name, addr)) = inner.split_once(" at ") {
            return format!(
                "{}{}{}{}{}",
                "<".bright_black(),
                type_name.white().italic(),
                " at ".bright_black(),
                addr.bright_black().italic(),
                ">".bright_black()
            );
        }
    }

    value.white().to_string()
}

fn style_value(value: &str, kind: NodeKind) -> String {
    match kind {
        NodeKind::None | NodeKind::Bool => Token::Constant(value).to_string(),
        NodeKind::Int | NodeKind::Float => Token::Number(value).to_string(),
        NodeKind::String => Token::Str {
            text: value,
            truncated: is_truncated_quoted(value, 0),
        }
        .to_string(),
        NodeKind::Bytes => Token::Bytes {
            text: value,
            truncated: is_truncated_quoted(value, 1),
        }
        .to_string(),
        NodeKind::Generic => Token::Generic(value).to_string(),
        NodeKind::List | NodeKind::Tuple | NodeKind::Dict | NodeKind::Set => {
            style_container_value(value)
        }
    }
}

fn style_container_value(value: &str) -> String {
    let mut out = String::new();
    for token in tokenize_container(value) {
        let _ = write!(out, "{token}");
    }
    out
}

fn section_header(title: &str) -> String {
    format!(
        "{FRAME_INDENT}{SECTION_INDENT}{}",
        style_section_title(title)
    )
}

fn value_width_budget(width: usize, indent: &str, name: &str, suffix_len: usize) -> usize {
    let used = FRAME_INDENT.len() + chars_count(indent) + chars_count(name) + suffix_len;
    width.saturating_sub(used).max(MIN_VALUE_WIDTH)
}

fn binding_line(binding: &LocalBinding, width: usize) -> String {
    let budget = value_width_budget(width, BINDING_INDENT, &binding.name, 2);
    let value = truncate_chars(&binding.value, budget);
    format!(
        "{FRAME_INDENT}{BINDING_INDENT}{}: {}",
        style_binding_name(&binding.name),
        style_value(&value, binding.kind)
    )
}

fn inline_arguments(args: &[&LocalBinding], width: usize) -> Option<String> {
    let envelope_len = FRAME_INDENT.len() + SECTION_INDENT.len() + ARGUMENTS_TITLE.len() + 3;
    let max_raw_inner = width
        .min(MAX_INLINE_ARGUMENT_WIDTH)
        .saturating_sub(envelope_len);

    let mut raw_inner_len = 0usize;
    let mut styled_inner = String::new();

    for (idx, binding) in args.iter().enumerate() {
        let value_len = chars_count(&binding.value);
        if value_len > INLINE_ARG_VALUE_LIMIT {
            return None;
        }

        let name_len = chars_count(&binding.name);
        let entry_len = name_len + 2 + value_len;
        let separator_len = if idx > 0 { 2 } else { 0 };
        if raw_inner_len + separator_len + entry_len > max_raw_inner {
            return None;
        }
        raw_inner_len += separator_len + entry_len;

        if idx > 0 {
            styled_inner.push_str(&style_separator(", "));
        }
        styled_inner.push_str(&style_binding_name(&binding.name));
        styled_inner.push_str(&style_separator(": "));
        styled_inner.push_str(&style_value(&binding.value, binding.kind));
    }

    Some(format!(
        "{FRAME_INDENT}{SECTION_INDENT}{} {}{}{}",
        style_section_title(ARGUMENTS_TITLE),
        style_delimiter("("),
        styled_inner,
        style_delimiter(")")
    ))
}

fn render_bindings_section(
    lines: &mut Vec<String>,
    title: &str,
    bindings: &[&LocalBinding],
    width: usize,
) {
    lines.push(section_header(title));
    for binding in bindings {
        lines.push(binding_line(binding, width));
    }
}

pub fn format_frame_locals(locals: &chronon::python::FrameLocals) -> Vec<String> {
    if locals.bindings.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let width = output_width();

    let args: Vec<_> = locals.bindings.iter().filter(|b| b.is_argument).collect();
    let vars: Vec<_> = locals.bindings.iter().filter(|b| !b.is_argument).collect();

    if !args.is_empty() {
        if let Some(line) = inline_arguments(&args, width) {
            lines.push(line);
        } else {
            render_bindings_section(&mut lines, ARGUMENTS_TITLE, &args, width);
        }
    }

    if !vars.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        render_bindings_section(&mut lines, LOCALS_TITLE, &vars, width);
    }

    lines
}
