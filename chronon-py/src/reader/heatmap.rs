use super::{
    binary_err_to_py,
    common::{basename, SharedProfileData},
    CollapsedStack, HeatmapData, LineOpcodeStat, OpcodePosition, RuntimeStats,
};
use chronon_formats::collectors::binary_format::{
    LendingIterator, ProfileFrame, ProfileSample, StatusFlags,
};
use pyo3::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;

type OpcodePositionCounts = HashMap<(i32, i32), u64>;
type OpcodeStat = (u64, OpcodePositionCounts);
type OpcodeStatsByOpcode = HashMap<u8, OpcodeStat>;
type LineOpcodeMap = HashMap<i32, OpcodeStatsByOpcode>;

#[derive(Clone, Copy)]
struct ResolvedFrameForHeatmap {
    file_idx: u32,
    function_idx: u32,
    line: i32,
    opcode: Option<u8>,
    column: i32,
    end_column: i32,
}

#[inline]
fn matches_source_file(file_path: &str, target_file: &str, target_basename: &str) -> bool {
    file_path == target_file || basename(file_path) == target_basename
}

#[inline]
fn update_runtime_stats(stats: &mut RuntimeStats, sample: &ProfileSample) {
    stats.total_samples += 1;
    if sample.status.contains(StatusFlags::HAS_GIL) {
        stats.gil_held += 1;
    }
    if sample.status.contains(StatusFlags::GIL_REQUESTED) {
        stats.gil_requested += 1;
    }
    if sample.status.contains(StatusFlags::ON_CPU) {
        stats.on_cpu += 1;
    }
    if sample.status.contains(StatusFlags::UNKNOWN) {
        stats.cpu_unknown += 1;
    }
    if sample.status.contains(StatusFlags::HAS_EXCEPTION) {
        stats.has_exception += 1;
    }
    if sample.status.contains(StatusFlags::IN_GC) {
        stats.gc_samples += 1;
    }
}

fn short_function_label(function: &str) -> Cow<'_, str> {
    if function == "<module>" {
        return Cow::Borrowed(function);
    }
    if function.chars().count() > 48 {
        let prefix: String = function.chars().take(22).collect();
        let suffix_start = function.char_indices().rev().nth(21).map_or(0, |(i, _)| i);
        let suffix = &function[suffix_start..];
        return Cow::Owned(format!("{prefix}...{suffix}"));
    }
    Cow::Borrowed(function)
}

fn build_collapsed_stack_label<'a>(
    frames: impl Iterator<Item = &'a ResolvedFrameForHeatmap>,
    strings: &[String],
    source_file: &str,
    source_basename: &str,
    shorten: bool,
) -> String {
    let mut stack = String::new();
    let mut emitted_any = false;
    for frame in frames {
        let Some(file) = strings.get(frame.file_idx as usize) else {
            continue;
        };
        let Some(function) = strings.get(frame.function_idx as usize) else {
            continue;
        };
        if emitted_any {
            stack.push(';');
        }
        emitted_any = true;
        let function = if shorten {
            short_function_label(function)
        } else {
            Cow::Borrowed(function.as_str())
        };
        let file_label = if matches_source_file(file, source_file, source_basename) {
            "<cell>"
        } else {
            basename(file)
        };
        let _ = write!(stack, "{} ({}:{})", function, file_label, frame.line);
    }
    stack
}

fn frame_matches_source(
    strings: &[String],
    file_idx: u32,
    target_file: &str,
    target_basename: &str,
) -> bool {
    let Some(file) = strings.get(file_idx as usize) else {
        return false;
    };
    matches_source_file(file, target_file, target_basename)
}

struct HeatmapContext<'a> {
    strings: &'a [String],
    source_file: &'a str,
    source_basename: &'a str,
    anchor_file: Option<&'a str>,
    anchor_basename: Option<&'a str>,
    thread_id: Option<u64>,
    sample_interval_us: u64,
}

#[derive(Default)]
struct HeatmapState {
    cumulative_by_line: HashMap<i32, u64>,
    self_by_line: HashMap<i32, u64>,
    opcode_rows: LineOpcodeMap,
    runtime_all: RuntimeStats,
    runtime_anchor: RuntimeStats,
    collapsed_all: HashMap<String, u64>,
    collapsed_anchor: HashMap<String, u64>,
}

fn resolve_sample_frames_into(
    sample: &ProfileSample,
    frames: &[ProfileFrame],
    buf: &mut Vec<ResolvedFrameForHeatmap>,
) {
    buf.clear();
    for &frame_idx in &*sample.frames {
        let Some(frame) = frames.get(frame_idx as usize) else {
            continue;
        };
        buf.push(ResolvedFrameForHeatmap {
            file_idx: frame.file_name_idx,
            function_idx: frame.func_name_idx,
            line: frame.position.lineno,
            opcode: frame.position.opcode,
            column: frame.position.column,
            end_column: frame.position.end_column,
        });
    }
}

