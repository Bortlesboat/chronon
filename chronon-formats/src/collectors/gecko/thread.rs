//! Per-thread data structures for Gecko format.

use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{FrameData, CATEGORY_NATIVE, CATEGORY_PYTHON, RESOURCE_TYPE_LIBRARY};

pub struct GeckoFrameArgs {
    pub name_idx: u32,
    pub file_idx: u32,
    pub resource_name_idx: u32,
    pub line: Option<i32>,
    pub column: Option<i32>,
    pub func_line: Option<i32>,
    pub func_column: Option<i32>,
    pub address: i32,
    pub is_python: bool,
}

#[derive(Clone)]
pub enum MarkerData {
    StateTransition {
        marker_type: &'static str,
        duration: f64,
        /// Raw thread ID (not the composite key) for JSON output.
        tid: u64,
    },
}

pub struct ThreadData {
    pub name: String,
    pub pid: i32,
    pub tid: u64,
    pub is_main: bool,
    pub sample_len: usize,

    pub stack_frames: Vec<u32>,
    pub stack_prefixes: Vec<Option<u32>>,
    pub stack_categories: Vec<u32>,

    pub frame_funcs: Vec<u32>,
    pub frame_addresses: Vec<i32>,
    pub frame_lines: Vec<Option<i32>>,
    pub frame_columns: Vec<Option<i32>>,
    pub frame_categories: Vec<u32>,

    pub func_names: Vec<u32>,
    pub func_is_js: Vec<bool>,
    pub func_resources: Vec<Option<u32>>,
    pub func_filenames: Vec<Option<u32>>,
    pub func_line_numbers: Vec<Option<i32>>,
    pub func_column_numbers: Vec<Option<i32>>,

    pub resource_names: Vec<u32>,
    pub resource_types: Vec<u32>,

    pub marker_names: Vec<u32>,
    pub marker_start_times: Vec<f64>,
    pub marker_end_times: Vec<f64>,
    pub marker_phases: Vec<u32>,
    pub marker_categories: Vec<u32>,
    pub marker_data: Vec<MarkerData>,

    stack_cache: FxHashMap<u128, u32>,
    frame_cache: FxHashMap<u128, u32>,
    func_cache: FxHashMap<u64, u32>,
    resource_cache: FxHashMap<u32, u32>,
    stack_lookup_cache: FxHashMap<u64, Vec<StackLookupEntry>>,
    last_stack_idx: Option<u32>,
    last_stack_hash: u64,
    last_frame_data: Vec<FrameData>,
    last_stack_match: Option<(u64, usize)>,
}

struct StackLookupEntry {
    frame_data: Vec<FrameData>,
    stack_idx: Option<u32>,
}

impl ThreadData {
    #[must_use]
    pub fn new(pid: i32, tid: u64, is_main: bool) -> Self {
        Self {
            name: format!("Thread-{tid}"),
            pid,
            tid,
            is_main,
            sample_len: 0,
            stack_frames: Vec::with_capacity(256),
            stack_prefixes: Vec::with_capacity(256),
            stack_categories: Vec::with_capacity(256),
            frame_funcs: Vec::with_capacity(128),
            frame_addresses: Vec::with_capacity(128),
            frame_lines: Vec::with_capacity(128),
            frame_columns: Vec::with_capacity(128),
            frame_categories: Vec::with_capacity(128),
            func_names: Vec::with_capacity(64),
            func_is_js: Vec::with_capacity(64),
            func_resources: Vec::with_capacity(64),
            func_filenames: Vec::with_capacity(64),
            func_line_numbers: Vec::with_capacity(64),
            func_column_numbers: Vec::with_capacity(64),
            resource_names: Vec::with_capacity(32),
            resource_types: Vec::with_capacity(32),
            marker_names: Vec::with_capacity(64),
            marker_start_times: Vec::with_capacity(64),
            marker_end_times: Vec::with_capacity(64),
            marker_phases: Vec::with_capacity(64),
            marker_categories: Vec::with_capacity(64),
            marker_data: Vec::with_capacity(64),
            stack_cache: FxHashMap::with_capacity_and_hasher(256, FxBuildHasher),
            frame_cache: FxHashMap::with_capacity_and_hasher(128, FxBuildHasher),
            func_cache: FxHashMap::with_capacity_and_hasher(64, FxBuildHasher),
            resource_cache: FxHashMap::with_capacity_and_hasher(32, FxBuildHasher),
            stack_lookup_cache: FxHashMap::with_capacity_and_hasher(256, FxBuildHasher),
            last_stack_idx: None,
            last_stack_hash: 0,
            last_frame_data: Vec::with_capacity(32),
            last_stack_match: None,
        }
    }

    #[inline]
    fn encode_func_key(name_idx: u32, file_idx: u32) -> u64 {
        (u64::from(name_idx) << 32) | u64::from(file_idx)
    }

    #[inline]
    fn encode_option_u32(value: Option<u32>) -> u64 {
        value.map_or(0, |v| u64::from(v) + 1)
    }

    #[inline]
    fn encode_option_i32(value: Option<i32>) -> u64 {
        value.map_or(0, |v| (u64::from(v as u32) << 1) | 1)
    }

    #[inline]
    fn encode_stack_key(frame_idx: u32, prefix: Option<u32>) -> u128 {
        u128::from(frame_idx) | (u128::from(Self::encode_option_u32(prefix)) << 32)
    }

