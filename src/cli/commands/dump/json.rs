//! One JSON line per process. Frames and their local variables are serialized one at a time.

use std::collections::HashMap;
use std::io::{self, Write};

use chronon::{FrameRef, NativeThreadId};
use chronon_formats::opcodes;
use chronon_process::NativeOffsetOrigin;
use chronon_python_engine::objects::locals::FrameScope;
use chronon_python_engine::preview::{
    CapturedPart, CapturedValue, ChildItem, MissingData, PythonString, SimpleValue, StopReason,
    ValueEntry, ValueIndex, ValueStatus,
};
use chronon_python_engine::{ValueKind, Variable};
use chronon_unwind::{DumpInterpreterResult, DumpThreadStopIssue, FrameLocals, ThreadInfo};
use serde::{Serialize, Serializer};
use serde_json::{json, Value};

use crate::cli::formatter::DisplayFilters;
use crate::cli::PythonVersion;

use super::render::{
    display_filters, dump_thread_sort_key, primary_thread_id_for_pid, visible_frames,
};
use super::DumpOptions;

#[derive(Serialize)]
pub(super) struct DumpMeta<'a> {
    pub(super) command_line: Option<&'a str>,
    pub(super) pid: Option<i32>,
    pub(super) complete: bool,
}

#[derive(Serialize)]
struct Process<'a> {
    version: u32,
    #[serde(flatten)]
    meta: DumpMeta<'a>,
    python_version: Option<String>,
    interpreters: Vec<Interpreter<'a>>,
}

#[derive(Serialize)]
struct Interpreter<'a> {
    interpreter_id: Option<i64>,
    threads: Vec<Thread<'a>>,
}

#[derive(Serialize)]
struct Thread<'a> {
    thread_id: u64,
    status: Vec<String>,
    syscall: Option<&'a str>,
    incomplete_reason: Option<String>,
    native_frames_unavailable: Option<&'static str>,
    frames: Frames<'a>,
}

struct Frames<'a> {
    info: &'a ThreadInfo,
    filters: DisplayFilters,
    version: Option<PythonVersion>,
    opcodes: bool,
}

impl Serialize for Frames<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let frames = visible_frames(
            &self.info.stack,
            self.info.python_frame_locals.as_deref(),
            self.filters,
        );
        serializer.collect_seq(
            frames.map(|(frame, locals)| frame_json(frame, locals, self.version, self.opcodes)),
        )
    }
}

/// Sort threads for display and write one JSON line. A write error can leave a partial line.
pub(super) fn write_dump(
    out: &mut impl Write,
    results: &mut [DumpInterpreterResult],
    meta: DumpMeta<'_>,
    opts: &DumpOptions,
    version: Option<PythonVersion>,
    syscalls: Option<&HashMap<NativeThreadId, String>>,
) -> io::Result<()> {
    let filters = display_filters(opts);
    let primary = meta.pid.and_then(primary_thread_id_for_pid);
    let mut interpreters = Vec::with_capacity(results.len());
    for interpreter in results {
        interpreter.threads.sort_by_key(|t| {
            dump_thread_sort_key(t.thread_info.status, t.thread_info.thread_id, primary)
        });
        let threads = interpreter
            .threads
            .iter()
            .map(|t| {
                let info = &t.thread_info;
                Thread {
                    thread_id: info.thread_id.as_u64(),
                    status: info
                        .status
                        .iter_names()
                        .map(|(name, _)| name.to_ascii_lowercase())
                        .collect(),
                    syscall: syscalls
                        .and_then(|s| s.get(&info.thread_id))
                        .map(String::as_str),
                    incomplete_reason: info.incomplete_reason.map(|reason| reason.to_string()),
                    native_frames_unavailable: t.stop_issue.filter(|_| opts.capture.native()).map(
                        |issue| match issue {
                            DumpThreadStopIssue::Pending => "not_stopped",
                            DumpThreadStopIssue::UninterruptibleSleep => "uninterruptible_sleep",
                        },
                    ),
                    frames: Frames {
                        info,
                        filters,
                        version,
                        opcodes: opts.capture.opcodes(),
                    },
                }
            })
            .collect();
        // The engine groups threads without a known interpreter under -1.
        interpreters.push(Interpreter {
            interpreter_id: (interpreter.interpreter_id >= 0).then_some(interpreter.interpreter_id),
            threads,
        });
    }
    let process = Process {
        version: 1,
        meta,
        python_version: version.map(|v| v.to_string()),
        interpreters,
    };
    serde_json::to_writer(&mut *out, &process)?;
    writeln!(out)
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Frame<'a> {
    Python {
        function: &'a str,
        file: Option<&'a str>,
        line: Option<i32>,
        end_line: Option<i32>,
        column: Option<i32>,
        end_column: Option<i32>,
        #[serde(flatten)]
        opcodes: Option<Opcode>,
        #[serde(skip_serializing_if = "Option::is_none")]
        locals: Option<Locals<'a>>,
    },
    Native {
        function: Option<&'a str>,
        module: Option<&'a str>,
        offset: Option<u64>,
        offset_origin: Option<&'static str>,
        pc: String,
        file: Option<&'a str>,
        line: Option<u32>,
        column: Option<u32>,
    },
}

