//! Per-thread data structures for Gecko format.

use rustc_hash::FxHashMap;

use super::{CATEGORY_NATIVE, CATEGORY_PYTHON, RESOURCE_TYPE_LIBRARY};

#[derive(Clone)]
pub enum MarkerData {
    StateTransition {
        marker_type: &'static str,
        duration: f64,
        tid: u64,
    },
}

pub struct ThreadData {
    pub name: String,
    pub tid: u64,
    pub is_main: bool,

    pub sample_stacks: Vec<Option<u32>>,
    pub sample_times: Vec<f64>,

    pub stack_frames: Vec<u32>,
    pub stack_prefixes: Vec<Option<u32>>,
    pub stack_categories: Vec<u32>,

    pub frame_funcs: Vec<u32>,
    pub frame_lines: Vec<Option<i32>>,
    pub frame_columns: Vec<Option<i32>>,
    pub frame_categories: Vec<u32>,

    pub func_names: Vec<u32>,
    pub func_is_js: Vec<bool>,
    pub func_resources: Vec<Option<u32>>,
    pub func_filenames: Vec<Option<u32>>,
    pub func_line_numbers: Vec<Option<i32>>,

    pub resource_names: Vec<u32>,
    pub resource_types: Vec<u32>,

    pub marker_names: Vec<u32>,
    pub marker_start_times: Vec<f64>,
    pub marker_end_times: Vec<f64>,
    pub marker_phases: Vec<u32>,
    pub marker_categories: Vec<u32>,
    pub marker_data: Vec<MarkerData>,

    stack_cache: FxHashMap<(u32, Option<u32>), u32>,
    frame_cache: FxHashMap<(u32, Option<i32>, Option<i32>), u32>,
    func_cache: FxHashMap<(u32, u32), u32>,
    resource_cache: FxHashMap<u32, u32>,
}

impl ThreadData {
    #[must_use]
    pub fn new(tid: u64, is_main: bool) -> Self {
        Self {
            name: format!("Thread-{tid}"),
            tid,
            is_main,
            sample_stacks: Vec::with_capacity(4096),
            sample_times: Vec::with_capacity(4096),
            stack_frames: Vec::with_capacity(256),
            stack_prefixes: Vec::with_capacity(256),
            stack_categories: Vec::with_capacity(256),
            frame_funcs: Vec::with_capacity(128),
            frame_lines: Vec::with_capacity(128),
            frame_columns: Vec::with_capacity(128),
            frame_categories: Vec::with_capacity(128),
            func_names: Vec::with_capacity(64),
            func_is_js: Vec::with_capacity(64),
            func_resources: Vec::with_capacity(64),
            func_filenames: Vec::with_capacity(64),
            func_line_numbers: Vec::with_capacity(64),
            resource_names: Vec::with_capacity(32),
            resource_types: Vec::with_capacity(32),
            marker_names: Vec::with_capacity(64),
            marker_start_times: Vec::with_capacity(64),
            marker_end_times: Vec::with_capacity(64),
            marker_phases: Vec::with_capacity(64),
            marker_categories: Vec::with_capacity(64),
            marker_data: Vec::with_capacity(64),
            stack_cache: FxHashMap::default(),
            frame_cache: FxHashMap::default(),
            func_cache: FxHashMap::default(),
            resource_cache: FxHashMap::default(),
        }
    }

    pub fn add_marker(
        &mut self,
        name_idx: u32,
        start: f64,
        end: f64,
        category: u32,
        data: MarkerData,
    ) {
        self.marker_names.push(name_idx);
        self.marker_start_times.push(start);
        self.marker_end_times.push(end);
        self.marker_phases.push(1);
        self.marker_categories.push(category);
        self.marker_data.push(data);
    }

    pub fn add_frame(
        &mut self,
        name_idx: u32,
        file_idx: u32,
        line: Option<i32>,
        column: Option<i32>,
        is_python: bool,
        prefix: Option<u32>,
    ) -> u32 {
        let category = if is_python {
            CATEGORY_PYTHON
        } else {
            CATEGORY_NATIVE
        };

        let func_key = (name_idx, file_idx);
        let func_idx = if let Some(&idx) = self.func_cache.get(&func_key) {
            idx
        } else {
            // Array index won't exceed u32::MAX
            let idx = self.func_names.len() as u32;
            self.func_names.push(name_idx);
            self.func_is_js.push(is_python);
            self.func_filenames.push(Some(file_idx));
            self.func_line_numbers.push(line);

            let resource_idx = if let Some(&res_idx) = self.resource_cache.get(&file_idx) {
                res_idx
            } else {
                // Array index won't exceed u32::MAX
                let res_idx = self.resource_names.len() as u32;
                self.resource_names.push(file_idx);
                self.resource_types.push(RESOURCE_TYPE_LIBRARY);
                self.resource_cache.insert(file_idx, res_idx);
                res_idx
            };
            self.func_resources.push(Some(resource_idx));

            self.func_cache.insert(func_key, idx);
            idx
        };

        let frame_key = (func_idx, line, column);
        let frame_idx = if let Some(&idx) = self.frame_cache.get(&frame_key) {
            idx
        } else {
            // Array index won't exceed u32::MAX
            let idx = self.frame_funcs.len() as u32;
            self.frame_funcs.push(func_idx);
            self.frame_lines.push(line);
            self.frame_columns.push(column);
            self.frame_categories.push(category);
            self.frame_cache.insert(frame_key, idx);
            idx
        };

        let stack_key = (frame_idx, prefix);
        if let Some(&idx) = self.stack_cache.get(&stack_key) {
            idx
        } else {
            // Array index won't exceed u32::MAX
            let idx = self.stack_frames.len() as u32;
            self.stack_frames.push(frame_idx);
            self.stack_prefixes.push(prefix);
            self.stack_categories.push(category);
            self.stack_cache.insert(stack_key, idx);
            idx
        }
    }
}