    #[inline]
    fn encode_frame_key(func_idx: u32, line: Option<i32>, column: Option<i32>) -> u128 {
        u128::from(func_idx)
            | (u128::from(Self::encode_option_i32(line)) << 32)
            | (u128::from(Self::encode_option_i32(column)) << 65)
    }

    #[inline]
    pub(super) fn cached_stack_idx(
        &mut self,
        frame_data: &[FrameData],
        stack_hash: u64,
    ) -> Option<Option<u32>> {
        if self.last_stack_hash == stack_hash && self.last_frame_data == frame_data {
            return Some(self.last_stack_idx);
        }

        if let Some((last_hash, last_slot)) = self.last_stack_match {
            if last_hash == stack_hash {
                let last_match = self
                    .stack_lookup_cache
                    .get(&stack_hash)
                    .and_then(|entries| entries.get(last_slot))
                    .filter(|entry| entry.frame_data == frame_data)
                    .map(|entry| entry.stack_idx);
                if last_match.is_some() {
                    return last_match;
                }
            }
        }

        let matched = self
            .stack_lookup_cache
            .get(&stack_hash)
            .and_then(|entries| {
                entries
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| entry.frame_data == frame_data)
                    .map(|(slot, entry)| (slot, entry.stack_idx))
            });

        if let Some((slot, stack_idx)) = matched {
            self.last_stack_match = Some((stack_hash, slot));
            Some(stack_idx)
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn cache_stack_idx(
        &mut self,
        frame_data: &[FrameData],
        stack_hash: u64,
        stack_idx: Option<u32>,
    ) {
        let entries = self
            .stack_lookup_cache
            .entry(stack_hash)
            .or_insert_with(|| Vec::with_capacity(1));
        let slot = entries.len();
        entries.push(StackLookupEntry {
            frame_data: frame_data.to_vec(),
            stack_idx,
        });
        self.last_stack_hash = stack_hash;
        self.last_stack_idx = stack_idx;
        self.last_frame_data.clear();
        self.last_frame_data.extend_from_slice(frame_data);
        self.last_stack_match = Some((stack_hash, slot));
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

    pub fn add_frame(&mut self, args: GeckoFrameArgs, prefix: Option<u32>) -> u32 {
        let GeckoFrameArgs {
            name_idx,
            file_idx,
            resource_name_idx,
            line,
            column,
            func_line,
            func_column,
            address,
            is_python,
        } = args;
        let category = if is_python {
            CATEGORY_PYTHON
        } else {
            CATEGORY_NATIVE
        };

        let func_key = Self::encode_func_key(name_idx, file_idx);
        let func_idx = if let Some(&idx) = self.func_cache.get(&func_key) {
            idx
        } else {
            // Array index won't exceed u32::MAX
            let idx = self.func_names.len() as u32;
            self.func_names.push(name_idx);
            self.func_is_js.push(is_python);
            self.func_filenames.push(Some(file_idx));
            self.func_line_numbers.push(func_line);
            self.func_column_numbers.push(func_column);

            let resource_idx = if let Some(&res_idx) = self.resource_cache.get(&resource_name_idx) {
                res_idx
            } else {
                // Array index won't exceed u32::MAX
                let res_idx = self.resource_names.len() as u32;
                self.resource_names.push(resource_name_idx);
                self.resource_types.push(RESOURCE_TYPE_LIBRARY);
                self.resource_cache.insert(resource_name_idx, res_idx);
                res_idx
            };
            self.func_resources.push(Some(resource_idx));

            self.func_cache.insert(func_key, idx);
            idx
        };

        let frame_key = Self::encode_frame_key(func_idx, line, column);
        let frame_idx = if let Some(&idx) = self.frame_cache.get(&frame_key) {
            idx
        } else {
            // Array index won't exceed u32::MAX
            let idx = self.frame_funcs.len() as u32;
            self.frame_funcs.push(func_idx);
            self.frame_addresses.push(address);
            self.frame_lines.push(line);
            self.frame_columns.push(column);
            self.frame_categories.push(category);
            self.frame_cache.insert(frame_key, idx);
            idx
        };

        let stack_key = Self::encode_stack_key(frame_idx, prefix);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_cache_requires_exact_match() {
        let mut thread = ThreadData::new(1, 7, false);
        let frame_data = [
            FrameData::Python {
                name_idx: 1,
                file_idx: 2,
                lineno: 10,
                column: 0,
                is_python: true,
            },
            FrameData::Native {
                name_idx: 3,
                file_idx: 4,
                resource_idx: 0,
                line: Some(20),
                column: None,
                function_start_line: None,
                function_start_column: None,
                address: 0,
            },
        ];

        assert_eq!(thread.cached_stack_idx(&frame_data, 123), None);

        thread.cache_stack_idx(&frame_data, 123, Some(9));

        assert_eq!(thread.cached_stack_idx(&frame_data, 123), Some(Some(9)));
        assert_eq!(thread.cached_stack_idx(&frame_data, 124), None);

        let changed = [FrameData::Python {
            name_idx: 1,
            file_idx: 2,
            lineno: 11,
            column: 0,
            is_python: true,
        }];
        thread.cache_stack_idx(&changed, 123, Some(11));

        assert_eq!(thread.cached_stack_idx(&frame_data, 123), Some(Some(9)));
        assert_eq!(thread.cached_stack_idx(&changed, 123), Some(Some(11)));
    }
}
