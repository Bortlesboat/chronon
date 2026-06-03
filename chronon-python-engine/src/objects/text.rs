const ELLIPSIS: &str = "...";

pub(crate) fn chars_count(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    }
}

pub(crate) fn cap_to_chars(value: String, max_chars: usize) -> String {
    if chars_count(&value) <= max_chars {
        return value;
    }
    if max_chars <= ELLIPSIS.len() {
        return ELLIPSIS[..max_chars].to_string();
    }

    let mut out = String::new();
    for ch in value.chars().take(max_chars - ELLIPSIS.len()) {
        out.push(ch);
    }
    out.push_str(ELLIPSIS);
    out
}
