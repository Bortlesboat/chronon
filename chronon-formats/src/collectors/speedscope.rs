//! Speedscope collector - produces speedscope.app compatible JSON.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::rc::Rc;

use rustc_hash::FxHashMap;

use chronon_unwind::native::NativeFrame;
use chronon_unwind::types::{FrameInfo, FrameList, FrameRef};

use super::Collector;

/// A frame in the speedscope format.
#[derive(Clone)]
struct SpeedscopeFrame {
    name: Rc<str>,
    file: Option<Rc<str>>,
    line: Option<i32>,
    col: Option<i32>,
}

/// Per-thread/profile data using flat storage for efficiency.
struct ProfileData {
    name: String,
    sample_frames: Vec<u32>,
    sample_offsets: Vec<u32>,
    weights: Vec<f64>,
}

impl ProfileData {
    fn new(name: String) -> Self {
        let mut offsets = Vec::with_capacity(4097);
        offsets.push(0); // First sample starts at 0
        Self {
            name,
            sample_frames: Vec::with_capacity(4096 * 16),
            sample_offsets: offsets,
            weights: Vec::with_capacity(4096),
        }
    }

    #[inline]
    fn push_sample(&mut self, frames: &[u32], weight: f64) {
        self.sample_frames.extend_from_slice(frames);
        // Frame count fits in u32
        self.sample_offsets.push(self.sample_frames.len() as u32);
        self.weights.push(weight);
    }

    fn sample_count(&self) -> usize {
        self.weights.len()
    }

    fn get_sample(&self, idx: usize) -> &[u32] {
        let start = self.sample_offsets[idx] as usize;
        let end = self.sample_offsets[idx + 1] as usize;
        &self.sample_frames[start..end]
    }
}

/// Speedscope collector - produces speedscope.app compatible JSON.
pub struct SpeedscopeCollector {
    frames: Vec<SpeedscopeFrame>,
    frame_cache: FxHashMap<(usize, usize, i32), u32>,

    profiles: FxHashMap<u64, ProfileData>,
    sample_interval_us: u64,
    sample_count: u64,
    sample_buf: Vec<u32>,
}

impl SpeedscopeCollector {
    /// Create a new Speedscope collector.
    #[must_use]
    pub fn new(_start_timestamp_us: u64, sample_interval_us: u64) -> Self {
        Self {
            frames: Vec::with_capacity(256),
            frame_cache: FxHashMap::default(),
            profiles: FxHashMap::default(),
            // Default to 1ms if not specified (for weight calculation)
            sample_interval_us: if sample_interval_us == 0 {
                1000
            } else {
                sample_interval_us
            },
            sample_count: 0,
            sample_buf: Vec::with_capacity(64),
        }
    }

    /// Get or create a frame index for a Python frame.
    #[inline]
    fn get_or_create_python_frame(&mut self, frame: &FrameInfo) -> u32 {
        let key = (
            frame.func_name.as_ptr() as usize,
            frame.file_name.as_ptr() as usize,
            frame.location.lineno,
        );

        if let Some(&idx) = self.frame_cache.get(&key) {
            return idx;
        }

        // Frame count fits in u32
        let idx = self.frames.len() as u32;

        let file = if frame.is_synthetic() {
            None
        } else {
            Some(Rc::from(&frame.file_name[frame.basename_start as usize..]))
        };

        self.frames.push(SpeedscopeFrame {
            name: frame.func_name.clone(),
            file,
            line: Some(frame.location.lineno),
            col: if frame.location.column >= 0 {
                Some(frame.location.column)
            } else {
                None
            },
        });

        self.frame_cache.insert(key, idx);
        idx
    }

    /// Get or create a frame index for a native frame.
    #[inline]
    fn get_or_create_native_frame(&mut self, frame: &NativeFrame) -> u32 {
        if let Some(ref sym) = frame.symbol {
            let key = (
                sym.name.as_ptr() as usize,
                sym.module.as_ptr() as usize,
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                sym.line.map_or(-1, |l| l as i32),
            );

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;

            let basename_start = super::utils::basename_start_index(&sym.module);
            let basename = &sym.module[basename_start..];

            self.frames.push(SpeedscopeFrame {
                name: sym.name.clone(),
                file: Some(Rc::from(basename)),
                // Native line numbers (u32 from DWARF/MachO) won't exceed i32::MAX
                line: sym.line.map(|l| l as i32),
                col: None,
            });

            self.frame_cache.insert(key, idx);
            idx
        } else {
            // 64-bit platform: u64 fits in usize
            let key = (frame.pc as usize, 0usize, -1i32);

            if let Some(&idx) = self.frame_cache.get(&key) {
                return idx;
            }

            // Frame count fits in u32
            let idx = self.frames.len() as u32;
            let name = format!("<0x{:x}>", frame.pc);

            self.frames.push(SpeedscopeFrame {
                name: Rc::from(name.as_str()),
                file: None,
                line: None,
                col: None,
            });

            self.frame_cache.insert(key, idx);
            idx
        }
    }