fn update_opcode_rows(opcode_rows: &mut LineOpcodeMap, top: &ResolvedFrameForHeatmap) {
    if let Some(opcode) = top.opcode {
        if top.line > 0 {
            let entry = opcode_rows
                .entry(top.line)
                .or_default()
                .entry(opcode)
                .or_insert((0, HashMap::new()));
            entry.0 += 1;
            if top.column >= 0 && top.end_column >= 0 {
                *entry.1.entry((top.column, top.end_column)).or_insert(0) += 1;
            }
        }
    }
}

fn update_line_and_opcode_stats(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrameForHeatmap],
) {
    for frame in resolved_frames {
        if frame_matches_source(
            ctx.strings,
            frame.file_idx,
            ctx.source_file,
            ctx.source_basename,
        ) && frame.line > 0
        {
            *state.cumulative_by_line.entry(frame.line).or_insert(0) += ctx.sample_interval_us;
        }
    }

    if let Some(top) = resolved_frames.first() {
        if frame_matches_source(
            ctx.strings,
            top.file_idx,
            ctx.source_file,
            ctx.source_basename,
        ) && top.line > 0
        {
            *state.self_by_line.entry(top.line).or_insert(0) += ctx.sample_interval_us;
            update_opcode_rows(&mut state.opcode_rows, top);
        }
    }
}

fn update_collapsed_all(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrameForHeatmap],
) {
    let stack_all = build_collapsed_stack_label(
        resolved_frames.iter().rev(),
        ctx.strings,
        ctx.source_file,
        ctx.source_basename,
        false,
    );
    if !stack_all.is_empty() {
        *state.collapsed_all.entry(stack_all).or_insert(0) += 1;
    }
}

fn find_anchor_idx(
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrameForHeatmap],
) -> Option<usize> {
    let anchor_file = ctx.anchor_file?;
    let anchor_basename = ctx.anchor_basename.unwrap_or("");
    for (idx, frame) in resolved_frames.iter().enumerate() {
        if frame_matches_source(ctx.strings, frame.file_idx, anchor_file, anchor_basename) {
            return Some(idx);
        }
    }
    None
}

fn build_anchor_compact_frames_into(
    resolved_frames: &[ResolvedFrameForHeatmap],
    anchor_idx: usize,
    buf: &mut Vec<ResolvedFrameForHeatmap>,
) {
    buf.clear();
    for idx in (0..=anchor_idx).rev() {
        let frame = resolved_frames[idx];
        let duplicate = buf.last().is_some_and(|prev| {
            prev.file_idx == frame.file_idx
                && prev.line == frame.line
                && prev.function_idx == frame.function_idx
        });
        if !duplicate {
            buf.push(frame);
        }
    }
}

fn update_anchor_stats(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    sample: &ProfileSample,
    resolved_frames: &[ResolvedFrameForHeatmap],
    compact_buf: &mut Vec<ResolvedFrameForHeatmap>,
) {
    if ctx.anchor_file.is_none() {
        return;
    }
    if let Some(tid) = ctx.thread_id {
        if sample.thread_id != tid {
            return;
        }
    }

    let Some(anchor_idx) = find_anchor_idx(ctx, resolved_frames) else {
        return;
    };

    update_runtime_stats(&mut state.runtime_anchor, sample);
    build_anchor_compact_frames_into(resolved_frames, anchor_idx, compact_buf);
    let stack_anchor = build_collapsed_stack_label(
        compact_buf.iter(),
        ctx.strings,
        ctx.source_file,
        ctx.source_basename,
        true,
    );
    if !stack_anchor.is_empty() {
        *state.collapsed_anchor.entry(stack_anchor).or_insert(0) += 1;
    }
}

fn finalize_opcode_stats(opcode_rows: LineOpcodeMap) -> Vec<LineOpcodeStat> {
    let mut opcode_stats: Vec<LineOpcodeStat> = Vec::new();
    for (line, opcode_map) in opcode_rows {
        for (opcode, (count, positions)) in opcode_map {
            let mut pos_rows: Vec<OpcodePosition> = positions
                .into_iter()
                .map(|((column, end_column), count)| OpcodePosition {
                    column,
                    end_column,
                    count,
                })
                .collect();
            pos_rows.sort_unstable_by(|a, b| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| a.column.cmp(&b.column))
                    .then_with(|| a.end_column.cmp(&b.end_column))
            });
            opcode_stats.push(LineOpcodeStat {
                line,
                opcode,
                count,
                positions: pos_rows,
            });
        }
    }
    opcode_stats.sort_unstable_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.opcode.cmp(&b.opcode))
            .then_with(|| b.count.cmp(&a.count))
    });
    opcode_stats
}

