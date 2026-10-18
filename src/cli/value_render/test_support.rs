//! Captured values shared by the value and frame format tests.
use chronon_python_engine::preview::{
    CapturedPart, CapturedValue, ChildItem, MissingData, PythonString, SimpleValue, ValueEntry,
    ValueIndex, ValueKind,
};

pub(crate) enum Child {
    Value(CapturedValue),
    KeyValue {
        key: CapturedValue,
        value: CapturedValue,
    },
    Attr {
        label: CapturedPart<PythonString>,
        value: CapturedValue,
    },
}

pub(crate) fn composite(
    kind: ValueKind,
    type_name: &str,
    items: Vec<Child>,
    omitted: MissingData,
) -> CapturedValue {
    fn append(entries: &mut Vec<ValueEntry>, value: CapturedValue) -> ValueIndex {
        let offset = entries.len();
        let shifted = |id: ValueIndex| ValueIndex::new(id.index() + offset);
        let root = shifted(value.root());
        for index in 0..value.len() {
            let mut node = value.entry(ValueIndex::new(index)).unwrap().clone();
            if let ValueEntry::Children { items, .. } = &mut node {
                for edge in items {
                    match edge {
                        ChildItem::Value(id) | ChildItem::Attr { value: id, .. } => {
                            *id = shifted(*id)
                        }
                        ChildItem::KeyValue { key, value } => {
                            *key = shifted(*key);
                            *value = shifted(*value);
                        }
                    }
                }
            }
            entries.push(node);
        }
        root
    }
    let mut entries = vec![ValueEntry::Simple(SimpleValue::None)];
    let items = items
        .into_iter()
        .map(|edge| match edge {
            Child::Value(value) => ChildItem::Value(append(&mut entries, value)),
            Child::KeyValue { key, value } => ChildItem::KeyValue {
                key: append(&mut entries, key),
                value: append(&mut entries, value),
            },
            Child::Attr { label, value } => ChildItem::Attr {
                label,
                value: append(&mut entries, value),
            },
        })
        .collect();
    entries[0] = ValueEntry::Children {
        kind,
        type_name: CapturedPart::complete(type_name.as_bytes().to_vec()),
        items,
        omitted,
    };
    CapturedValue::new(ValueIndex::new(0), entries).unwrap()
}
