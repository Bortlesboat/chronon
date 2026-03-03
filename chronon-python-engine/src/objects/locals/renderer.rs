use crate::buffer::{get_member_i8, get_member_isize, get_member_u64, get_member_usize};
use crate::objects::graph::{
    ChildCursor, CursorItem, GraphAdapter, GraphFormatter, GraphPlanner, NodeId, NodeKind,
    NodeSummary, TraversalQuota, TraversalQuotaState,
};
use crate::objects::locals::layout::{
    dict_entry_layout, dict_keys_layout, dict_values_values_offset, set_entry_layout,
    set_object_layout,
};
use crate::objects::locals::utils::{escape_and_quote_string, format_bytes};
use crate::objects::reading::{read_py_bytes, read_py_long, read_py_str};
use crate::offsets::PyDebugOffsets;
use chronon_process::{ProcessMemory, RemoteAddress};

const PY_TPFLAGS_LONG_SUBCLASS: u64 = 1 << 24;
const PY_TPFLAGS_LIST_SUBCLASS: u64 = 1 << 25;
const PY_TPFLAGS_TUPLE_SUBCLASS: u64 = 1 << 26;
const PY_TPFLAGS_BYTES_SUBCLASS: u64 = 1 << 27;
const PY_TPFLAGS_UNICODE_SUBCLASS: u64 = 1 << 28;
const PY_TPFLAGS_DICT_SUBCLASS: u64 = 1 << 29;