pub(super) fn compute_heatmap_payload(
    shared: &SharedProfileData,
    source_file: &str,
    anchor_source_file: Option<&str>,
    thread_id: Option<u64>,
) -> PyResult<HeatmapData> {
    let source_basename = basename(source_file).to_string();
    let frames = shared.reader.frames();
    let strings = shared.reader.strings();
    let ctx = HeatmapContext {
        strings,
        source_file,
        source_basename: &source_basename,
        anchor_file: anchor_source_file,
        anchor_basename: anchor_source_file.map(basename),
        thread_id,
        sample_interval_us: shared.sample_interval_us,
    };

    let mut state = HeatmapState::default();
    let mut resolved_buf: Vec<ResolvedFrameForHeatmap> = Vec::new();
    let mut compact_buf: Vec<ResolvedFrameForHeatmap> = Vec::new();

    let mut stream = shared.reader.samples();
    while let Some(sample_res) = stream.next() {
        let sample = sample_res.map_err(binary_err_to_py)?.to_owned();
        update_runtime_stats(&mut state.runtime_all, &sample);
        resolve_sample_frames_into(&sample, frames, &mut resolved_buf);
        update_line_and_opcode_stats(&mut state, &ctx, &resolved_buf);
        update_collapsed_all(&mut state, &ctx, &resolved_buf);
        update_anchor_stats(&mut state, &ctx, &sample, &resolved_buf, &mut compact_buf);
    }

    let HeatmapState {
        cumulative_by_line,
        self_by_line,
        opcode_rows,
        runtime_all,
        runtime_anchor,
        collapsed_all,
        collapsed_anchor,
    } = state;

    let use_anchor = ctx.anchor_file.is_some() && runtime_anchor.total_samples > 0;
    let runtime_stats = if use_anchor {
        runtime_anchor
    } else {
        runtime_all
    };
    let collapsed = if use_anchor {
        collapsed_anchor
    } else {
        collapsed_all
    };

    let opcode_stats = finalize_opcode_stats(opcode_rows);

    let collapsed_rows: Vec<CollapsedStack> = collapsed
        .into_iter()
        .map(|(stack, count)| CollapsedStack { stack, count })
        .collect();

    Ok(HeatmapData {
        cumulative_line_times: cumulative_by_line,
        self_line_times: self_by_line,
        opcode_stats,
        runtime_stats,
        collapsed_stacks: collapsed_rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_stack_does_not_start_with_separator_when_initial_frames_are_skipped() {
        let frames = [
            ResolvedFrameForHeatmap {
                file_idx: 99,
                function_idx: 0,
                line: 10,
                opcode: None,
                column: -1,
                end_column: -1,
            },
            ResolvedFrameForHeatmap {
                file_idx: 0,
                function_idx: 1,
                line: 20,
                opcode: None,
                column: -1,
                end_column: -1,
            },
        ];
        let strings = vec!["mod.py".to_string(), "func".to_string()];

        let label = build_collapsed_stack_label(frames.iter(), &strings, "mod.py", "mod.py", false);

        assert!(!label.starts_with(';'));
        assert_eq!(label, "func (<cell>:20)");
    }

    #[test]
    fn line_and_self_maps_ignore_non_positive_lines() {
        let strings = vec!["target.py".to_string(), "f".to_string()];
        let ctx = HeatmapContext {
            strings: &strings,
            source_file: "target.py",
            source_basename: "target.py",
            anchor_file: None,
            anchor_basename: None,
            thread_id: None,
            sample_interval_us: 1000,
        };
        let mut state = HeatmapState::default();
        let resolved_frames = vec![
            ResolvedFrameForHeatmap {
                file_idx: 0,
                function_idx: 1,
                line: -1,
                opcode: None,
                column: -1,
                end_column: -1,
            },
            ResolvedFrameForHeatmap {
                file_idx: 0,
                function_idx: 1,
                line: 0,
                opcode: None,
                column: -1,
                end_column: -1,
            },
            ResolvedFrameForHeatmap {
                file_idx: 0,
                function_idx: 1,
                line: 7,
                opcode: None,
                column: -1,
                end_column: -1,
            },
        ];

        update_line_and_opcode_stats(&mut state, &ctx, &resolved_frames);

        assert!(!state.cumulative_by_line.contains_key(&-1));
        assert!(!state.cumulative_by_line.contains_key(&0));
        assert_eq!(state.cumulative_by_line.get(&7), Some(&1000));

        // Top frame is invalid (-1), so self map should remain empty.
        assert!(state.self_by_line.is_empty());
    }
}
