//! Owned Python data. Capture and presentation use this module independently.

/// The Python type of a value, such as an integer or a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    None,
    Bool,
    Int,
    Float,
    String,
    Bytes,
    List,
    Tuple,
    Dict,
    Set,
    Generic,
}

/// Why capture could not establish a complete value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopReason {
    ReadError,
    WorkLimit,
    StorageLimit,
    OccurrenceLimit,
    ScanLimit,
    DepthLimit,
    InvalidData,
}

/// What the reader knows about data missing from the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MissingData {
    /// The source ended successfully.
    None,
    /// The reader found more data but did not count all of it.
    Unknown,
    /// The exact number of missing items or characters.
    Count(usize),
    /// The reader stopped before it could check for missing data.
    Unverified(StopReason),
}

impl MissingData {
    #[must_use]
    pub const fn is_some(self) -> bool {
        !matches!(self, Self::None | Self::Count(0))
    }

    /// Add known display omissions without erasing uncertain source coverage.
    #[must_use]
    pub const fn combine(self, extra: usize) -> Self {
        match self {
            Self::Unverified(reason) => Self::Unverified(reason),
            Self::Unknown => Self::Unknown,
            Self::None if extra == 0 => Self::None,
            Self::None => Self::Count(extra),
            Self::Count(count) => match count.checked_add(extra) {
                Some(total) => Self::Count(total),
                None => Self::Unknown,
            },
        }
    }

    pub(crate) const fn build(total: usize, captured: usize) -> Self {
        if total > captured {
            Self::Count(total - captured)
        } else {
            Self::None
        }
    }
}

/// A piece of captured data and a record of what is missing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CapturedPart<T> {
    pub value: T,
    pub omitted: MissingData,
}

impl<T> CapturedPart<T> {
    #[must_use]
    pub const fn complete(value: T) -> Self {
        Self {
            value,
            omitted: MissingData::None,
        }
    }

    #[must_use]
    pub const fn partial(value: T, omitted: MissingData) -> Self {
        Self { value, omitted }
    }
}

impl CapturedPart<String> {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }
}

/// Python code points, including lone surrogates. Clones share immutable data.
#[derive(Debug, Clone)]
pub struct PythonString {
    points: std::sync::Arc<Vec<u32>>,
    len: usize,
}

impl PythonString {
    #[must_use]
    pub fn from_codepoints(points: Vec<u32>) -> Option<Self> {
        if points.iter().any(|point| *point > 0x10ffff) {
            return None;
        }
        Some(Self::from_validated_codepoints(points))
    }

    /// Capture decoders use this after proving each point is in Python's range.
    pub(in crate::objects) fn from_validated_codepoints(points: Vec<u32>) -> Self {
        let len = points.len();
        Self {
            points: std::sync::Arc::new(points),
            len,
        }
    }

    /// The decoded vector and its shared-ownership allocation, charged once.
    #[must_use]
    pub fn allocation_bytes(codepoints: usize) -> usize {
        codepoints
            .saturating_mul(std::mem::size_of::<u32>())
            .saturating_add(std::mem::size_of::<Vec<u32>>() + 2 * std::mem::size_of::<usize>())
    }

    #[must_use]
    pub(crate) fn into_prefix(mut self, limit: usize) -> CapturedPart<Self> {
        let omitted = MissingData::build(self.len, limit);
        self.len = self.len.min(limit);
        CapturedPart::partial(self, omitted)
    }

    #[must_use]
    pub fn codepoints(&self) -> &[u32] {
        &self.points[..self.len]
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn equals_str(&self, text: &str) -> bool {
        self.codepoints()
            .iter()
            .copied()
            .eq(text.chars().map(u32::from))
    }

    /// A lone surrogate is an error, never replacement text or an escape.
    #[must_use]
    pub fn to_utf8(&self) -> Option<String> {
        self.codepoints()
            .iter()
            .map(|point| char::from_u32(*point))
            .collect()
    }
}

impl PartialEq for PythonString {
    fn eq(&self, other: &Self) -> bool {
        self.codepoints() == other.codepoints()
    }
}
impl Eq for PythonString {}
impl std::hash::Hash for PythonString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.codepoints().hash(state);
    }
}
impl Default for PythonString {
    fn default() -> Self {
        Self::from_validated_codepoints(Vec::new())
    }
}
impl From<&str> for PythonString {
    fn from(value: &str) -> Self {
        let points: Vec<u32> = value.chars().map(u32::from).collect();
        Self::from_validated_codepoints(points)
    }
}
impl From<String> for PythonString {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

/// An index into a captured value table. It is never a target address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValueIndex(usize);

impl ValueIndex {
    #[must_use]
    pub const fn new(index: usize) -> Self {
        Self(index)
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidValue {
    MissingRoot,
    InvalidChild,
    NonForwardEdge,
}

/// One captured value with read-only access to its entries.
/// Each child refers to a later entry in the table.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedValue {
    root: ValueIndex,
    entries: Vec<ValueEntry>,
}

impl CapturedValue {
    /// Validate local references and prevent cycles in manually constructed data.
    pub fn new(root: ValueIndex, entries: Vec<ValueEntry>) -> Result<Self, InvalidValue> {
        if root.index() >= entries.len() {
            return Err(InvalidValue::MissingRoot);
        }
        for (index, node) in entries.iter().enumerate() {
            if let ValueEntry::Children { items, .. } = node {
                for edge in items {
                    let (first, second) = edge.children();
                    for child in [Some(first), second].into_iter().flatten() {
                        if child.index() >= entries.len() {
                            return Err(InvalidValue::InvalidChild);
                        }
                        if child.index() <= index {
                            return Err(InvalidValue::NonForwardEdge);
                        }
                    }
                }
            }
        }
        Ok(Self { root, entries })
    }

