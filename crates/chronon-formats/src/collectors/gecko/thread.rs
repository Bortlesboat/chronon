//! Per-thread data structures for Gecko format.

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{Category, FrameIdx, FuncIdx, ResourceIdx, StackIdx, StringIdx, RESOURCE_TYPE_LIBRARY};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct GeckoFrame {
    pub(super) name_idx: StringIdx,
    pub(super) file_idx: StringIdx,
    pub(super) resource_name_idx: StringIdx,
    pub(super) line: Option<i32>,
    pub(super) column: Option<i32>,
    pub(super) func_line: Option<i32>,
    pub(super) func_column: Option<i32>,
    pub(super) address: Option<u64>,
    pub(super) category: Category,
}

pub(super) struct MarkerData {
    pub(super) marker_type: &'static str,
    pub(super) duration: f64,
    /// Raw thread ID (not the composite key) for JSON output.
    pub(super) tid: u64,
}

macro_rules! soa_table {
    (
        $visibility:vis struct $table:ident {
            row: $row:ident,
            capacity: $capacity:expr,
            push($index:ident) -> $return_type:ty = $return_value:expr;
            $first_column:ident => $first_field:ident: $first_type:ty
            $(, $column:ident => $field:ident: $type:ty)* $(,)?
        }
    ) => {
        /// A Gecko structure-of-arrays table whose columns always have equal lengths.
        $visibility struct $table {
            $first_column: Vec<$first_type>,
            $($column: Vec<$type>,)*
        }

        struct $row {
            $first_field: $first_type,
            $($field: $type,)*
        }

        impl $table {
            fn new() -> Self {
                Self {
                    $first_column: Vec::with_capacity($capacity),
                    $($column: Vec::with_capacity($capacity),)*
                }
            }

            fn push(&mut self, row: $row) -> std::io::Result<$return_type> {
                let $index = self.len();
                let $row {
                    $first_field,
                    $($field,)*
                } = row;
                self.$first_column.push($first_field);
                $(self.$column.push($field);)*

                $(debug_assert_eq!(self.$first_column.len(), self.$column.len());)*
                $return_value
            }

            pub(super) fn len(&self) -> usize {
                self.$first_column.len()
            }

            pub(super) fn $first_column(&self) -> &[$first_type] {
                &self.$first_column
            }

            $(
                pub(super) fn $column(&self) -> &[$type] {
                    &self.$column
                }
            )*
        }
    };
}

soa_table! {
    pub(super) struct StackTable {
        row: StackRow,
        capacity: 256,
        push(index) -> StackIdx = StackIdx::from_len(index);
        frames => frame: FrameIdx,
        prefixes => prefix: Option<StackIdx>,
        categories => category: Category,
    }
}

soa_table! {
    pub(super) struct FrameTable {
        row: FrameRow,
        capacity: 128,
        push(index) -> FrameIdx = FrameIdx::from_len(index);
        funcs => func: FuncIdx,
        addresses => address: Option<u64>,
        lines => line: Option<i32>,
        columns => column: Option<i32>,
        categories => category: Category,
    }
}

soa_table! {
    pub(super) struct FuncTable {
        row: FuncRow,
        capacity: 64,
        push(index) -> FuncIdx = FuncIdx::from_len(index);
        names => name: StringIdx,
        is_js => is_js: bool,
        resources => resource: Option<ResourceIdx>,
        filenames => filename: Option<StringIdx>,
        line_numbers => line_number: Option<i32>,
        column_numbers => column_number: Option<i32>,
    }
}

soa_table! {
    pub(super) struct ResourceTable {
        row: ResourceRow,
        capacity: 32,
        push(index) -> ResourceIdx = ResourceIdx::from_len(index);
        names => name: StringIdx,
        types => resource_type: u32,
    }
}

soa_table! {
    pub(super) struct MarkerTable {
        row: MarkerRow,
        capacity: 64,
        push(_index) -> () = Ok(());
        names => name: StringIdx,
        start_times => start_time: f64,
        end_times => end_time: f64,
        phases => phase: u32,
        categories => category: Category,
        data => data: MarkerData,
    }
}

pub(super) struct ThreadData {
    pub(super) name: String,
    pub(super) pid: i32,
    pub(super) tid: u64,
    pub(super) is_main: bool,
    pub(super) sample_len: usize,