#[derive(Serialize)]
struct Opcode {
    opcode: Option<u8>,
    opcode_name: Option<&'static str>,
}

#[derive(Serialize)]
struct Locals<'a> {
    #[serde(flatten)]
    fields: Value,
    #[serde(serialize_with = "serialize_variables")]
    variables: &'a [Variable],
}

fn locals_json(locals: &FrameLocals) -> Locals<'_> {
    let scope = match locals.scope() {
        FrameScope::Locals => Some("locals"),
        FrameScope::Globals => Some("globals"),
        FrameScope::Unknown => None,
    };
    let mut fields = json!({"scope": scope});
    coverage(&mut fields, "", locals.coverage());
    Locals {
        fields,
        variables: locals.variables(),
    }
}

fn serialize_variables<S: Serializer>(
    variables: &[Variable],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(variables.iter().map(variable_json))
}

/// Use the locals paired with this frame by `visible_frames`.
fn frame_json<'a>(
    frame: FrameRef<'a>,
    locals: Option<&'a FrameLocals>,
    version: Option<PythonVersion>,
    opcodes: bool,
) -> Frame<'a> {
    match frame {
        FrameRef::Python(p) => {
            let loc = &p.location;
            let file = (!p.is_synthetic()).then_some(p.file_name.as_ref());
            Frame::Python {
                function: &p.func_name,
                file,
                line: loc.line(),
                end_line: loc.end_line(),
                column: loc.column(),
                end_column: loc.end_column(),
                opcodes: (opcodes && file.is_some()).then(|| Opcode {
                    opcode: p.opcode,
                    opcode_name: version
                        .zip(p.opcode)
                        .and_then(|(v, op)| opcodes::opcode_name(v.major, v.minor, op)),
                }),
                locals: locals.map(locals_json),
            }
        }
        FrameRef::Native(n) => {
            let symbol = n.symbol();
            let (offset, origin) = n.offset_with_origin().unzip();
            Frame::Native {
                function: symbol.map(|s| s.name.as_ref()),
                module: n.module_name(),
                offset,
                offset_origin: origin.map(|origin| match origin {
                    NativeOffsetOrigin::Module => "module",
                    NativeOffsetOrigin::Function => "function",
                }),
                pc: format!("0x{:x}", n.pc),
                file: symbol.and_then(|s| s.file()),
                line: symbol.and_then(|s| s.line()),
                column: symbol.and_then(|s| s.column()),
            }
        }
    }
}

#[derive(Serialize)]
struct NamedValue<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    argument: Option<bool>,
    name: String,
    #[serde(flatten)]
    name_coverage: Value,
    value: ValueRef<'a>,
}

