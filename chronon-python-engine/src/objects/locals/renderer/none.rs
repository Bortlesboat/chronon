//! None local rendering for CPython `NoneType`.
//!
//! Memory region sketch:
//! `addr -> Py_None singleton object`
//!
//! `None` carries no value payload to decode for display; representation is the
//! singleton identity itself. Rendering therefore does not depend on object
//! fields and always emits the canonical token `None`.

pub(super) fn render_scalar() -> String {
    "None".to_string()
}
