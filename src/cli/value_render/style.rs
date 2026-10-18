//! Explicit token styles. The caller resolves terminal color once.

#[derive(Clone, Copy)]
pub(crate) enum Style {
    Arguments,
    Section,
    Name,
    Key,
    String,
    Bytes,
    Number,
    Constant,
    Delimiter,
    Separator,
    Omission,
    Type,
}

impl Style {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Arguments => "1;4;36",
            Self::Section => "1;4;33",
            Self::Name => "1;36",
            Self::Key => "96",
            Self::String => "32",
            Self::Bytes => "92",
            Self::Number => "33",
            Self::Constant => "1;35",
            Self::Delimiter => "1;94",
            Self::Separator => "90",
            Self::Omission => "3;90",
            Self::Type => "3;37",
        }
    }
}