    pub(super) stack_table: StackTable,
    pub(super) frame_table: FrameTable,
    pub(super) func_table: FuncTable,
    pub(super) resource_table: ResourceTable,
    pub(super) marker_table: MarkerTable,

    stack_cache: FxHashMap<(FrameIdx, Option<StackIdx>), StackIdx>,
    frame_cache: FxHashMap<FrameKey, FrameIdx>,
    func_cache: FxHashMap<FuncKey, FuncIdx>,
    resource_cache: FxHashMap<StringIdx, ResourceIdx>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FuncKey {
    name: StringIdx,
    file: StringIdx,
    resource: StringIdx,
    is_python: bool,
    line: Option<i32>,
    column: Option<i32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FrameKey {
    func: FuncIdx,
    address: Option<u64>,
    line: Option<i32>,
    column: Option<i32>,
    category: Category,
}

impl ThreadData {
    #[must_use]
    pub(super) fn new(pid: i32, tid: u64, is_main: bool) -> Self {
        Self {
            name: format!("Thread-{tid}"),
            pid,
            tid,
            is_main,
            sample_len: 0,
            stack_table: StackTable::new(),
            frame_table: FrameTable::new(),
            func_table: FuncTable::new(),
            resource_table: ResourceTable::new(),
            marker_table: MarkerTable::new(),
            stack_cache: FxHashMap::with_capacity_and_hasher(256, FxBuildHasher),
            frame_cache: FxHashMap::with_capacity_and_hasher(128, FxBuildHasher),
            func_cache: FxHashMap::with_capacity_and_hasher(64, FxBuildHasher),
            resource_cache: FxHashMap::with_capacity_and_hasher(32, FxBuildHasher),
        }
    }

    pub(super) fn add_marker(
        &mut self,
        name_idx: StringIdx,
        start: f64,
        end: f64,
        category: Category,
        data: MarkerData,
    ) -> std::io::Result<()> {
        // JSON numbers must be finite, and duration intervals cannot run
        // backward.
        if !start.is_finite() || !end.is_finite() || end < start {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid Gecko marker range {start}..{end}"),
            ));
        }
        self.marker_table.push(MarkerRow {
            name: name_idx,
            start_time: start,
            end_time: end,
            phase: 1,
            category,
            data,
        })
    }

    /// Intern one frame and its resource, function, and root-prefix stack row.
    ///
    /// Gecko expects Python functions in the `isJS` compatibility column.
    pub(super) fn intern_stack_frame(
        &mut self,
        frame: GeckoFrame,
        prefix: Option<StackIdx>,
    ) -> std::io::Result<StackIdx> {
        let GeckoFrame {
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            func_line,
            func_column,
            address,
            category,
        } = frame;
        let is_python = category == Category::Python;

        let func_key = FuncKey {
            name: name_idx,
            file: file_idx,
            resource: resource_name_idx,
            is_python,
            line: func_line,
            column: func_column,
        };
        let func_idx = if let Some(&idx) = self.func_cache.get(&func_key) {
            idx
        } else {
            let resource_idx = if let Some(&res_idx) = self.resource_cache.get(&resource_name_idx) {
                res_idx
            } else {
                let res_idx = self.resource_table.push(ResourceRow {
                    name: resource_name_idx,
                    resource_type: RESOURCE_TYPE_LIBRARY,
                })?;
                self.resource_cache.insert(resource_name_idx, res_idx);
                res_idx
            };

            let idx = self.func_table.push(FuncRow {
                name: name_idx,
                is_js: is_python,
                resource: Some(resource_idx),
                filename: Some(file_idx),
                line_number: func_line,
                column_number: func_column,
            })?;

            self.func_cache.insert(func_key, idx);
            idx
        };

        let frame_key = FrameKey {
            func: func_idx,
            address,
            line,
            column,
            category,
        };
        let frame_idx = if let Some(&idx) = self.frame_cache.get(&frame_key) {
            idx
        } else {
            let idx = self.frame_table.push(FrameRow {
                func: func_idx,
                address,
                line,
                column,
                category,
            })?;
            self.frame_cache.insert(frame_key, idx);
            idx
        };

        let stack_key = (frame_idx, prefix);
        if let Some(&idx) = self.stack_cache.get(&stack_key) {
            Ok(idx)
        } else {
            let idx = self.stack_table.push(StackRow {
                frame: frame_idx,
                prefix,
                category,
            })?;
            self.stack_cache.insert(stack_key, idx);
            Ok(idx)
        }
    }
}
