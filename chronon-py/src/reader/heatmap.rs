//! Heatmap and collapsed-stack aggregation for stored profiles.

use super::{
    common::{basename, SharedProfileData},
    CollapsedStack, HeatmapData, LineOpcodeStat, OpcodePosition, ProfileError, RuntimeStats,
};
use chronon::ThreadStatus;
use chronon_formats::collectors::binary_format::{ResolvedFrame, StatusCounts};
use chronon_formats::output::formatting::{
    fold_collapsed, write_resolved_frame_collapsed_with_labels,
};
use pyo3::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;

type OpcodePositionCounts = HashMap<(i32, i32), u64>;
type OpcodeStat = (u64, OpcodePositionCounts);
type OpcodeStatsByOpcode = HashMap<u8, OpcodeStat>;
type LineOpcodeMap = HashMap<i32, OpcodeStatsByOpcode>;

#[derive(Clone, Copy)]
/// Source path matcher with a basename fallback for notebook and copied files.
struct SourceFile<'a> {
    path: &'a str,
    basename: &'a str,
}

impl<'a> SourceFile<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            path,
            basename: basename(path),
        }
    }

    fn matches(self, path: &str) -> bool {
        path == self.path || basename(path) == self.basename
    }
}

fn short_function_label(function: &str) -> Cow<'_, str> {
    if function == "<module>" {
        return Cow::Borrowed(function);
    }
    if function.chars().count() > 48 {
        let prefix_end = function
            .char_indices()
            .nth(22)
            .map_or(function.len(), |(i, _)| i);
        let prefix = &function[..prefix_end];
        let suffix_start = function.char_indices().rev().nth(21).map_or(0, |(i, _)| i);
        let suffix = &function[suffix_start..];
        return Cow::Owned(format!("{prefix}...{suffix}"));
    }
    Cow::Borrowed(function)
}

struct HeatmapContext<'a> {
    source: SourceFile<'a>,
    anchor: Option<SourceFile<'a>>,
    thread_id: Option<u64>,
    sample_interval_us: u64,
}

#[derive(Default)]
/// Aggregates built in one pass over the profile sample stream.
struct HeatmapState {
    cumulative_by_line: HashMap<i32, u64>,
    self_by_line: HashMap<i32, u64>,
    opcode_rows: LineOpcodeMap,
    runtime_all: StatusCounts,
    runtime_anchor: StatusCounts,
    collapsed_all: HashMap<String, u64>,
    collapsed_anchor: HashMap<String, u64>,
    stack_buf: String,
}

fn update_opcode_rows(opcode_rows: &mut LineOpcodeMap, top: &ResolvedFrame<'_>) {
    if let Some(opcode) = top.opcode {
        if top.line > 0 {
            let entry = opcode_rows
                .entry(top.line)
                .or_default()
                .entry(opcode)
                .or_insert((0, HashMap::new()));
            entry.0 += 1;
            if let (Some(column), Some(end_column)) = (top.column, top.end_column) {
                *entry.1.entry((column, end_column)).or_insert(0) += 1;
            }
        }
    }
}

fn update_line_and_opcode_stats(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrame<'_>],
) {
    for frame in resolved_frames {
        if ctx.source.matches(frame.file_name) && frame.line > 0 {
            *state.cumulative_by_line.entry(frame.line).or_insert(0) += ctx.sample_interval_us;
        }
    }

    if let Some(top) = resolved_frames.first() {
        if ctx.source.matches(top.file_name) && top.line > 0 {
            *state.self_by_line.entry(top.line).or_insert(0) += ctx.sample_interval_us;
            update_opcode_rows(&mut state.opcode_rows, top);
        }
    }
}

