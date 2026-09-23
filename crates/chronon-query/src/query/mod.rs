mod rows;
mod temporal;

use std::num::NonZeroUsize;
use std::path::Path;

use anyhow::{bail, Result};
use rustc_hash::FxHashMap;
use serde_json::{json, Map};

pub use temporal::{timeline, windows};

#[derive(Clone, Copy, Debug, Default)]
struct ComparisonCounts {
    a_samples: i64,
    b_samples: i64,
}

#[derive(Clone, Copy, Debug)]
struct DiffCandidate {
    abs_percent_delta: f64,
    abs_sample_delta: i64,
    frame_id: i64,
    counts: ComparisonCounts,
    percent_delta: f64,
}

impl DiffCandidate {
    fn compare_priority(&self, other: &Self) -> std::cmp::Ordering {
        other
            .abs_percent_delta
            .total_cmp(&self.abs_percent_delta)
            .then_with(|| other.abs_sample_delta.cmp(&self.abs_sample_delta))
            .then_with(|| self.frame_id.cmp(&other.frame_id))
    }
}

use self::rows::{
    count_samples, cumulative_counts_by_frame, edge_rows, frame_info_json, frame_infos_json,
    query_threads, stack_rows, top_rows, EdgeDirection, ThreadSummary,
};
use crate::index::{ensure_index, open_index_and_report, open_index_for_query};
use crate::json::{
    collect_handles, frame_handle, percent, range_json, scope_json, sql_value_to_json,
};
use crate::types::{FrameId, QueryScope, StackFilter, ThreadScope, TimeRange, TopSort};

pub fn manifest(profile: Option<&Path>) -> Result<serde_json::Value> {
    let index = if let Some(profile) = profile {
        let report = ensure_index(profile)?;
        Some(json!({
            "profile": report.profile,
            "index": report.index,
            "rebuilt": report.state.was_rebuilt(),
            "samples": report.samples,
            "runs": report.runs,
            "unique_stacks": report.unique_stacks,
            "frames": report.frames
        }))
    } else {
        None
    };

    Ok(json!({
        "summary": "LLM-oriented Chronon profile query surface. Commands are bounded and return handles for follow-up queries.",
        "index": index,
        "time_semantics": {
            "axis": "relative microseconds from profile start",
            "range": "half-open: from <= sample.rel_us < to",
            "syntax": ["123us", "10ms", "1.5s", "2s..4s"]
        },
        "frame_semantics": {
            "order": "root_to_leaf",
            "self_frame": "leaf/final frame in a stack",
            "cumulative_frame": "frame appears anywhere in a unique stack"
        },
        "commands": [
            "index <profile>",
            "summary <profile>",
            "top <profile> --sort self-time|cumulative --from 1s --to 2s --process <pid> --thread <tid> --limit 20",
            "callers <profile> --frame f123 --from 1s --to 2s",
            "callees <profile> --frame f123 --from 1s --to 2s",
            "stacks <profile> --contains f123 --limit 10",
            "stacks <profile> --stack s456 --limit 1",
            "timeline <profile> --bucket 100ms",
            "windows <profile> --bucket 10s --sort self-time|cumulative --top 3",
            "diff <profile> --a 0s..5s --b 5s..10s",
            "sql <profile> '<SELECT ...>' --max-rows 50 --max-bytes 20000"
        ],
        "response_contract": {
            "rows": "bounded result rows",
            "handles": "stable ids such as f123 and s456 for follow-up queries",
            "next_actions": "suggested bounded commands",
            "truncated": "true when output caps apply"
        }
    }))
}

pub fn summary(profile: &Path, budget_bytes: usize) -> Result<serde_json::Value> {
    let opened = open_index_and_report(profile)?;
    let conn = opened.connection;
    let report = opened.report;
    let meta = opened.meta;
    let ThreadSummary {
        rows: mut threads,
        total: total_thread_streams,
        first_rel_us,
        last_rel_us,
    } = query_threads(&conn, 21)?;
    let threads_truncated = truncate_rows(&mut threads, 20);
    let total_samples = report.samples;
    let runs = report.runs;
    let scope = QueryScope::default();
    let mut top_self = top_rows(&conn, TopSort::SelfTime, &scope, total_samples, 9)?;
    let mut top_cumulative = top_rows(&conn, TopSort::Cumulative, &scope, total_samples, 9)?;
    let top_self_truncated = truncate_rows(&mut top_self, 8);
    let top_cumulative_truncated = truncate_rows(&mut top_cumulative, 8);

    Ok(json!({
        "summary": format!(
            "Profile has {total_samples} samples across {} indexed thread/process streams.",
            total_thread_streams
        ),
        "profile": profile.display().to_string(),
        "index": {
            "path": report.index,
            "rebuilt": report.state.was_rebuilt(),
            "stale_reason": report.state.stale_reason()
        },
        "time": {
            "start_timestamp_us": meta.start_timestamp_us,
            "first_rel_us": first_rel_us,
            "last_rel_us": last_rel_us,
            "sample_interval_us": meta.sample_interval_us
        },
        "counts": {
            "samples": total_samples,
            "runs": runs,
            "unique_stacks": report.unique_stacks,
            "frames": report.frames,
            "declared_samples": meta.declared_samples
        },
        "threads": threads,
        "top_self": top_self,
        "top_cumulative": top_cumulative,
        "handles": {
            "frames": collect_handles('f', &[&top_self, &top_cumulative]),
        },
        "next_actions": [
            "chronon-query top <profile> --sort cumulative --from <time> --to <time> --limit 20",
            "chronon-query callers <profile> --frame f<ID> --limit 20",
            "chronon-query stacks <profile> --contains f<ID> --limit 10"
        ],
        "budget": {
            "max_bytes": budget_bytes
        },
        "truncated": threads_truncated || top_self_truncated || top_cumulative_truncated
    }))
}

