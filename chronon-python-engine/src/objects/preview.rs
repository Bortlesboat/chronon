//! Structured previews of remote Python objects.
//!
//! The engine reads Python objects into *data*, never into display strings.
//! [`Bounded<T>`] is the atom of that contract: a value we kept plus how much
//! source data we dropped getting it ([`Omitted`]).
//!
//! [`Preview`] builds on that atom: a tree of a value's *structure* (scalars,
//! containers, their children) with per-node omission metadata.

use super::graph::NodeKind;

/// How much source data a preview left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Omitted {
    /// Nothing was dropped — the value is complete.
    None,

    /// Some amount was dropped, but we can't report a count.
    Unknown,

    /// Exactly `n` source units were dropped (characters, bytes, or container
    /// elements, depending on the producer).
    Count(usize),
}

impl Omitted {
    #[must_use]
    pub fn is_some(self) -> bool {
        !matches!(self, Omitted::None)
    }

    /// Fold `extra` newly-dropped units into this omission. Used when a later
    /// stage drops more on top of what the reader already dropped:
    /// - a bare `Unknown` stays bare
    /// - otherwise counts add, and dropping `0` more is a no-op.
    #[must_use]
    pub fn combine(self, extra: usize) -> Omitted {
        match self {
            Omitted::Unknown => Omitted::Unknown,
            Omitted::None if extra == 0 => Omitted::None,
            Omitted::None => Omitted::Count(extra),
            Omitted::Count(n) => Omitted::Count(n + extra),
        }
    }

    /// Build an Omitted value from the total length of an object and
    /// the amount of units that were read.
    #[must_use]
    pub fn build(total_len: usize, read_len: usize) -> Self {
        if total_len > read_len {
            Omitted::Count(total_len - read_len)
        } else {
            Omitted::None
        }
    }
}

/// A value we kept, plus how much we dropped getting it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Bounded<T> {
    pub value: T,
    pub omitted: Omitted,
}

impl<T> Bounded<T> {
    #[must_use]
    pub fn complete(value: T) -> Self {
        Self {
            value,
            omitted: Omitted::None,
        }
    }

    #[must_use]
    pub fn partial(value: T, omitted: Omitted) -> Self {
        Self { value, omitted }
    }
}

impl Bounded<String> {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.value
    }
}

/// A structured preview of a remote Python value: either a scalar or a
/// container of child edges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    Scalar(ScalarPreview),

    /// A container (list/tuple/dict/set) or attribute-bearing object.
    /// `type_name` is the already-resolved display name (e.g. `frozenset`, or a
    /// generic object's class name). `omitted` is *planner* omission only —
    /// children the engine chose not to read.
    Composite {
        kind: NodeKind,
        type_name: String,
        items: Vec<Edge>,
        omitted: Omitted,
    },
}

/// A scalar preview. Each variant is raw data plus (where applicable) omission
/// metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScalarPreview {
    /// A `str`.
    Str(Bounded<String>),

    /// A `bytes` value.
    Bytes(Bounded<Vec<u8>>),

    /// A value whose repr is emitted verbatim: `None`, `True`/`False`, ints,
    /// floats.
    Atom { text: String, kind: AtomKind },

    /// A repr of the form `TypeName('inner')` — e.g. pathlib paths.
    ReprCall {
        type_name: String,
        inner: Bounded<String>,
    },

    /// The fallback `<type at 0xADDR>` repr.
    Addr { type_name: String, addr: usize },

    /// A placeholder produced when a value cannot be rendered.
    Sentinel(Sentinel),
}

/// The flavor of an [`ScalarPreview::Atom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomKind {
    Constant,
    Number,
}

/// A non-value placeholder the CLI renders as `<?>` / `<recursion>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sentinel {
    /// Unrenderable: a read error, or a container past the depth limit.
    Unknown,

    /// A cycle back to an ancestor already being rendered.
    Recursion,
}

/// One child of a [`Preview::Composite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edge {
    /// A list/tuple/set element.
    Value(Preview),

    /// A dict entry.
    KeyValue { key: Preview, value: Preview },

    /// An object attribute. `label` is the raw attribute name.
    Attr {
        label: Bounded<String>,
        value: Preview,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_some_reflects_dropped_data() {
        assert!(!Omitted::None.is_some());
        assert!(Omitted::Unknown.is_some());
        assert!(Omitted::Count(3).is_some());
    }

    #[test]
    fn combine_folds_counts_and_preserves_unknown() {
        assert_eq!(Omitted::None.combine(0), Omitted::None);
        assert_eq!(Omitted::None.combine(5), Omitted::Count(5));
        assert_eq!(Omitted::Count(2).combine(3), Omitted::Count(5));
        assert_eq!(Omitted::Count(2).combine(0), Omitted::Count(2));
        // A bare `Unknown` can't gain a count no matter what's dropped on top.
        assert_eq!(Omitted::Unknown.combine(4), Omitted::Unknown);
    }

    #[test]
    fn bounded_constructors() {
        let complete = Bounded::complete("hello".to_string());
        assert_eq!(complete.as_str(), "hello");
        assert_eq!(complete.omitted, Omitted::None);

        let partial = Bounded::partial("hel".to_string(), Omitted::Count(2));
        assert_eq!(partial.as_str(), "hel");
        assert_eq!(partial.omitted, Omitted::Count(2));
    }
}