fn fold_heatmap_stack<'a>(
    counts: &mut HashMap<String, u64>,
    stack_buf: &mut String,
    frames: impl IntoIterator<Item = ResolvedFrame<'a>>,
    ctx: &HeatmapContext<'_>,
    shorten: bool,
) {
    fold_collapsed(counts, stack_buf, frames, |frame, stack| {
        let function = if shorten {
            short_function_label(frame.func_name)
        } else {
            Cow::Borrowed(frame.func_name)
        };
        let file_label = if ctx.source.matches(frame.file_name) {
            "<cell>"
        } else {
            basename(frame.file_name)
        };
        write_resolved_frame_collapsed_with_labels(frame, function.as_ref(), file_label, stack);
    });
}

fn update_collapsed_all(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrame<'_>],
) {
    fold_heatmap_stack(
        &mut state.collapsed_all,
        &mut state.stack_buf,
        resolved_frames.iter().rev().copied(),
        ctx,
        false,
    );
}

fn find_anchor_idx(
    ctx: &HeatmapContext<'_>,
    resolved_frames: &[ResolvedFrame<'_>],
) -> Option<usize> {
    let anchor = ctx.anchor?;
    resolved_frames
        .iter()
        .position(|frame| anchor.matches(frame.file_name))
}

/// Build the anchored stack in collapsed-stack order and remove adjacent repeats.
fn build_anchor_compact_frames_into<'a>(
    resolved_frames: &[ResolvedFrame<'a>],
    anchor_idx: usize,
    buf: &mut Vec<ResolvedFrame<'a>>,
) {
    buf.clear();
    for idx in (0..=anchor_idx).rev() {
        let frame = resolved_frames[idx];
        let duplicate = buf.last().is_some_and(|prev| {
            prev.file_name == frame.file_name
                && prev.line == frame.line
                && prev.func_name == frame.func_name
        });
        if !duplicate {
            buf.push(frame);
        }
    }
}

fn update_anchor_stats<'a>(
    state: &mut HeatmapState,
    ctx: &HeatmapContext<'_>,
    thread_id: u64,
    status: ThreadStatus,
    resolved_frames: &[ResolvedFrame<'a>],
    compact_buf: &mut Vec<ResolvedFrame<'a>>,
) {
    if let Some(tid) = ctx.thread_id {
        if thread_id != tid {
            return;
        }
    }

    let Some(anchor_idx) = find_anchor_idx(ctx, resolved_frames) else {
        return;
    };

    state.runtime_anchor.record(status);
    build_anchor_compact_frames_into(resolved_frames, anchor_idx, compact_buf);
    fold_heatmap_stack(
        &mut state.collapsed_anchor,
        &mut state.stack_buf,
        compact_buf.iter().copied(),
        ctx,
        true,
    );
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
            // Put frequent positions first. Source columns give equal counts a
            // stable order.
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
    // Order rows by source line, then opcode.
    opcode_stats.sort_unstable_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.opcode.cmp(&b.opcode))
            .then_with(|| b.count.cmp(&a.count))
    });
    opcode_stats
}

fn accumulate_heatmap_state(
    shared: &SharedProfileData,
    ctx: &HeatmapContext<'_>,
) -> Result<HeatmapState, ProfileError> {
    let mut state = HeatmapState::default();
    let mut resolved_buf: Vec<ResolvedFrame<'_>> = Vec::new();
    let mut compact_buf: Vec<ResolvedFrame<'_>> = Vec::new();

    let mut stream = shared.reader.samples()?;
    while let Some(sample_res) = stream.next_sample() {
        let sample = sample_res?;
        state.runtime_all.record(sample.status);
        resolved_buf.clear();
        for &frame_idx in sample.frames {
            resolved_buf.push(shared.reader.resolve(frame_idx)?);
        }
        update_line_and_opcode_stats(&mut state, ctx, &resolved_buf);
        update_collapsed_all(&mut state, ctx, &resolved_buf);
        update_anchor_stats(
            &mut state,
            ctx,
            sample.thread_id.as_u64(),
            sample.status,
            &resolved_buf,
            &mut compact_buf,
        );
    }

    Ok(state)
}