pub fn top(
    profile: &Path,
    sort: TopSort,
    scope: &QueryScope,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    let limit = limit.get();
    let conn = open_index_for_query(profile)?;
    let total_samples_in_scope = count_samples(&conn, scope)?;
    let mut rows = top_rows(
        &conn,
        sort,
        scope,
        total_samples_in_scope,
        limit.saturating_add(1),
    )?;
    let truncated = truncate_rows(&mut rows, limit);
    Ok(json!({
        "summary": format!("Top {} frames for selected scope.", sort.as_str()),
        "scope": scope_json(scope),
        "total_samples_in_scope": total_samples_in_scope,
        "rows": rows,
        "handles": {
            "frames": collect_handles('f', &[&rows])
        },
        "next_actions": [
            "chronon-query callers <profile> --frame f<ID> --limit 20",
            "chronon-query callees <profile> --frame f<ID> --limit 20",
            "chronon-query stacks <profile> --contains f<ID> --limit 10"
        ],
        "truncated": truncated
    }))
}

pub fn callers(
    profile: &Path,
    frame_id: FrameId,
    scope: &QueryScope,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    edge_query(profile, frame_id, scope, limit, EdgeDirection::Callers)
}

pub fn callees(
    profile: &Path,
    frame_id: FrameId,
    scope: &QueryScope,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    edge_query(profile, frame_id, scope, limit, EdgeDirection::Callees)
}

fn edge_query(
    profile: &Path,
    frame_id: FrameId,
    scope: &QueryScope,
    limit: NonZeroUsize,
    direction: EdgeDirection,
) -> Result<serde_json::Value> {
    let limit = limit.get();
    let conn = open_index_for_query(profile)?;
    let target = frame_info_json(&conn, frame_id.get())?;
    let mut rows = edge_rows(
        &conn,
        frame_id.get(),
        direction,
        scope,
        limit.saturating_add(1),
    )?;
    let truncated = truncate_rows(&mut rows, limit);
    let (relation, sort) = match direction {
        EdgeDirection::Callers => ("callers", "cumulative"),
        EdgeDirection::Callees => ("callees", "self-time"),
    };
    Ok(json!({
        "summary": format!("Immediate {relation} of {frame_id}."),
        "scope": scope_json(scope),
        "target": target,
        "rows": rows,
        "handles": {
            "frames": collect_handles('f', &[&rows])
        },
        "next_actions": [
            format!("chronon-query top <profile> --sort {sort} --from <time> --to <time>"),
            "chronon-query stacks <profile> --contains f<ID> --limit 10"
        ],
        "truncated": truncated
    }))
}

pub fn stacks(
    profile: &Path,
    filter: Option<StackFilter>,
    scope: &QueryScope,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    let limit = limit.get();
    let conn = open_index_for_query(profile)?;
    let mut rows = stack_rows(&conn, filter, scope, limit.saturating_add(1))?;
    let truncated = truncate_rows(&mut rows, limit);
    let (contains, stack) = match filter {
        Some(StackFilter::Contains(frame_id)) => (Some(frame_handle(frame_id.get())), None),
        Some(StackFilter::Stack(stack_id)) => (None, Some(stack_id.to_string())),
        None => (None, None),
    };
    Ok(json!({
        "summary": "Representative stacks for selected scope.",
        "scope": scope_json(scope),
        "contains": contains,
        "stack_id": stack,
        "rows": rows,
        "handles": {
            "stacks": collect_handles('s', &[&rows]),
            "frames": collect_handles('f', &[&rows])
        },
        "next_actions": [
            "chronon-query stacks <profile> --stack s<ID> --limit 1",
            "chronon-query callers <profile> --frame f<ID> --limit 20",
            "chronon-query callees <profile> --frame f<ID> --limit 20"
        ],
        "truncated": truncated
    }))
}