fn named_value<'a>(
    name: &CapturedPart<PythonString>,
    argument: Option<bool>,
    value: ValueRef<'a>,
) -> NamedValue<'a> {
    let mut name_coverage = json!({});
    coverage(&mut name_coverage, "name_", name.omitted);
    NamedValue {
        argument,
        name: python_text(&name.value),
        name_coverage,
        value,
    }
}

fn variable_json(var: &Variable) -> NamedValue<'_> {
    named_value(
        var.name(),
        Some(var.is_argument()),
        ValueRef(var.value(), var.value().root()),
    )
}

fn reason_name(reason: StopReason) -> &'static str {
    match reason {
        StopReason::ReadError => "read_error",
        StopReason::WorkLimit => "work_limit",
        StopReason::StorageLimit => "storage_limit",
        StopReason::OccurrenceLimit => "occurrence_limit",
        StopReason::ScanLimit => "scan_limit",
        StopReason::DepthLimit => "depth_limit",
        StopReason::InvalidData => "invalid_data",
    }
}

fn coverage(obj: &mut Value, prefix: &str, missing: MissingData) {
    let (key, value) = match missing {
        MissingData::None | MissingData::Count(0) => return,
        MissingData::Count(n) => ("omitted", n.into()),
        MissingData::Unknown => ("omitted", true.into()),
        MissingData::Unverified(reason) => ("unverified", reason_name(reason).into()),
    };
    obj[format!("{prefix}{key}")] = value;
}

