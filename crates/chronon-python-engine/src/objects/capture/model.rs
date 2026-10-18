use crate::preview::{CapturedPart, PythonString, ValueKind};
use chronon_process::RemoteAddress;

#[derive(Debug, Clone)]
pub(in crate::objects) struct ObjectInfo {
    pub kind: ValueKind,
    pub type_name: CapturedPart<Vec<u8>>,
    pub can_have_children: bool,
}

/// Addresses used to read a child from the Python process.
/// Captured children use ValueIndex values instead.
#[derive(Debug, Clone)]
pub(in crate::objects) enum ChildAddresses {
    Value(RemoteAddress),
    KeyValue {
        key: RemoteAddress,
        value: RemoteAddress,
    },
    Attribute {
        label: CapturedPart<PythonString>,
        value: RemoteAddress,
    },
}

impl ChildAddresses {
    pub(in crate::objects) const fn single(value: RemoteAddress) -> Self {
        Self::Value(value)
    }
    pub(in crate::objects) const fn pair(key: RemoteAddress, value: RemoteAddress) -> Self {
        Self::KeyValue { key, value }
    }
    pub(in crate::objects) fn labeled(
        label: CapturedPart<PythonString>,
        value: RemoteAddress,
    ) -> Self {
        Self::Attribute { label, value }
    }
}