fn read_py_float<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<f64> {
    // CPython float memory shape:
    // [PyObject_HEAD | ob_fval: f64]
    // We read the exact ob_fval field through debug offsets rather than
    // assuming a fixed struct layout across builds.
    let size = offsets.float_object.size as usize;
    let off = offsets.float_object.ob_fval as usize;
    let read_len = size.max(off + std::mem::size_of::<f64>());
    let buf = handle.read_memory(addr, read_len)?;
    let bits = get_member_u64(&buf, off);
    Ok(f64::from_ne_bytes(bits.to_ne_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBinding {
    pub name: String,
    pub value: String,
    pub is_argument: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct RenderLimits {
    pub max_value_chars: usize,
    pub max_container_items: usize,
    pub max_render_depth: usize,
    pub max_type_name: usize,
}

impl Default for RenderLimits {
    fn default() -> Self {
        Self {
            max_value_chars: 256,
            max_container_items: 16,
            max_render_depth: 3,
            max_type_name: 96,
        }
    }
}

#[derive(Debug, Clone)]
struct TypeInfo {
    name: String,
    flags: u64,
}

pub struct Renderer<'a, P: ProcessMemory> {
    pub handle: &'a P,
    pub offsets: &'a PyDebugOffsets,
    pub limits: RenderLimits,
    quota: TraversalQuota,
    quota_state: TraversalQuotaState,
}

impl<'a, P: ProcessMemory> Renderer<'a, P> {
    pub fn new(handle: &'a P, offsets: &'a PyDebugOffsets, limits: RenderLimits) -> Self {
        let quota = TraversalQuota::from_render_limits(
            limits.max_container_items,
            limits.max_render_depth,
            limits.max_value_chars,
        );
        Self {
            handle,
            offsets,
            limits,
            quota,
            quota_state: TraversalQuotaState::new(),
        }
    }

    pub fn render(&mut self, addr: RemoteAddress) -> String {
        if addr.is_null() {
            return "None".to_string();
        }

        let adapter = PythonGraphAdapter {
            offsets: self.offsets,
            limits: self.limits,
        };
        let mut planner = GraphPlanner::with_state(self.quota, self.quota_state);
        let graph = match planner.plan(self.handle, &adapter, addr) {
            Ok(g) => g,
            Err(_) => {
                self.quota_state = planner.state();
                return "<?>".to_string();
            }
        };
        self.quota_state = planner.state();
        let root = graph
            .roots
            .first()
            .copied()
            .unwrap_or_else(|| NodeId::from(addr));

        let mut formatter = GraphFormatter::new(self.quota.max_depth, self.quota.max_chars);
        formatter.render(self.handle, &adapter, &graph, root)
    }
}

struct PythonGraphAdapter<'a> {
    offsets: &'a PyDebugOffsets,
    limits: RenderLimits,
}

impl<'a, P: ProcessMemory> GraphAdapter<P> for PythonGraphAdapter<'a> {
    fn summarize(&self, handle: &P, addr: RemoteAddress) -> chronon_process::Result<NodeSummary> {
        if addr.is_null() {
            return Ok(NodeSummary {
                kind: NodeKind::None,
                type_name: "NoneType".to_string(),
                child_count_hint: Some(0),
            });
        }

        let info = read_type_info(handle, self.offsets, self.limits.max_type_name, addr)?;
        let kind = classify_type(&info);
        let child_count_hint = match kind {
            NodeKind::List => read_list_len(handle, self.offsets, addr).ok(),
            NodeKind::Tuple => read_tuple_len(handle, self.offsets, addr).ok(),
            NodeKind::Dict => read_dict_nentries_hint(handle, self.offsets, addr).ok(),
            NodeKind::Set => read_set_used_hint(handle, self.offsets, addr).ok(),
            _ => None,
        };

        Ok(NodeSummary {
            kind,
            type_name: info.name,
            child_count_hint,
        })
    }

    fn open_children(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
    ) -> chronon_process::Result<Option<Box<dyn ChildCursor<P>>>> {
        let cursor: Option<Box<dyn ChildCursor<P>>> = match summary.kind {
            NodeKind::List => Some(Box::new(ListCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Tuple => Some(Box::new(TupleCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Dict => Some(Box::new(DictCursor::new(handle, self.offsets, addr)?)),
            NodeKind::Set => Some(Box::new(SetCursor::new(handle, self.offsets, addr)?)),
            _ => None,
        };
        Ok(cursor)
    }

    fn render_scalar(
        &self,
        handle: &P,
        addr: RemoteAddress,
        summary: &NodeSummary,
        max_chars: usize,
    ) -> chronon_process::Result<String> {
        match summary.kind {
            // CPython None is a singleton object (`Py_None`) with no payload
            // fields relevant for value rendering. Display is identity-based.
            NodeKind::None => Ok("None".to_string()),
            // CPython bool is an int subtype and follows PyLong storage.
            // lv_tag carries sign/size metadata and ob_digit holds base-2^30
            // limbs; bool values resolve to zero or one at the payload level.
            NodeKind::Bool => read_py_long(handle, self.offsets, addr)
                .map(|v| if v != 0 { "True" } else { "False" }.to_string()),
            // CPython int (PyLongObject) representation:
            // [PyObject_HEAD | lv_tag | ob_digit[0..n)].
            // Digits are little-endian limbs in base 2^30.
            NodeKind::Int => read_py_long(handle, self.offsets, addr).map(|v| v.to_string()),
            // CPython float uses binary64 payload in ob_fval.
            NodeKind::Float => read_py_float(handle, self.offsets, addr).map(|v| v.to_string()),
            // CPython unicode objects can be compact ASCII, compact non-ASCII,
            // or non-compact (out-of-line data). `read_py_str` resolves those
            // layout variants via debug offsets and unicode state bits.
            NodeKind::String => read_py_str(handle, self.offsets, addr, max_chars as isize)
                .map(|s| escape_and_quote_string(&s)),
            // CPython bytes payload is raw `ob_sval` data sized by `ob_size`.
            // Display uses escaping because payload may contain arbitrary bytes.
            NodeKind::Bytes => {
                read_py_bytes(handle, self.offsets, addr, max_chars as isize).map(format_bytes)
            }
            NodeKind::Generic
            | NodeKind::List
            | NodeKind::Tuple
            | NodeKind::Dict
            | NodeKind::Set => {
                let name = if summary.type_name.is_empty() {
                    "object"
                } else {
                    summary.type_name.as_str()
                };
                Ok(format!("<{name} at 0x{:x}>", addr.as_usize()))
            }
        }
    }
}

fn read_type_info<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    max_type_name: usize,
    obj_addr: RemoteAddress,
) -> chronon_process::Result<TypeInfo> {
    let pyobject_size = offsets.pyobject.size as usize;
    let obj = handle.read_memory(obj_addr, pyobject_size)?;
    let type_ptr = RemoteAddress::new(get_member_usize(&obj, offsets.pyobject.ob_type as usize));

    if type_ptr.is_null() {
        return Ok(TypeInfo {
            name: String::new(),
            flags: 0,
        });
    }

    let type_size = offsets.type_object.size as usize;
    let typ = handle.read_memory(type_ptr, type_size)?;
    let name_ptr = RemoteAddress::new(get_member_usize(&typ, offsets.type_object.tp_name as usize));
    let name = read_c_string(handle, name_ptr, max_type_name)?;
    let flags = if offsets.type_object.tp_flags != 0 {
        get_member_u64(&typ, offsets.type_object.tp_flags as usize)
    } else {
        0
    };

    Ok(TypeInfo { name, flags })
}

fn classify_type(info: &TypeInfo) -> NodeKind {
    let type_name = info.name.as_str();

    match type_name {
        "NoneType" => return NodeKind::None,
        "bool" => return NodeKind::Bool,
        "float" => return NodeKind::Float,
        "set" | "frozenset" => return NodeKind::Set,
        _ => {}
    }

    let flags = info.flags;
    if flags & PY_TPFLAGS_LONG_SUBCLASS != 0 {
        return NodeKind::Int;
    }
    if flags & PY_TPFLAGS_LIST_SUBCLASS != 0 {
        return NodeKind::List;
    }
    if flags & PY_TPFLAGS_TUPLE_SUBCLASS != 0 {
        return NodeKind::Tuple;
    }
    if flags & PY_TPFLAGS_BYTES_SUBCLASS != 0 {
        return NodeKind::Bytes;
    }
    if flags & PY_TPFLAGS_UNICODE_SUBCLASS != 0 {
        return NodeKind::String;
    }
    if flags & PY_TPFLAGS_DICT_SUBCLASS != 0 {
        return NodeKind::Dict;
    }

    match type_name {
        "int" => NodeKind::Int,
        "list" => NodeKind::List,
        "tuple" => NodeKind::Tuple,
        "dict" => NodeKind::Dict,
        "bytes" => NodeKind::Bytes,
        "str" => NodeKind::String,
        _ => NodeKind::Generic,
    }
}

fn read_c_string<P: ProcessMemory>(
    handle: &P,
    addr: RemoteAddress,
    max_len: usize,
) -> chronon_process::Result<String> {
    if addr.is_null() {
        return Ok(String::new());
    }
    let buf = handle.read_memory(addr, max_len)?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..end]).to_string())
}

fn read_list_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    // CPython list header fields used here:
    // [PyObject_HEAD | ob_size | ob_item]
    // `ob_size` is logical element count; `ob_item` points to PyObject* array.
    let size_off = offsets.list_object.ob_size as usize;
    let obj_size = offsets.list_object.size as usize;
    let buf = handle.read_memory(addr, obj_size)?;
    Ok(get_member_usize(&buf, size_off))
}

struct ListCursor {
    // Base pointer to CPython's out-of-line PyObject* element array.
    items_ptr: RemoteAddress,
    len: usize,
    idx: usize,
    ptr_size: usize,
}

impl ListCursor {
    fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let obj_size = offsets.list_object.size as usize;
        let buf = handle.read_memory(addr, obj_size)?;
        let len = get_member_usize(&buf, offsets.list_object.ob_size as usize);
        let items_ptr =
            RemoteAddress::new(get_member_usize(&buf, offsets.list_object.ob_item as usize));
        Ok(Self {
            items_ptr,
            len,
            idx: 0,
            ptr_size: std::mem::size_of::<usize>(),
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for ListCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.items_ptr.is_null() || self.idx >= self.len {
            return Ok(None);
        }
        let addr = handle.read_ptr(self.items_ptr + self.idx * self.ptr_size)?;
        self.idx += 1;
        Ok(Some(CursorItem::Item(addr)))
    }
}

fn read_tuple_len<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    // CPython tuple header:
    // [PyObject_HEAD | ob_size | ob_item[0]]
    // Tuple slots are inline in object memory starting at ob_item.
    let obj_size = offsets.tuple_object.size as usize;
    let buf = handle.read_memory(addr, obj_size)?;
    Ok(get_member_usize(
        &buf,
        offsets.tuple_object.ob_size as usize,
    ))
}

struct TupleCursor {
    // Base address of inline tuple slot array (`ob_item[0]`).
    items_base: RemoteAddress,
    len: usize,
    idx: usize,
    ptr_size: usize,
}

impl TupleCursor {
    fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let obj_size = offsets.tuple_object.size as usize;
        let buf = handle.read_memory(addr, obj_size)?;
        let len = get_member_usize(&buf, offsets.tuple_object.ob_size as usize);
        Ok(Self {
            items_base: addr + offsets.tuple_object.ob_item as usize,
            len,
            idx: 0,
            ptr_size: std::mem::size_of::<usize>(),
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for TupleCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.idx >= self.len {
            return Ok(None);
        }
        let addr = handle.read_ptr(self.items_base + self.idx * self.ptr_size)?;
        self.idx += 1;
        Ok(Some(CursorItem::Item(addr)))
    }
}

fn read_set_used_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    // CPython set header fields:
    // [PyObject_HEAD | fill | used | mask | table]
    // `used` counts live entries, `mask + 1` is table capacity.
    let layout = set_object_layout(offsets);
    let min_size = layout.table + std::mem::size_of::<usize>();
    let read_size = (offsets.set_object.size as usize).max(min_size).max(64);
    let buf = handle.read_memory(addr, read_size)?;
    Ok(get_member_isize(&buf, layout.used).max(0) as usize)
}

struct SetCursor {
    // Pointer to open-addressed SetEntry table.
    table: RemoteAddress,
    slots: usize,
    idx: usize,
    entry_size: usize,
    key_off: usize,
    hash_off: usize,
}

impl SetCursor {
    fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let layout = set_object_layout(offsets);
        let min_size = layout.table + std::mem::size_of::<usize>();
        let read_size = (offsets.set_object.size as usize).max(min_size).max(64);
        let buf = handle.read_memory(addr, read_size)?;

        let mask = get_member_isize(&buf, layout.mask);
        let table = RemoteAddress::new(get_member_usize(&buf, layout.table));
        // CPython set capacity is power-of-two and represented as mask+1.
        let slots = if mask < 0 {
            0
        } else {
            (mask as usize).saturating_add(1)
        };
        let entry = set_entry_layout();
        Ok(Self {
            table,
            slots,
            idx: 0,
            entry_size: entry.size,
            key_off: entry.key,
            hash_off: entry.hash,
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for SetCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.table.is_null() {
            return Ok(None);
        }

        while self.idx < self.slots {
            let i = self.idx;
            self.idx += 1;
            let entry_addr = self.table + i * self.entry_size;
            let entry_buf = match handle.read_memory(entry_addr, self.entry_size) {
                Ok(buf) => buf,
                Err(_) => return Ok(None),
            };
            let key_addr = RemoteAddress::new(get_member_usize(&entry_buf, self.key_off));
            let hash = get_member_isize(&entry_buf, self.hash_off);
            // Tombstones use hash == -1; null keys are empty slots.
            if key_addr.is_null() || hash == -1 {
                continue;
            }
            return Ok(Some(CursorItem::Item(key_addr)));
        }
        Ok(None)
    }
}

#[repr(C)]
struct DictObjectFallback {
    ob_refcnt: usize,
    ob_type: usize,
    ma_used: isize,
    ma_version_tag: u64,
    ma_keys: usize,
    ma_values: usize,
}

// CPython dict layout context:
// - `ma_keys` points to `PyDictKeysObject`, which contains `dk_indices` and
//   entry metadata (`dk_kind`, `dk_nentries`, index-width encoding).
// - `ma_values == NULL` means combined table: entries carry both key and value.
// - `ma_values != NULL` means split table: entries carry keys, values live in
//   a parallel values array.
// - `dk_kind` selects concrete entry field layout.
fn dict_keys_and_values_addrs<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<(RemoteAddress, RemoteAddress)> {
    let ptr_size = std::mem::size_of::<usize>();
    let ma_keys_off = if offsets.dict_object.ma_keys != 0 {
        offsets.dict_object.ma_keys as usize
    } else {
        std::mem::offset_of!(DictObjectFallback, ma_keys)
    };
    let ma_values_off = if offsets.dict_object.ma_values != 0 {
        offsets.dict_object.ma_values as usize
    } else {
        std::mem::offset_of!(DictObjectFallback, ma_values)
    };
    let min_size = ma_values_off + ptr_size;
    let dict_size = (offsets.dict_object.size as usize).max(min_size);
    let dict_buf = handle.read_memory(addr, dict_size)?;
    let keys_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_keys_off));
    let values_addr = RemoteAddress::new(get_member_usize(&dict_buf, ma_values_off));
    Ok((keys_addr, values_addr))
}