pub(super) fn compute_heatmap_payload(
    shared: &SharedProfileData,
    source_file: &str,
    anchor_source_file: Option<&str>,
    thread_id: Option<u64>,
) -> PyResult<HeatmapData> {
    let sample_interval_us = shared
        .reader
        .sample_interval()
        .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("profile has no sample interval"))?
        .get();
    let ctx = HeatmapContext {
        source: SourceFile::new(source_file),
        anchor: anchor_source_file.map(SourceFile::new),
        thread_id,
        sample_interval_us,
    };

    let state = accumulate_heatmap_state(shared, &ctx)?;

    let HeatmapState {
        cumulative_by_line,
        self_by_line,
        opcode_rows,
        runtime_all,
        runtime_anchor,
        collapsed_all,
        collapsed_anchor,
        ..
    } = state;

    // If the requested anchor never appears, return the unfiltered runtime and
    // stack data instead of an empty comparison view.
    let use_anchor = ctx.anchor.is_some() && runtime_anchor.total_samples > 0;
    let runtime_stats: RuntimeStats = if use_anchor {
        runtime_anchor
    } else {
        runtime_all
    }
    .into();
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
    use chronon_formats::collectors::binary_format::FrameKind;

    fn python_frame<'a>(file_name: &'a str, func_name: &'a str, line: i32) -> ResolvedFrame<'a> {
        ResolvedFrame {
            kind: FrameKind::Python,
            file_name,
            func_name,
            line,
            end_line: None,
            column: None,
            end_column: None,
            opcode: None,
        }
    }

    #[test]
    fn shortened_function_labels_preserve_unicode_boundaries() {
        let unshortened = "é".repeat(48);
        assert_eq!(
            short_function_label(&unshortened),
            Cow::Borrowed(unshortened.as_str())
        );
        let prefix = "é".repeat(22);
        let suffix = "🦀".repeat(22);
        let function = format!("{prefix}middle{suffix}");
        assert_eq!(
            short_function_label(&function),
            format!("{prefix}...{suffix}")
        );
    }

    #[test]
    fn collapsed_stack_uses_cell_label() {
        let frames = [python_frame("mod.py", "func", 20)];
        let ctx = HeatmapContext {
            source: SourceFile::new("mod.py"),
            anchor: None,
            thread_id: None,
            sample_interval_us: 1_000,
        };
        let mut counts = HashMap::new();

        fold_heatmap_stack(&mut counts, &mut String::new(), frames, &ctx, false);

        assert_eq!(counts.get("func (<cell>:20)"), Some(&1));
    }

    #[test]
    fn collapsed_stack_escapes_structural_delimiters() {
        let frames = [python_frame("odd;file.py", "func;with\nnewline", 20)];
        let ctx = HeatmapContext {
            source: SourceFile::new("target.py"),
            anchor: None,
            thread_id: None,
            sample_interval_us: 1_000,
        };
        let mut counts = HashMap::new();

        fold_heatmap_stack(&mut counts, &mut String::new(), frames, &ctx, false);

        assert_eq!(
            counts.get("func%3Bwith%0Anewline (odd%3Bfile.py:20)"),
            Some(&1)
        );
    }

    #[test]
    fn line_and_self_maps_ignore_non_positive_lines() {
        let ctx = HeatmapContext {
            source: SourceFile::new("target.py"),
            anchor: None,
            thread_id: None,
            sample_interval_us: 1000,
        };
        let mut state = HeatmapState::default();
        let resolved_frames = vec![
            python_frame("target.py", "f", -1),
            python_frame("target.py", "f", 0),
            python_frame("target.py", "f", 7),
        ];

        update_line_and_opcode_stats(&mut state, &ctx, &resolved_frames);

        assert!(!state.cumulative_by_line.contains_key(&-1));
        assert!(!state.cumulative_by_line.contains_key(&0));
        assert_eq!(state.cumulative_by_line.get(&7), Some(&1000));

        // Top frame is invalid (-1), so self map should remain empty.
        assert!(state.self_by_line.is_empty());
    }
}