    /// Process a frame list into the sample buffer.
    #[inline]
    fn process_frame_list(&mut self, frame_list: &FrameList) {
        self.sample_buf.clear();

        for frame_ref in frame_list.iter_all_flamegraph_order() {
            let idx = match frame_ref {
                FrameRef::Python(pf) => self.get_or_create_python_frame(pf),
                FrameRef::Native(nf) => self.get_or_create_native_frame(nf),
            };
            self.sample_buf.push(idx);
        }
    }

    /// Write the JSON output in the exact format speedscope expects.
    fn write_json(&self, writer: &mut impl Write) -> std::io::Result<()> {
        // Opening brace and metadata (order matters for compatibility)
        write!(writer, r#"{{"exporter":"chronon","#)?;
        write!(
            writer,
            r#""$schema":"https://www.speedscope.app/file-format-schema.json","#
        )?;
        write!(writer, r#""name":"Python Profile","#)?;
        write!(writer, r#""activeProfileIndex":0,"#)?;

        // Profiles array (must come before shared)
        write!(writer, r#""profiles":["#)?;
        let mut first_profile = true;

        for profile in self.profiles.values() {
            if profile.sample_count() == 0 {
                continue;
            }

            if !first_profile {
                write!(writer, ",")?;
            }
            first_profile = false;

            let total_weight_us: u64 = profile
                .weights
                .iter()
                .map(|w| {
                    // f64 -> u64: precision loss acceptable
                    (w * 1_000_000.0) as u64
                })
                .sum();

            write!(writer, r#"{{"type":"sampled","#)?;
            write!(writer, r#""name":"{}","#, escape_json_string(&profile.name))?;
            write!(writer, r#""unit":"microseconds","#)?;
            write!(writer, r#""startValue":0,"#)?;
            write!(writer, r#""endValue":{total_weight_us},"#)?;

            // Samples array
            write!(writer, r#""samples":["#)?;
            for i in 0..profile.sample_count() {
                if i > 0 {
                    write!(writer, ",")?;
                }
                let sample = profile.get_sample(i);
                write!(writer, "[")?;
                for (j, &idx) in sample.iter().enumerate() {
                    if j > 0 {
                        write!(writer, ",")?;
                    }
                    write!(writer, "{idx}")?;
                }
                write!(writer, "]")?;
            }
            write!(writer, "],")?;

            // Weights array (in microseconds as integers)
            write!(writer, r#""weights":["#)?;
            for (i, &weight) in profile.weights.iter().enumerate() {
                if i > 0 {
                    write!(writer, ",")?;
                }
                // Weight in microseconds as integer
                // f64 -> u64: precision loss acceptable
                let weight_us = (weight * 1_000_000.0) as u64;
                write!(writer, "{weight_us}")?;
            }
            write!(writer, "]}}")?;
        }
        write!(writer, "],")?;

        // Shared frames (must come after profiles)
        write!(writer, r#""shared":{{"frames":["#)?;
        for (i, frame) in self.frames.iter().enumerate() {
            if i > 0 {
                write!(writer, ",")?;
            }
            write!(writer, r#"{{"name":"{}""#, escape_json_string(&frame.name))?;
            if let Some(ref file) = frame.file {
                write!(writer, r#","file":"{}""#, escape_json_string(file))?;
            }
            if let Some(line) = frame.line {
                write!(writer, r#","line":{line}"#)?;
            }
            if let Some(col) = frame.col {
                write!(writer, r#","col":{col}"#)?;
            }
            write!(writer, "}}")?;
        }
        write!(writer, "]}}}}")?;

        Ok(())
    }
}

impl Collector for SpeedscopeCollector {
    fn collect(
        &mut self,
        thread_id: u64,
        _timestamp_us: u64,
        frame_list: &FrameList,
        _status: chronon_unwind::python::stack::ThreadStatus,
    ) {
        if frame_list.is_empty() {
            return;
        }

        self.process_frame_list(frame_list);
        // Microsecond interval converted to seconds f64 for Speedscope format
        let weight_s = self.sample_interval_us as f64 / 1_000_000.0;
        let profile = self
            .profiles
            .entry(thread_id)
            .or_insert_with(|| ProfileData::new(format!("Thread-{thread_id}")));
        profile.push_sample(&self.sample_buf, weight_s);

        self.sample_count += 1;
    }

    fn finish(self: Box<Self>, output: &str) -> std::io::Result<()> {
        let has_samples = self.profiles.values().any(|p| p.sample_count() > 0);
        if !has_samples {
            eprintln!("Warning: No samples collected, not writing profile");
            return Ok(());
        }

        let file = File::create(output)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        self.write_json(&mut writer)?;
        writer.flush()?;

        eprintln!("Speedscope profile written to {output}");
        eprintln!("Open at: https://www.speedscope.app/");

        Ok(())
    }

    fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

use super::utils::escape_json_string;