fn read_dict_nentries_hint<P: ProcessMemory>(
    handle: &P,
    offsets: &PyDebugOffsets,
    addr: RemoteAddress,
) -> chronon_process::Result<usize> {
    let (keys_addr, _) = dict_keys_and_values_addrs(handle, offsets, addr)?;
    if keys_addr.is_null() {
        return Ok(0);
    }
    let keys_layout = dict_keys_layout(offsets);
    let keys_buf = handle.read_memory(keys_addr, (keys_layout.dk_nentries + 8).max(32))?;
    Ok(get_member_isize(&keys_buf, keys_layout.dk_nentries).max(0) as usize)
}

struct DictCursor {
    keys_addr: RemoteAddress,
    values_addr: RemoteAddress,
    entries_base: RemoteAddress,
    values_offset: usize,
    entry_size: usize,
    entry_key_off: usize,
    entry_value_off: usize,
    nentries: usize,
    idx: usize,
    ptr_size: usize,
}

impl DictCursor {
    fn new<P: ProcessMemory>(
        handle: &P,
        offsets: &PyDebugOffsets,
        addr: RemoteAddress,
    ) -> chronon_process::Result<Self> {
        let (keys_addr, values_addr) = dict_keys_and_values_addrs(handle, offsets, addr)?;
        let keys_layout = dict_keys_layout(offsets);
        let header_len = keys_layout.dk_indices + 1;
        let keys_buf = handle.read_memory(keys_addr, header_len.max(32))?;

        let log2_index_bytes = get_member_i8(&keys_buf, keys_layout.dk_log2_index_bytes) as u8;
        let dk_kind = get_member_i8(&keys_buf, keys_layout.dk_kind) as u8;
        let nentries = get_member_isize(&keys_buf, keys_layout.dk_nentries).max(0) as usize;
        // `dk_indices` byte length is encoded as log2(bytes).
        let indices_bytes = if log2_index_bytes >= usize::BITS as u8 {
            0usize
        } else {
            1usize << log2_index_bytes
        };
        let entries_base = keys_addr + keys_layout.dk_indices + indices_bytes;
        let entry_layout = dict_entry_layout(dk_kind);
        let values_offset = dict_values_values_offset(offsets);

        Ok(Self {
            keys_addr,
            values_addr,
            entries_base,
            values_offset,
            entry_size: entry_layout.size,
            entry_key_off: entry_layout.key,
            entry_value_off: entry_layout.value,
            nentries,
            idx: 0,
            ptr_size: std::mem::size_of::<usize>(),
        })
    }
}