pub fn diff(
    profile: &Path,
    a: &TimeRange,
    b: &TimeRange,
    thread: Option<ThreadScope>,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    let limit = limit.get();
    let conn = open_index_for_query(profile)?;
    let a_scope = QueryScope::new(Some(a.from_us()), Some(a.to_us()), thread)?;
    let b_scope = QueryScope::new(Some(b.from_us()), Some(b.to_us()), thread)?;
    let total_a = count_samples(&conn, &a_scope)?;
    let total_b = count_samples(&conn, &b_scope)?;
    let a_counts = cumulative_counts_by_frame(&conn, &a_scope)?;
    let b_counts = cumulative_counts_by_frame(&conn, &b_scope)?;
    let mut counts: FxHashMap<i64, ComparisonCounts> = a_counts
        .into_iter()
        .map(|(frame_id, samples)| {
            (
                frame_id,
                ComparisonCounts {
                    a_samples: samples,
                    b_samples: 0,
                },
            )
        })
        .collect();
    for (frame_id, samples) in b_counts {
        counts.entry(frame_id).or_default().b_samples = samples;
    }

    let mut rows = Vec::new();
    for (frame_id, counts) in counts {
        let delta = counts.b_samples - counts.a_samples;
        if delta == 0 && total_a == total_b {
            continue;
        }
        let percent_delta = percent(counts.b_samples, total_b) - percent(counts.a_samples, total_a);
        rows.push(DiffCandidate {
            abs_percent_delta: percent_delta.abs(),
            abs_sample_delta: delta.abs(),
            frame_id,
            counts,
            percent_delta,
        });
    }
    let compare = DiffCandidate::compare_priority;
    let truncated = rows.len() > limit;
    if truncated {
        rows.select_nth_unstable_by(limit, compare);
        rows.truncate(limit);
    }
    rows.sort_by(compare);
    let frame_ids: Vec<_> = rows.iter().map(|row| row.frame_id).collect();
    let mut frames = frame_infos_json(&conn, &frame_ids)?;
    let rows: Vec<_> = rows
        .into_iter()
        .map(|candidate| {
            let frame = frames.remove(&candidate.frame_id).ok_or_else(|| {
                anyhow::anyhow!("unknown frame {}", frame_handle(candidate.frame_id))
            })?;
            Ok(json!({
                "frame": frame,
                "a_samples": candidate.counts.a_samples,
                "b_samples": candidate.counts.b_samples,
                "delta_samples": candidate.counts.b_samples - candidate.counts.a_samples,
                "a_percent": percent(candidate.counts.a_samples, total_a),
                "b_percent": percent(candidate.counts.b_samples, total_b),
                "delta_percent_points": candidate.percent_delta
            }))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(json!({
        "summary": "Cumulative frame-count diff between two time ranges.",
        "a": range_json(a),
        "b": range_json(b),
        "thread_id": thread.map(|scope| scope.thread_id().as_u64()),
        "process_id": thread.and_then(ThreadScope::process_id).map(|id| id.as_u32()),
        "a_total_samples": total_a,
        "b_total_samples": total_b,
        "rows": rows,
        "handles": {
            "frames": collect_handles('f', &[&rows])
        },
        "next_actions": [
            "chronon-query stacks <profile> --contains f<ID> --from <time> --to <time> --limit 10",
            "chronon-query callers <profile> --frame f<ID> --from <time> --to <time>"
        ],
        "truncated": truncated
    }))
}

fn truncate_rows(rows: &mut Vec<serde_json::Value>, limit: usize) -> bool {
    let truncated = rows.len() > limit;
    rows.truncate(limit);
    truncated
}

pub fn sql_query(
    profile: &Path,
    sql: &str,
    max_rows: NonZeroUsize,
    max_bytes: NonZeroUsize,
) -> Result<serde_json::Value> {
    let max_rows = max_rows.get();
    let max_bytes = max_bytes.get();
    let trimmed = sql.trim_start();
    let starts_with = |prefix: &str| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
    };
    if !(starts_with("select ") || starts_with("with ")) {
        bail!("only read-only SELECT/WITH queries are allowed");
    }
    let conn = open_index_for_query(profile)?;
    let mut stmt = conn.prepare(trimmed)?;
    let column_names: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    let mut rows_cursor = stmt.query([])?;
    let mut rows = Vec::new();
    let mut rows_bytes = 2_usize;
    let mut row_buffer = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows_cursor.next()? {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut out = Map::new();
        for (idx, name) in column_names.iter().enumerate() {
            out.insert(name.clone(), sql_value_to_json(row.get_ref(idx)?));
        }
        let value = serde_json::Value::Object(out);
        let separator_bytes = usize::from(!rows.is_empty());
        serde_json::to_writer(&mut row_buffer, &value)?;
        let value_bytes = row_buffer.len();
        row_buffer.clear();
        if rows_bytes
            .saturating_add(separator_bytes)
            .saturating_add(value_bytes)
            > max_bytes
        {
            truncated = true;
            break;
        }
        rows_bytes += separator_bytes + value_bytes;
        rows.push(value);
    }
    Ok(json!({
        "summary": "Read-only SQL result from Chronon query index.",
        "rows": rows,
        "truncated": truncated,
        "budget": {
            "max_rows": max_rows,
            "max_bytes": max_bytes
        },
        "next_actions": [
            "chronon-query manifest <profile>",
            "chronon-query top <profile> --sort cumulative --limit 20"
        ]
    }))
}