    /// Take the finished table. Capture only creates children after their parents.
    pub(in crate::objects) fn from_capture(root: ValueIndex, entries: Vec<ValueEntry>) -> Self {
        Self { root, entries }
    }

    #[must_use]
    pub fn simple(value: SimpleValue) -> Self {
        Self {
            root: ValueIndex::new(0),
            entries: vec![ValueEntry::Simple(value)],
        }
    }

    #[must_use]
    pub const fn root(&self) -> ValueIndex {
        self.root
    }

    #[must_use]
    pub fn entry(&self, id: ValueIndex) -> Option<&ValueEntry> {
        self.entries.get(id.index())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// One table entry. It holds a simple value or a group of children.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueEntry {
    Simple(SimpleValue),
    Children {
        kind: ValueKind,
        /// Original C type-name bytes, without quoting or lossy conversion.
        type_name: CapturedPart<Vec<u8>>,
        items: Vec<ChildItem>,
        omitted: MissingData,
    },
}

/// The operating system rules for a file path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathType {
    Posix,
    Windows,
}

/// A captured value with no child entries.
#[derive(Debug, Clone, PartialEq)]
pub enum SimpleValue {
    None,
    Bool(bool),
    Int(i64),
    /// Exact IEEE-754 bits, including signed zero and NaN payloads.
    Float(u64),
    Str(CapturedPart<PythonString>),
    Bytes(CapturedPart<Vec<u8>>),
    Path {
        type_name: CapturedPart<Vec<u8>>,
        flavor: PathType,
        path: CapturedPart<PythonString>,
    },
    Addr {
        type_name: CapturedPart<Vec<u8>>,
        addr: usize,
    },
    Status(ValueStatus),
}

/// Why an entry has no value to display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueStatus {
    Unknown,
    Recursion,
    Unavailable(StopReason),
}

/// A child value, a dictionary pair, or a named attribute.
#[derive(Debug, Clone, PartialEq)]
pub enum ChildItem {
    Value(ValueIndex),
    KeyValue {
        key: ValueIndex,
        value: ValueIndex,
    },
    Attr {
        label: CapturedPart<PythonString>,
        value: ValueIndex,
    },
}

impl ChildItem {
    pub(in crate::objects) const fn children(&self) -> (ValueIndex, Option<ValueIndex>) {
        match self {
            Self::Value(value) | Self::Attr { value, .. } => (*value, None),
            Self::KeyValue { key, value } => (*key, Some(*value)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertainty_and_overflow_do_not_become_exact_counts() {
        assert_eq!(
            MissingData::Unverified(StopReason::ReadError).combine(2),
            MissingData::Unverified(StopReason::ReadError)
        );
        assert_eq!(
            MissingData::Count(usize::MAX).combine(1),
            MissingData::Unknown
        );
        assert!(!MissingData::Count(0).is_some());
    }

    #[test]
    fn python_surrogates_remain_distinct_codepoints() {
        let text = PythonString::from_codepoints(vec![0xd83e, 0xdd80, 0x1f980]).unwrap();
        assert_eq!(text.len(), 3);
        assert!(text.to_utf8().is_none());
        assert!(PythonString::from_codepoints(vec![0x110000]).is_none());
    }

    #[test]
    fn clipping_and_cloning_share_payload_but_compare_visible_codepoints() {
        use std::hash::{Hash, Hasher};
        let text = PythonString::from("abcdef");
        let prefix = text.clone().into_prefix(3);
        assert_eq!(prefix.value, PythonString::from("abc"));
        assert_eq!(prefix.omitted, MissingData::Count(3));
        assert!(std::sync::Arc::ptr_eq(&text.points, &prefix.value.points));
        let hash = |value: &PythonString| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            value.hash(&mut hasher);
            hasher.finish()
        };
        assert_eq!(hash(&prefix.value), hash(&PythonString::from("abc")));
        assert_eq!(text.codepoints(), &[97, 98, 99, 100, 101, 102]);
    }

    #[test]
    fn invalid_local_references_are_rejected() {
        let composite = |child| ValueEntry::Children {
            kind: ValueKind::List,
            type_name: CapturedPart::complete(Vec::new()),
            items: vec![ChildItem::Value(ValueIndex::new(child))],
            omitted: MissingData::None,
        };
        assert_eq!(
            CapturedValue::new(ValueIndex::new(0), vec![composite(0)]),
            Err(InvalidValue::NonForwardEdge)
        );
        assert_eq!(
            CapturedValue::new(ValueIndex::new(0), vec![composite(1)]),
            Err(InvalidValue::InvalidChild)
        );
        assert!(CapturedValue::new(
            ValueIndex::new(0),
            vec![composite(1), ValueEntry::Simple(SimpleValue::None)]
        )
        .is_ok());
    }
}