impl<P: ProcessMemory> ChildCursor<P> for DictCursor {
    fn next(&mut self, handle: &P) -> chronon_process::Result<Option<CursorItem>> {
        if self.keys_addr.is_null() {
            return Ok(None);
        }

        while self.idx < self.nentries {
            let i = self.idx;
            self.idx += 1;
            let entry_addr = self.entries_base + i * self.entry_size;
            let entry_buf = match handle.read_memory(entry_addr, self.entry_size) {
                Ok(buf) => buf,
                Err(_) => return Ok(None),
            };

            let key_addr = RemoteAddress::new(get_member_usize(&entry_buf, self.entry_key_off));
            if key_addr.is_null() {
                continue;
            }

            let value_addr = if !self.values_addr.is_null() {
                // Split-table mode: values are stored out-of-line in ma_values.
                let slot = self.values_addr + self.values_offset + i * self.ptr_size;
                let value_addr = handle.read_ptr(slot)?;
                // Split dicts store values out-of-line; null value means a deleted entry.
                if value_addr.is_null() {
                    continue;
                }
                value_addr
            } else {
                // Combined-table mode: values are in entry payload.
                // Combined dicts (general keys) may keep a non-null dummy key with null value
                // for deleted entries. Skip those tombstones.
                let value_addr =
                    RemoteAddress::new(get_member_usize(&entry_buf, self.entry_value_off));
                if value_addr.is_null() {
                    continue;
                }
                value_addr
            };

            return Ok(Some(CursorItem::DictPair {
                key: key_addr,
                value: value_addr,
            }));
        }
        Ok(None)
    }
}