fn python_text(text: &PythonString) -> String {
    text.codepoints()
        .iter()
        .map(|&p| char::from_u32(p).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn type_field(obj: &mut Value, name: &CapturedPart<Vec<u8>>) {
    obj["type"] = String::from_utf8_lossy(&name.value).into_owned().into();
    coverage(obj, "type_", name.omitted);
}

#[derive(Serialize)]
struct TextValue {
    value: String,
    #[serde(flatten)]
    coverage: Value,
}

fn text_value(value: String, omitted: MissingData) -> TextValue {
    let mut fields = json!({});
    coverage(&mut fields, "", omitted);
    TextValue {
        value,
        coverage: fields,
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Scalar {
    None,
    Bool { value: bool },
    Int { value: i64 },
    Float { value: Value },
    Str(TextValue),
    Bytes(TextValue),
    Path(Value),
    Object(Value),
    Unknown,
    Recursion,
    Unavailable { reason: &'static str },
}

fn simple_json(value: &SimpleValue) -> Scalar {
    match value {
        SimpleValue::None => Scalar::None,
        SimpleValue::Bool(v) => Scalar::Bool { value: *v },
        SimpleValue::Int(v) => Scalar::Int { value: *v },
        SimpleValue::Float(bits) => {
            let f = f64::from_bits(*bits);
            let value = match f {
                f64::INFINITY => "inf".into(),
                f64::NEG_INFINITY => "-inf".into(),
                f if f.is_nan() => "nan".into(),
                f => f.into(),
            };
            Scalar::Float { value }
        }
        SimpleValue::Str(text) => Scalar::Str(text_value(python_text(&text.value), text.omitted)),
        SimpleValue::Bytes(bytes) => {
            // Latin-1 gives each byte a distinct JSON character.
            let text = bytes.value.iter().copied().map(char::from).collect();
            Scalar::Bytes(text_value(text, bytes.omitted))
        }
        SimpleValue::Path {
            type_name, path, ..
        } => {
            let mut obj = json!({});
            type_field(&mut obj, type_name);
            obj["value"] = python_text(&path.value).into();
            coverage(&mut obj, "", path.omitted);
            Scalar::Path(obj)
        }
        SimpleValue::Addr { type_name, addr } => {
            let mut obj = json!({"address": format!("0x{addr:x}")});
            type_field(&mut obj, type_name);
            Scalar::Object(obj)
        }
        SimpleValue::Status(ValueStatus::Unknown) => Scalar::Unknown,
        SimpleValue::Status(ValueStatus::Recursion) => Scalar::Recursion,
        SimpleValue::Status(ValueStatus::Unavailable(r)) => Scalar::Unavailable {
            reason: reason_name(*r),
        },
    }
}

struct Items<'a> {
    table: &'a CapturedValue,
    items: &'a [ChildItem],
}

impl Serialize for Items<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Item<'a> {
            Value(ValueRef<'a>),
            Pair {
                key: ValueRef<'a>,
                value: ValueRef<'a>,
            },
            Attribute(NamedValue<'a>),
        }

        serializer.collect_seq(self.items.iter().map(|item| match item {
            ChildItem::Value(id) => Item::Value(ValueRef(self.table, *id)),
            ChildItem::KeyValue { key, value } => Item::Pair {
                key: ValueRef(self.table, *key),
                value: ValueRef(self.table, *value),
            },
            ChildItem::Attr { label, value } => {
                Item::Attribute(named_value(label, None, ValueRef(self.table, *value)))
            }
        }))
    }
}

#[derive(Serialize)]
struct Container<'a> {
    kind: &'static str,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    type_name: Option<std::borrow::Cow<'a, str>>,
    #[serde(flatten)]
    fields: Value,
    items: Items<'a>,
}

/// A child index belongs to the table that contains it.
struct ValueRef<'a>(&'a CapturedValue, ValueIndex);

impl Serialize for ValueRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self(table, index) = *self;
        match table.entry(index) {
            None => Scalar::Unknown.serialize(serializer),
            Some(ValueEntry::Simple(value)) => simple_json(value).serialize(serializer),
            Some(ValueEntry::Children {
                kind,
                type_name,
                items,
                omitted,
            }) => {
                let (kind, name) = match kind {
                    ValueKind::List => ("list", None),
                    ValueKind::Dict => ("dict", None),
                    ValueKind::Tuple => ("tuple", None),
                    ValueKind::Set => ("set", Some(type_name)),
                    ValueKind::None
                    | ValueKind::Bool
                    | ValueKind::Int
                    | ValueKind::Float
                    | ValueKind::String
                    | ValueKind::Bytes
                    | ValueKind::Generic => ("object", Some(type_name)),
                };
                let mut fields = json!({});
                let type_name = name.map(|name| {
                    coverage(&mut fields, "type_", name.omitted);
                    String::from_utf8_lossy(&name.value)
                });
                coverage(&mut fields, "", *omitted);
                Container {
                    kind,
                    type_name,
                    fields,
                    items: Items { table, items },
                }
                .serialize(serializer)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_names_keep_the_stop_reason() {
        let var = Variable::new(
            CapturedPart::partial("na".into(), MissingData::Unverified(StopReason::ScanLimit)),
            CapturedValue::simple(SimpleValue::Addr {
                type_name: CapturedPart::partial(
                    vec![],
                    MissingData::Unverified(StopReason::ReadError),
                ),
                addr: 1,
            }),
            false,
        );
        assert_eq!(
            serde_json::to_value(variable_json(&var)).unwrap(),
            json!({
                "name": "na", "name_unverified": "scan_limit", "argument": false,
                "value": {"kind": "object", "type": "", "type_unverified": "read_error", "address": "0x1"},
            })
        );
    }

    #[test]
    fn unreadable_requested_opcode_and_locals_keep_their_fields() {
        let p = chronon::FrameInfo {
            file_name: "app.py".into(),
            ..chronon::FrameInfo::synthetic("work")
        };
        let locals = FrameLocals::unavailable(StopReason::StorageLimit);
        let frame =
            serde_json::to_value(frame_json(FrameRef::Python(&p), Some(&locals), None, true))
                .unwrap();
        assert_eq!(frame.get("opcode"), Some(&Value::Null));
        assert_eq!(frame.get("opcode_name"), Some(&Value::Null));
        assert_eq!(
            frame["locals"],
            json!({"scope": null, "variables": [], "unverified": "storage_limit"})
        );
    }
}
