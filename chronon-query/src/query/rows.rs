use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use rustc_hash::FxHashMap;
use serde_json::json;

use crate::db::{meta_i64, FRAME_BUCKET_US};
use crate::json::{frame_handle, percent, stack_handle};
use crate::types::{
    u64_to_i64, usize_to_i64, BucketWidth, QueryBounds, QueryScope, SqlScope, StackFilter, TopSort,
};

const SQLITE_SAFE_VARIABLE_COUNT: usize = 900;
const STACK_PREVIEW_END_FRAMES: usize = 24;

pub(crate) struct ThreadSummary {
    pub(crate) rows: Vec<serde_json::Value>,
    pub(crate) total: i64,
    pub(crate) first_rel_us: Option<i64>,
    pub(crate) last_rel_us: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeDirection {
    Callers,
    Callees,
}

impl EdgeDirection {
    fn run_columns(self) -> (&'static str, &'static str) {
        match self {
            Self::Callers => ("e.parent_frame_id", "e.child_frame_id = ?1"),
            Self::Callees => ("e.child_frame_id", "e.parent_frame_id = ?1"),
        }
    }

    fn bucket_columns(self) -> (&'static str, &'static str) {
        match self {
            Self::Callers => ("eb.parent_frame_id", "eb.child_frame_id"),
            Self::Callees => ("eb.child_frame_id", "eb.parent_frame_id"),
        }
    }
}

pub(crate) fn query_threads(conn: &Connection, limit: usize) -> Result<ThreadSummary> {
    let mut stmt = conn.prepare(
        "SELECT thread_id, process_id, sample_count, first_rel_us, last_rel_us,
                COUNT(*) OVER (), MIN(first_rel_us) OVER (), MAX(last_rel_us) OVER ()
         FROM thread
         ORDER BY sample_count DESC
         LIMIT ?1",
    )?;
    let mut total = 0;
    let mut first_rel_us = None;
    let mut last_rel_us = None;
    let rows = stmt
        .query_map(params![usize_to_i64(limit, "limit")?], |row| {
            total = row.get(5)?;
            first_rel_us = row.get(6)?;
            last_rel_us = row.get(7)?;
            Ok(json!({
                "thread_id": row.get::<_, i64>(0)?,
                "process_id": row.get::<_, i64>(1)?,
                "samples": row.get::<_, i64>(2)?,
                "first_rel_us": row.get::<_, i64>(3)?,
                "last_rel_us": row.get::<_, i64>(4)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ThreadSummary {
        rows,
        total,
        first_rel_us,
        last_rel_us,
    })
}

pub(crate) fn top_rows(
    conn: &Connection,
    sort: TopSort,
    scope: &QueryScope,
    total: i64,
    limit: usize,
) -> Result<Vec<serde_json::Value>> {
    if can_use_frame_buckets(scope) {
        return top_rows_from_buckets(conn, sort, scope, total, limit);
    }

    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let overlap = if scope.from_us().is_none() && scope.to_us().is_none() {
        "r.sample_count"
    } else {
        "run_overlap_count(r.start_rel_us, r.sample_count, r.interval_us, ?1, ?2)"
    };
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?1");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?2");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?3");
    let process_filter = process.map_or("AND ?5 IS ?5", |_| "AND r.process_id = ?5");
    let (frame_expr, join_sql) = match sort {
        TopSort::SelfTime => (
            "st.leaf_frame_id",
            "JOIN stack st ON st.stack_id = sr.stack_id",
        ),
        TopSort::Cumulative => (
            "sc.frame_id",
            "JOIN stack_contains_frame sc ON sc.stack_id = sr.stack_id",
        ),
    };
    let sql = format!(
        "WITH scoped_runs AS MATERIALIZED (
            SELECT r.stack_id, {overlap} AS samples
            FROM sample_run r
            WHERE 1 = 1
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
         ),
         counts AS (
            SELECT {frame_expr} AS frame_id, SUM(sr.samples) AS samples
            FROM scoped_runs sr
            {join_sql}
            WHERE sr.samples > 0
            GROUP BY frame_id
            ORDER BY samples DESC, frame_id ASC
            LIMIT ?4
         )
         SELECT counts.frame_id, f.kind, f.file, f.function, f.line, f.label, counts.samples
         FROM counts
         JOIN frame f ON f.frame_id = counts.frame_id
         ORDER BY counts.samples DESC, counts.frame_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rank = 0_i64;
    let rows = stmt
        .query_map(
            params![from, to, thread, usize_to_i64(limit, "limit")?, process],
            |row| {
                rank += 1;
                top_frame_row(row, rank, total)
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn top_rows_from_buckets(
    conn: &Connection,
    sort: TopSort,
    scope: &QueryScope,
    total: i64,
    limit: usize,
) -> Result<Vec<serde_json::Value>> {
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let from_filter = from.map_or("", |_| "AND bf.bucket_start_us >= ?3");
    let to_filter = to.map_or("", |_| "AND bf.bucket_start_us < ?4");
    let thread_filter = thread.map_or("", |_| "AND bf.thread_id = ?5");
    let process_filter = process.map_or("AND ?7 IS ?7", |_| "AND bf.process_id = ?7");
    let mut stmt = conn.prepare(&format!(
        "WITH counts AS (
            SELECT bf.frame_id, SUM(bf.samples) AS samples
            FROM frame_bucket bf
            WHERE bf.bucket_us = ?1
              AND bf.kind = ?2
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
            GROUP BY bf.frame_id
            ORDER BY samples DESC, bf.frame_id ASC
            LIMIT ?6
         )
         SELECT counts.frame_id, f.kind, f.file, f.function, f.line, f.label, counts.samples
         FROM counts
         JOIN frame f ON f.frame_id = counts.frame_id
         ORDER BY counts.samples DESC, counts.frame_id ASC"
    ))?;
    let mut rank = 0_i64;
    let rows = stmt
        .query_map(
            params![
                u64_to_i64(FRAME_BUCKET_US, "bucket_us")?,
                sort.as_str(),
                from,
                to,
                thread,
                usize_to_i64(limit, "limit")?,
                process
            ],
            |row| {
                rank += 1;
                top_frame_row(row, rank, total)
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn edge_rows(
    conn: &Connection,
    frame_id: i64,
    direction: EdgeDirection,
    scope: &QueryScope,
    limit: usize,
) -> Result<Vec<serde_json::Value>> {
    let total = count_samples(conn, scope)?;
    let target_total = count_frame_samples(conn, frame_id, scope)?;
    if can_use_frame_buckets(scope) {
        return edge_rows_from_buckets(
            conn,
            frame_id,
            direction,
            scope,
            total,
            target_total,
            limit,
        );
    }
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let overlap = if scope.from_us().is_none() && scope.to_us().is_none() {
        "r.sample_count"
    } else {
        "run_overlap_count(r.start_rel_us, r.sample_count, r.interval_us, ?2, ?3)"
    };
    let (select_frame, predicate) = direction.run_columns();
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?2");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?3");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?4");
    let process_filter = process.map_or("AND ?6 IS ?6", |_| "AND r.process_id = ?6");
    let sql = format!(
        "WITH counts AS (
            SELECT {select_frame} AS frame_id, SUM({overlap}) AS samples
            FROM stack_edge e
            JOIN sample_run r ON r.stack_id = e.stack_id
            WHERE {predicate}
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
            GROUP BY frame_id
            HAVING samples > 0
            ORDER BY samples DESC, frame_id ASC
            LIMIT ?5
         )
         SELECT counts.frame_id, f.kind, f.file, f.function, f.line, f.label, counts.samples
         FROM counts
         JOIN frame f ON f.frame_id = counts.frame_id
         ORDER BY counts.samples DESC, counts.frame_id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(
            params![
                frame_id,
                from,
                to,
                thread,
                usize_to_i64(limit, "limit")?,
                process
            ],
            |row| edge_frame_row(row, total, target_total),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn edge_rows_from_buckets(
    conn: &Connection,
    frame_id: i64,
    direction: EdgeDirection,
    scope: &QueryScope,
    total: i64,
    target_total: i64,
    limit: usize,
) -> Result<Vec<serde_json::Value>> {
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let (select_frame, target_column) = direction.bucket_columns();
    let from_filter = from.map_or("", |_| "AND eb.bucket_start_us >= ?3");
    let to_filter = to.map_or("", |_| "AND eb.bucket_start_us < ?4");
    let thread_filter = thread.map_or("", |_| "AND eb.thread_id = ?5");
    let process_filter = process.map_or("AND ?7 IS ?7", |_| "AND eb.process_id = ?7");
    let mut stmt = conn.prepare(&format!(
        "WITH counts AS (
            SELECT {select_frame} AS frame_id, SUM(eb.samples) AS samples
            FROM edge_bucket eb
            WHERE eb.bucket_us = ?1
              AND {target_column} = ?2
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
            GROUP BY frame_id
            ORDER BY samples DESC, frame_id ASC
            LIMIT ?6
         )
         SELECT counts.frame_id, f.kind, f.file, f.function, f.line, f.label, counts.samples
         FROM counts
         JOIN frame f ON f.frame_id = counts.frame_id
         ORDER BY counts.samples DESC, counts.frame_id ASC"
    ))?;
    let rows = stmt
        .query_map(
            params![
                u64_to_i64(FRAME_BUCKET_US, "bucket_us")?,
                frame_id,
                from,
                to,
                thread,
                usize_to_i64(limit, "limit")?,
                process
            ],
            |row| edge_frame_row(row, total, target_total),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn top_frame_row(
    row: &rusqlite::Row<'_>,
    rank: i64,
    total: i64,
) -> rusqlite::Result<serde_json::Value> {
    let samples = row.get(6)?;
    Ok(json!({
        "rank": rank,
        "frame": frame_json(row, 0)?,
        "samples": samples,
        "percent": percent(samples, total)
    }))
}

fn edge_frame_row(
    row: &rusqlite::Row<'_>,
    total: i64,
    target_total: i64,
) -> rusqlite::Result<serde_json::Value> {
    let samples = row.get(6)?;
    let percent_of_scope = percent(samples, total);
    Ok(json!({
        "frame": frame_json(row, 0)?,
        "samples": samples,
        "percent": percent_of_scope,
        "percent_of_scope": percent_of_scope,
        "percent_of_target": percent(samples, target_total)
    }))
}

#[derive(Debug)]
struct StackSummaryRow {
    stack_id: i64,
    depth: i64,
    root_frame_id: Option<i64>,
    leaf_frame_id: Option<i64>,
    samples: i64,
    first_rel_us: i64,
    last_rel_us: i64,
}

pub(crate) fn stack_rows(
    conn: &Connection,
    filter: Option<StackFilter>,
    scope: &QueryScope,
    limit: usize,
) -> Result<Vec<serde_json::Value>> {
    let total = count_samples(conn, scope)?;
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let overlap = if scope.from_us().is_none() && scope.to_us().is_none() {
        "r.sample_count"
    } else {
        "run_overlap_count(r.start_rel_us, r.sample_count, r.interval_us, ?1, ?2)"
    };
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?1");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?2");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?3");
    let process_filter = process.map_or("AND ?6 IS ?6", |_| "AND r.process_id = ?6");
    let (stack_join, stack_filter, filter_id, preview_frame_id) = match filter {
        Some(StackFilter::Contains(frame_id)) => (
            "JOIN stack_contains_frame selected_stack
               ON selected_stack.stack_id = r.stack_id
              AND selected_stack.frame_id = ?4",
            "",
            Some(frame_id.get()),
            Some(frame_id.get()),
        ),
        Some(StackFilter::Stack(stack_id)) => {
            ("", "AND r.stack_id = ?4", Some(stack_id.get()), None)
        }
        None => ("", "AND ?4 IS ?4", None, None),
    };
    let mut stmt = conn.prepare(&format!(
        "WITH scoped_runs AS MATERIALIZED (
            SELECT r.stack_id,
                   {overlap} AS samples,
                CASE
                    WHEN ?1 IS NULL THEN r.start_rel_us
                    ELSE r.start_rel_us + run_overlap_count(
                        r.start_rel_us, r.sample_count, r.interval_us, NULL, ?1
                    ) * r.interval_us
                END AS first_rel_us,
                CASE
                    WHEN ?2 IS NULL THEN r.last_rel_us
                    ELSE r.start_rel_us + (run_overlap_count(
                        r.start_rel_us, r.sample_count, r.interval_us, NULL, ?2
                    ) - 1) * r.interval_us
                END AS last_rel_us
            FROM sample_run r
            {stack_join}
            WHERE 1 = 1
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
              {stack_filter}
         )
         SELECT sr.stack_id, st.depth, st.root_frame_id, st.leaf_frame_id,
                SUM(sr.samples) AS samples,
                MIN(sr.first_rel_us), MAX(sr.last_rel_us)
         FROM scoped_runs sr
         JOIN stack st ON st.stack_id = sr.stack_id
         WHERE sr.samples > 0
         GROUP BY sr.stack_id
         ORDER BY samples DESC, sr.stack_id ASC
         LIMIT ?5"
    ))?;
    let rows = stmt
        .query_map(
            params![
                from,
                to,
                thread,
                filter_id,
                usize_to_i64(limit, "limit")?,
                process
            ],
            |row| {
                Ok(StackSummaryRow {
                    stack_id: row.get(0)?,
                    depth: row.get(1)?,
                    root_frame_id: row.get(2)?,
                    leaf_frame_id: row.get(3)?,
                    samples: row.get(4)?,
                    first_rel_us: row.get(5)?,
                    last_rel_us: row.get(6)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let stack_ids: Vec<_> = rows.iter().map(|row| row.stack_id).collect();
    let mut previews = stack_frame_previews(conn, &stack_ids, preview_frame_id)?;
    rows.into_iter()
        .map(|row| -> Result<_> {
            let frames = previews.remove(&row.stack_id).unwrap_or_default();
            if frames.is_empty() && row.depth > 0 {
                anyhow::bail!("index is missing frames for stack {}", row.stack_id);
            }
            let frames_truncated =
                usize::try_from(row.depth).map_or(true, |depth| frames.len() < depth);
            Ok(json!({
                "stack": {
                    "id": stack_handle(row.stack_id),
                    "depth": row.depth,
                    "root": row.root_frame_id.map(frame_handle),
                    "leaf": row.leaf_frame_id.map(frame_handle)
                },
                "samples": row.samples,
                "percent": percent(row.samples, total),
                "first_rel_us": row.first_rel_us,
                "last_rel_us": row.last_rel_us,
                "frames": frames,
                "frames_truncated": frames_truncated
            }))
        })
        .collect()
}

pub(crate) fn cumulative_counts_by_frame(
    conn: &Connection,
    scope: &QueryScope,
) -> Result<FxHashMap<i64, i64>> {
    if can_use_frame_buckets(scope) {
        let SqlScope {
            from_us: from,
            to_us: to,
            thread_id: thread,
            process_id: process,
        } = scope.sql_bounds()?;
        let from_filter = from.map_or("", |_| "AND bucket_start_us >= ?2");
        let to_filter = to.map_or("", |_| "AND bucket_start_us < ?3");
        let thread_filter = thread.map_or("", |_| "AND thread_id = ?4");
        let process_filter = process.map_or("", |_| "AND process_id = ?5");
        let mut stmt = conn.prepare(&format!(
            "SELECT frame_id, SUM(samples)
             FROM frame_bucket
             WHERE bucket_us = ?1
               AND kind = 'cumulative'
               {from_filter}
               {to_filter}
               {thread_filter}
               {process_filter}
               AND ?5 IS ?5
             GROUP BY frame_id"
        ))?;
        let mut rows = stmt.query(params![
            u64_to_i64(FRAME_BUCKET_US, "bucket_us")?,
            from,
            to,
            thread,
            process
        ])?;
        let mut out = FxHashMap::default();
        while let Some(row) = rows.next()? {
            out.insert(row.get(0)?, row.get(1)?);
        }
        return Ok(out);
    }

    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let overlap = "run_overlap_count(r.start_rel_us, r.sample_count, r.interval_us, ?1, ?2)";
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?1");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?2");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?3");
    let process_filter = process.map_or("", |_| "AND r.process_id = ?4");
    let mut stmt = conn.prepare(&format!(
        "WITH scoped_runs AS MATERIALIZED (
            SELECT r.stack_id, {overlap} AS samples
            FROM sample_run r
            WHERE 1 = 1
              {from_filter}
              {to_filter}
              {thread_filter}
              {process_filter}
              AND ?4 IS ?4
         )
         SELECT sc.frame_id, SUM(sr.samples) AS samples
         FROM scoped_runs sr
         JOIN stack_contains_frame sc ON sc.stack_id = sr.stack_id
         WHERE sr.samples > 0
         GROUP BY sc.frame_id"
    ))?;
    let mut rows = stmt.query(params![from, to, thread, process])?;
    let mut out = FxHashMap::default();
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, row.get(1)?);
    }
    Ok(out)
}

fn count_frame_samples(conn: &Connection, frame_id: i64, scope: &QueryScope) -> Result<i64> {
    if can_use_frame_buckets(scope) {
        let SqlScope {
            from_us: from,
            to_us: to,
            thread_id: thread,
            process_id: process,
        } = scope.sql_bounds()?;
        let from_filter = from.map_or("", |_| "AND bucket_start_us >= ?3");
        let to_filter = to.map_or("", |_| "AND bucket_start_us < ?4");
        let thread_filter = thread.map_or("", |_| "AND thread_id = ?5");
        let process_filter = process.map_or("", |_| "AND process_id = ?6");
        return Ok(conn.query_row(
            &format!(
                "SELECT COALESCE(SUM(samples), 0)
             FROM frame_bucket
             WHERE bucket_us = ?1
               AND kind = 'cumulative'
               AND frame_id = ?2
               {from_filter}
               {to_filter}
               {thread_filter}
               {process_filter}
               AND ?6 IS ?6"
            ),
            params![
                u64_to_i64(FRAME_BUCKET_US, "bucket_us")?,
                frame_id,
                from,
                to,
                thread,
                process
            ],
            |row| row.get(0),
        )?);
    }

    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?2");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?3");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?4");
    let process_filter = process.map_or("", |_| "AND r.process_id = ?5");
    let overlap = if scope.from_us().is_none() && scope.to_us().is_none() {
        "r.sample_count"
    } else {
        "run_overlap_count(r.start_rel_us, r.sample_count, r.interval_us, ?2, ?3)"
    };
    Ok(conn.query_row(
        &format!(
            "SELECT COALESCE(SUM({overlap}), 0)
         FROM stack_contains_frame sc
         JOIN sample_run r ON r.stack_id = sc.stack_id
         WHERE sc.frame_id = ?1
           {from_filter}
           {to_filter}
           {thread_filter}
           {process_filter}
           AND ?5 IS ?5"
        ),
        params![frame_id, from, to, thread, process],
        |row| row.get(0),
    )?)
}

pub(crate) fn count_samples(conn: &Connection, scope: &QueryScope) -> Result<i64> {
    if scope.from_us().is_none() && scope.to_us().is_none() {
        return match (scope.thread_id(), scope.process_id()) {
            (Some(thread_id), process_id) => Ok(conn.query_row(
                "SELECT COALESCE(SUM(sample_count), 0)
                 FROM thread
                 WHERE thread_id = ?1
                   AND (?2 IS NULL OR process_id = ?2)",
                params![
                    u64_to_i64(thread_id.as_u64(), "thread_id")?,
                    process_id.map(|id| i64::from(id.as_u32()))
                ],
                |row| row.get(0),
            )?),
            (None, None) => meta_i64(conn, "logical_sample_count")?
                .context("index is missing required metadata \"logical_sample_count\""),
            (None, Some(_)) => unreachable!("QueryScope requires a thread with a process"),
        };
    }
    if can_use_frame_buckets(scope) {
        return count_samples_from_buckets(conn, scope);
    }

    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let from_filter = from.map_or("", |_| "AND r.last_rel_us >= ?1");
    let to_filter = to.map_or("", |_| "AND r.start_rel_us < ?2");
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?3");
    let process_filter = process.map_or("", |_| "AND r.process_id = ?4");
    Ok(conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(run_overlap_count(start_rel_us, sample_count, interval_us, ?1, ?2)), 0)
         FROM sample_run r
         WHERE 1 = 1
           {from_filter}
           {to_filter}
           {thread_filter}
           {process_filter}
           AND ?4 IS ?4"
        ),
        params![from, to, thread, process],
        |row| row.get(0),
    )?)
}

fn count_samples_from_buckets(conn: &Connection, scope: &QueryScope) -> Result<i64> {
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let from_filter = from.map_or("", |_| "AND bucket_start_us >= ?2");
    let to_filter = to.map_or("", |_| "AND bucket_start_us < ?3");
    let thread_filter = thread.map_or("", |_| "AND thread_id = ?4");
    let process_filter = process.map_or("", |_| "AND process_id = ?5");
    Ok(conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(samples), 0)
         FROM sample_bucket
         WHERE bucket_us = ?1
           {from_filter}
           {to_filter}
           {thread_filter}
           {process_filter}
           AND ?5 IS ?5"
        ),
        params![
            u64_to_i64(FRAME_BUCKET_US, "bucket_us")?,
            from,
            to,
            thread,
            process
        ],
        |row| row.get(0),
    )?)
}

fn can_use_frame_buckets(scope: &QueryScope) -> bool {
    [scope.from_us(), scope.to_us()]
        .into_iter()
        .flatten()
        .all(|value| value % FRAME_BUCKET_US == 0)
}

pub(crate) fn can_use_frame_bucket_windows(scope: &QueryScope, bucket: BucketWidth) -> bool {
    bucket.get() >= FRAME_BUCKET_US
        && bucket.get().is_multiple_of(FRAME_BUCKET_US)
        && can_use_frame_buckets(scope)
}

pub(crate) fn time_bounds(conn: &Connection, scope: &QueryScope) -> Result<QueryBounds> {
    let SqlScope {
        thread_id: thread,
        process_id: process,
        ..
    } = scope.sql_bounds()?;
    if let (Some(from_us), Some(to_us)) = (scope.from_us(), scope.to_us()) {
        return Ok(QueryBounds {
            from_us: u64_to_i64(from_us, "from_us")?,
            to_us: u64_to_i64(to_us, "to_us")?,
        });
    }

    let (indexed_from, indexed_to): (Option<i64>, Option<i64>) = match (thread, process) {
        (Some(thread), process) => conn.query_row(
            "SELECT MIN(first_rel_us), MAX(end_rel_us)
             FROM thread
             WHERE thread_id = ?1
               AND (?2 IS NULL OR process_id = ?2)",
            params![thread, process],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?,
        (None, None) => conn.query_row(
            "SELECT MIN(first_rel_us), MAX(end_rel_us)
             FROM thread",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?,
        (None, Some(_)) => unreachable!("QueryScope requires a thread with a process"),
    };
    let from_us = scope
        .from_us()
        .map(|value| u64_to_i64(value, "from_us"))
        .transpose()?
        .or(indexed_from)
        .unwrap_or(0);
    let to_us = scope
        .to_us()
        .map(|value| u64_to_i64(value, "to_us"))
        .transpose()?
        .or(indexed_to)
        .unwrap_or(from_us);
    Ok(QueryBounds { from_us, to_us })
}

pub(crate) fn frame_info_json(conn: &Connection, frame_id: i64) -> Result<serde_json::Value> {
    conn.query_row(
        "SELECT frame_id, kind, file, function, line, label FROM frame WHERE frame_id = ?1",
        params![frame_id],
        |row| frame_json(row, 0),
    )
    .with_context(|| format!("unknown frame {}", frame_handle(frame_id)))
}

pub(crate) fn frame_infos_json(
    conn: &Connection,
    frame_ids: &[i64],
) -> Result<FxHashMap<i64, serde_json::Value>> {
    let mut frames = FxHashMap::default();
    for chunk in frame_ids.chunks(SQLITE_SAFE_VARIABLE_COUNT) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT frame_id, kind, file, function, line, label
             FROM frame
             WHERE frame_id IN ({placeholders})"
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let frame_id = row.get(0)?;
            frames.insert(frame_id, frame_json(row, 0)?);
        }
    }
    Ok(frames)
}

/// Reads the six `frame_id, kind, file, function, line, label` columns starting at
/// `first_col`; every caller selects them in that order.
pub(crate) fn frame_json(
    row: &rusqlite::Row<'_>,
    first_col: usize,
) -> rusqlite::Result<serde_json::Value> {
    Ok(json!({
        "id": frame_handle(row.get::<_, i64>(first_col)?),
        "kind": row.get::<_, String>(first_col + 1)?,
        "file": row.get::<_, String>(first_col + 2)?,
        "function": row.get::<_, String>(first_col + 3)?,
        "line": row.get::<_, i64>(first_col + 4)?,
        "label": row.get::<_, String>(first_col + 5)?
    }))
}

fn stack_frame_previews(
    conn: &Connection,
    stack_ids: &[i64],
    relevant_frame_id: Option<i64>,
) -> Result<FxHashMap<i64, Vec<serde_json::Value>>> {
    let mut previews: FxHashMap<i64, Vec<serde_json::Value>> = FxHashMap::default();
    let root_depth = STACK_PREVIEW_END_FRAMES / 2;
    let leaf_depth = STACK_PREVIEW_END_FRAMES - root_depth;
    let parameter_count = 2 + usize::from(relevant_frame_id.is_some());
    for chunk in stack_ids.chunks(SQLITE_SAFE_VARIABLE_COUNT - parameter_count) {
        let placeholders = std::iter::repeat_n("(?)", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let relevant_branch = relevant_frame_id.map_or("", |_| {
            "UNION
             SELECT sf.stack_id, MIN(sf.depth_from_root), sf.frame_id
             FROM selected
             JOIN stack_frame sf ON sf.stack_id = selected.stack_id
             WHERE sf.frame_id = ?
             GROUP BY sf.stack_id, sf.frame_id"
        });
        let mut stmt = conn.prepare(&format!(
            "WITH selected(stack_id) AS (VALUES {placeholders}),
             preview(stack_id, depth_from_root, frame_id) AS (
                SELECT sf.stack_id, sf.depth_from_root, sf.frame_id
                FROM selected
                JOIN stack_frame sf ON sf.stack_id = selected.stack_id
                WHERE sf.depth_from_root < ?
                UNION
                SELECT sf.stack_id, sf.depth_from_root, sf.frame_id
                FROM selected
                JOIN stack st ON st.stack_id = selected.stack_id
                JOIN stack_frame sf ON sf.stack_id = selected.stack_id
                WHERE sf.depth_from_root >= st.depth - ?
                {relevant_branch}
             )
             SELECT preview.stack_id, preview.depth_from_root,
                    preview.frame_id, f.kind, f.file, f.function, f.line, f.label
             FROM preview
             JOIN frame f ON f.frame_id = preview.frame_id
             ORDER BY preview.stack_id, preview.depth_from_root"
        ))?;
        let mut parameters = chunk.to_vec();
        parameters.push(usize_to_i64(root_depth, "root preview depth")?);
        parameters.push(usize_to_i64(leaf_depth, "leaf preview depth")?);
        if let Some(frame_id) = relevant_frame_id {
            parameters.push(frame_id);
        }
        let mut rows = stmt.query(rusqlite::params_from_iter(parameters))?;
        while let Some(row) = rows.next()? {
            let stack_id = row.get(0)?;
            let mut frame = frame_json(row, 2)?;
            frame["depth_from_root"] = json!(row.get::<_, i64>(1)?);
            previews.entry(stack_id).or_default().push(frame);
        }
    }
    Ok(previews)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Seek, Write};
    use std::num::{NonZeroU64, NonZeroUsize};
    use std::path::Path;

    use anyhow::anyhow;
    use chronon_formats::collectors::binary_format::{
        ProfileFramePosition, ProfileProcessId, ProfileWriter, WriteOptions,
    };
    use chronon_formats::collectors::{BinaryCollector, Collector};

    use chronon_unwind::{FrameInfo, FrameList, NativeThreadId, ThreadStatus};

    use crate::db::{index_path, open_index_readonly};
    use crate::index::{ensure_index, rebuild_index, IndexState, RebuildReason};
    use crate::query::{diff, stacks, summary, timeline, top, windows};
    use crate::types::{FrameId, StackId, ThreadScope, TimeRange};

    fn limit(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).expect("test limit must be nonzero")
    }

    fn query_scope(from_us: Option<u64>, to_us: Option<u64>, thread_id: Option<u64>) -> QueryScope {
        let thread = thread_id.map(|thread_id| {
            ThreadScope::Thread(NativeThreadId::try_from(thread_id).expect("valid test thread"))
        });
        QueryScope::new(from_us, to_us, thread).expect("valid test scope")
    }

    /// Match the root-to-leaf order written by `BinaryCollector`.
    fn write_sample<W: Write + Seek>(
        writer: &mut ProfileWriter<W>,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
        frames: &[(&str, &str, i32)],
    ) -> Result<()> {
        write_sample_for_process(writer, 100, thread_id, timestamp_us, status, frames)
    }

    fn write_sample_for_process<W: Write + Seek>(
        writer: &mut ProfileWriter<W>,
        process_id: u32,
        thread_id: u64,
        timestamp_us: u64,
        status: ThreadStatus,
        frames: &[(&str, &str, i32)],
    ) -> Result<()> {
        let thread_id = NativeThreadId::try_from(thread_id)
            .map_err(|err| anyhow!("invalid test thread id {thread_id}: {err}"))?;
        let process_id = ProfileProcessId::try_from(process_id)
            .map_err(|err| anyhow!("invalid test process id: {err}"))?;
        let frame_indices = frames
            .iter()
            .map(|(file, function, line)| {
                writer.intern_frame_with_position(
                    file,
                    function,
                    ProfileFramePosition::line_only(*line),
                )
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|err| anyhow!("failed to intern test frame: {err}"))?;
        writer
            .write_sample_raw(thread_id, process_id, timestamp_us, status, &frame_indices)
            .map_err(|err| anyhow!("failed to write test sample: {err}"))
    }

    fn write_test_profile(path: &Path) -> Result<()> {
        let mut writer = new_test_writer(path)?;
        write_sample(
            &mut writer,
            11,
            1_000_000,
            ThreadStatus::ON_CPU,
            &[("app.py", "main", 1), ("worker.py", "hot", 10)],
        )?;
        write_sample(
            &mut writer,
            11,
            1_001_000,
            ThreadStatus::ON_CPU,
            &[("app.py", "main", 1), ("worker.py", "hot", 10)],
        )?;
        write_sample(
            &mut writer,
            11,
            1_002_000,
            ThreadStatus::ON_CPU,
            &[("app.py", "main", 1), ("worker.py", "cold", 20)],
        )?;
        write_sample(
            &mut writer,
            22,
            1_003_000,
            ThreadStatus::empty(),
            &[("app.py", "main", 1), ("io.py", "idle", 30)],
        )?;
        finish_test_writer(writer)
    }

    fn new_test_writer(path: &Path) -> Result<ProfileWriter<std::io::BufWriter<std::fs::File>>> {
        let mut writer = ProfileWriter::create(path, WriteOptions::no_compression())
            .map_err(|err| anyhow!("writer create failed: {err}"))?;
        writer.set_python_version(3, 12, 0);
        writer.set_start_timestamp(1_000_000);
        writer.set_sample_interval(NonZeroU64::new(1_000));
        Ok(writer)
    }

    fn finish_test_writer(writer: ProfileWriter<std::io::BufWriter<std::fs::File>>) -> Result<()> {
        writer
            .finish()
            .map_err(|err| anyhow!("writer finish failed: {err}"))
    }

    #[test]
    fn indexes_and_queries_temporal_top() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("test.bin");
        write_test_profile(&profile)?;
        let report = rebuild_index(&profile)?;
        assert_eq!(report.samples, 4);
        assert_eq!(report.unique_stacks, 3);
        let report_json = serde_json::to_value(&report)?;
        assert_eq!(report_json["rebuilt"], true);
        assert_eq!(report_json["stale_reason"], "forced rebuild");

        let rows = top_rows(
            &open_index_readonly(&profile)?,
            TopSort::SelfTime,
            &query_scope(Some(0), Some(2_500), Some(11)),
            3,
            5,
        )?;
        assert_eq!(rows[0]["frame"]["function"], "hot");
        assert_eq!(rows[0]["samples"], 2);
        Ok(())
    }

    #[test]
    fn collector_profile_preserves_stack_direction() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("sleep.bin");
        let functions = [
            "program entry",
            "nanosleep",
            "clock_nanosleep",
            "_internal_syscall_cancel",
        ];
        let frames = FrameList::owned(
            functions
                .iter()
                .rev()
                .map(|name| FrameInfo::synthetic(name))
                .collect(),
        );
        let mut collector = BinaryCollector::new(
            &profile,
            (3, 12, 0),
            1_000_000,
            NonZeroU64::new(1_000),
            false,
        )?;
        for offset in 0..95 {
            collector.collect(
                100,
                11,
                1_000_000 + offset * 1_000,
                &frames,
                ThreadStatus::empty(),
            )?;
        }
        Box::new(collector).finish()?;
        let report = rebuild_index(&profile)?;
        assert_eq!(report.samples, 95);

        let conn = open_index_readonly(&profile)?;
        let target_id: i64 = conn.query_row(
            "SELECT frame_id FROM frame WHERE function = 'clock_nanosleep'",
            [],
            |row| row.get(0),
        )?;
        for bucket_us in [FRAME_BUCKET_US, FRAME_BUCKET_US - 1] {
            let scope = query_scope(Some(0), Some(bucket_us), Some(11));
            let rows = top_rows(&conn, TopSort::SelfTime, &scope, 95, 5)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["frame"]["function"], "_internal_syscall_cancel");
            assert_eq!(rows[0]["samples"], 95);
            for (direction, expected) in [
                (EdgeDirection::Callers, "nanosleep"),
                (EdgeDirection::Callees, "_internal_syscall_cancel"),
            ] {
                let rows = edge_rows(&conn, target_id, direction, &scope, 5)?;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["frame"]["function"], expected);
                assert_eq!(rows[0]["samples"], 95);
            }
            let response = windows(
                &profile,
                bucket_us,
                TopSort::SelfTime,
                &scope,
                limit(5),
                limit(5),
            )?;
            assert_eq!(
                response["rows"][0]["top"][0]["frame"]["function"],
                "_internal_syscall_cancel"
            );
            assert_eq!(response["rows"][0]["top"][0]["samples"], 95);
        }

        let rows = stack_rows(&conn, None, &QueryScope::default(), 5)?;
        let preview = rows[0]["frames"]
            .as_array()
            .context("missing stack preview")?;
        let actual: Vec<_> = preview
            .iter()
            .map(|frame| frame["function"].as_str().unwrap())
            .collect();
        assert_eq!(actual, functions);
        assert_eq!(rows[0]["stack"]["root"], preview[0]["id"]);
        assert_eq!(rows[0]["stack"]["leaf"], preview[3]["id"]);
        Ok(())
    }

    #[test]
    fn old_stack_order_indexes_are_rebuilt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("old-index.bin");
        write_test_profile(&profile)?;
        rebuild_index(&profile)?;
        let conn = Connection::open(index_path(&profile))?;
        conn.execute(
            "UPDATE meta SET value = '8' WHERE key = 'schema_version'",
            [],
        )?;
        conn.execute("UPDATE stack SET leaf_frame_id = root_frame_id", [])?;
        conn.execute("DELETE FROM frame_bucket", [])?;
        drop(conn);

        let report = ensure_index(&profile)?;
        assert_eq!(
            report.state,
            IndexState::Rebuilt(RebuildReason::SchemaChanged)
        );
        let response = top(
            &profile,
            TopSort::SelfTime,
            &QueryScope::default(),
            limit(5),
        )?;
        assert_eq!(response["rows"][0]["frame"]["function"], "hot");
        assert_eq!(response["rows"][0]["samples"], 2);
        assert_eq!(ensure_index(&profile)?.state, IndexState::Current);
        Ok(())
    }

    #[test]
    fn callers_use_stack_edges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("test.bin");
        write_test_profile(&profile)?;
        rebuild_index(&profile)?;
        let conn = open_index_readonly(&profile)?;
        let hot_id: i64 = conn.query_row(
            "SELECT frame_id FROM frame WHERE function = 'hot'",
            [],
            |row| row.get(0),
        )?;
        let aligned_scope = query_scope(Some(0), Some(FRAME_BUCKET_US), Some(11));
        let bucket_rows = edge_rows(&conn, hot_id, EdgeDirection::Callers, &aligned_scope, 5)?;
        let raw_rows = edge_rows(
            &conn,
            hot_id,
            EdgeDirection::Callers,
            &query_scope(Some(0), Some(FRAME_BUCKET_US - 1), Some(11)),
            5,
        )?;
        assert_eq!(bucket_rows, raw_rows);
        assert_eq!(bucket_rows[0]["frame"]["function"], "main");
        assert_eq!(bucket_rows[0]["samples"], 2);
        Ok(())
    }

    #[test]
    fn deep_stack_previews_keep_ends_and_resolve_stack_handles() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("deep-stack.bin");
        let mut writer = new_test_writer(&profile)?;
        let mut root_to_leaf = Vec::new();
        for depth in 0..30 {
            root_to_leaf.push(writer.intern_frame_with_position(
                "deep.py",
                &format!("frame_{depth}"),
                ProfileFramePosition::line_only(depth),
            )?);
        }
        writer.write_sample_raw(
            NativeThreadId::try_from(11_u64)?,
            ProfileProcessId::try_from(100_u32)?,
            1_000_000,
            ThreadStatus::ON_CPU,
            &root_to_leaf,
        )?;
        finish_test_writer(writer)?;

        let response = stacks(&profile, None, &QueryScope::default(), limit(1))?;
        let row = &response["rows"][0];
        assert_eq!(row["stack"]["root"], "f0");
        assert_eq!(row["stack"]["leaf"], "f29");
        assert_eq!(row["frames"].as_array().map(Vec::len), Some(24));
        assert_eq!(row["frames"][0]["function"], "frame_0");
        assert_eq!(row["frames"][23]["function"], "frame_29");
        assert_eq!(row["frames_truncated"], true);

        let handle = row["stack"]["id"]
            .as_str()
            .context("stack row has no handle")?
            .parse::<StackId>()?;
        let by_handle = stacks(
            &profile,
            Some(StackFilter::Stack(handle)),
            &QueryScope::default(),
            limit(1),
        )?;
        assert_eq!(by_handle["stack_id"], handle.to_string());
        assert_eq!(by_handle["rows"][0]["stack"]["id"], handle.to_string());

        let target = FrameId::new(i64::from(root_to_leaf[15]))?;
        let by_target = stacks(
            &profile,
            Some(StackFilter::Contains(target)),
            &QueryScope::default(),
            limit(1),
        )?;
        assert_eq!(by_target["rows"][0]["frames"][12]["id"], target.to_string());
        assert_eq!(
            by_target["rows"][0]["frames"].as_array().map(Vec::len),
            Some(25)
        );
        assert_eq!(by_target["rows"][0]["frames_truncated"], true);
        Ok(())
    }

    #[test]
    fn bucket_totals_include_empty_stacks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("empty-stack.bin");
        let mut writer = new_test_writer(&profile)?;
        write_sample(
            &mut writer,
            11,
            1_000_000,
            ThreadStatus::ON_CPU,
            &[("app.py", "visible", 1)],
        )?;
        write_sample(&mut writer, 11, 1_001_000, ThreadStatus::ON_CPU, &[])?;
        finish_test_writer(writer)?;
        rebuild_index(&profile)?;

        let conn = open_index_readonly(&profile)?;
        assert_eq!(count_samples(&conn, &QueryScope::default())?, 2);
        let rows = top_rows(&conn, TopSort::SelfTime, &QueryScope::default(), 2, 5)?;
        assert_eq!(rows[0]["samples"], 1);
        assert_eq!(rows[0]["percent"], 50.0);

        let response = top(
            &profile,
            TopSort::SelfTime,
            &QueryScope::default(),
            limit(5),
        )?;
        assert_eq!(response["total_samples_in_scope"], 2);
        Ok(())
    }

    #[test]
    fn recursive_edges_count_each_sample_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("recursive.bin");
        let mut writer = new_test_writer(&profile)?;
        write_sample(
            &mut writer,
            11,
            1_000_000,
            ThreadStatus::ON_CPU,
            &[
                ("app.py", "root", 1),
                ("app.py", "recurse", 1),
                ("app.py", "helper", 1),
                ("app.py", "recurse", 1),
                ("app.py", "helper", 1),
                ("app.py", "recurse", 1),
            ],
        )?;
        finish_test_writer(writer)?;
        rebuild_index(&profile)?;

        let conn = open_index_readonly(&profile)?;
        let frame_id: i64 = conn.query_row(
            "SELECT frame_id FROM frame WHERE function = 'recurse'",
            [],
            |row| row.get(0),
        )?;
        let rows = edge_rows(
            &conn,
            frame_id,
            EdgeDirection::Callers,
            &QueryScope::default(),
            5,
        )?;
        assert_eq!(rows[0]["samples"], 1);
        assert_eq!(rows[0]["percent_of_scope"], 100.0);
        assert_eq!(rows[0]["percent_of_target"], 100.0);
        for to_us in [FRAME_BUCKET_US, FRAME_BUCKET_US - 1] {
            let scope = query_scope(Some(0), Some(to_us), Some(11));
            let rows = top_rows(&conn, TopSort::SelfTime, &scope, 1, 5)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["frame"]["function"], "recurse");
            assert_eq!(rows[0]["samples"], 1);
        }
        Ok(())
    }

    #[test]
    fn thread_bounds_and_stack_timestamps_respect_scope() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("scopes.bin");
        let mut writer = new_test_writer(&profile)?;
        for offset in [0, 1_000, 2_000] {
            write_sample(
                &mut writer,
                11,
                1_000_000 + offset,
                ThreadStatus::ON_CPU,
                &[("app.py", "steady", 1)],
            )?;
        }
        write_sample(
            &mut writer,
            22,
            501_000_000,
            ThreadStatus::ON_CPU,
            &[("worker.py", "late", 2)],
        )?;
        finish_test_writer(writer)?;
        rebuild_index(&profile)?;

        let conn = open_index_readonly(&profile)?;
        let late_bounds = time_bounds(&conn, &query_scope(None, None, Some(22)))?;
        assert_eq!(late_bounds.from_us, 500_000_000);
        assert_eq!(late_bounds.to_us, 500_001_000);

        let rows = stack_rows(
            &conn,
            None,
            &query_scope(Some(500), Some(1_500), Some(11)),
            5,
        )?;
        assert_eq!(rows[0]["first_rel_us"], 1_000);
        assert_eq!(rows[0]["last_rel_us"], 1_000);
        Ok(())
    }

    #[test]
    fn temporal_queries_clamp_scope_and_use_sample_totals() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("temporal.bin");
        write_test_profile(&profile)?;
        rebuild_index(&profile)?;

        let scope = query_scope(Some(500), Some(2_500), Some(11));
        let timeline_response = timeline(&profile, 1_000, &scope, limit(10))?;
        assert_eq!(timeline_response["rows"][0]["bucket_start_us"], 500);
        assert_eq!(timeline_response["rows"][0]["bucket_end_us"], 1_000);
        assert_eq!(timeline_response["rows"][0]["samples"], 0);
        assert_eq!(timeline_response["rows"][1]["samples"], 1);
        assert_eq!(timeline_response["rows"][2]["bucket_end_us"], 2_500);
        assert_eq!(timeline_response["rows"][2]["samples"], 1);

        let windows_response = windows(
            &profile,
            1_000_000,
            TopSort::Cumulative,
            &QueryScope::default(),
            limit(3),
            limit(5),
        )?;
        assert_eq!(windows_response["rows"][0]["top"][0]["samples"], 4);
        assert_eq!(windows_response["rows"][0]["top"][0]["percent"], 100.0);
        let aligned_scope = query_scope(Some(0), Some(FRAME_BUCKET_US), Some(11));
        let bucket_timeline = timeline(&profile, FRAME_BUCKET_US, &aligned_scope, limit(5))?;
        let raw_timeline = timeline(&profile, FRAME_BUCKET_US - 1, &aligned_scope, limit(5))?;
        assert_eq!(bucket_timeline["rows"][0]["samples"], 3);
        assert_eq!(
            bucket_timeline["rows"][0]["samples"],
            raw_timeline["rows"][0]["samples"]
        );
        let dynamic_windows = windows(
            &profile,
            1_000,
            TopSort::Cumulative,
            &scope,
            limit(2),
            limit(5),
        )?;
        assert_eq!(dynamic_windows["rows"].as_array().map(Vec::len), Some(2));
        assert_eq!(dynamic_windows["rows"][0]["bucket_start_us"], 1_000);
        assert_eq!(dynamic_windows["rows"][0]["top"][0]["samples"], 1);
        assert_eq!(dynamic_windows["rows"][0]["top"][0]["percent"], 100.0);
        let error = timeline(&profile, 0, &scope, limit(10)).unwrap_err();
        assert_eq!(error.to_string(), "bucket width must be greater than zero");
        Ok(())
    }

    #[test]
    fn bucket_temporal_queries_keep_partial_and_sparse_windows() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("sparse-temporal.bin");
        let mut writer = new_test_writer(&profile)?;
        writer.set_sample_interval(NonZeroU64::new(10_000_000));
        for timestamp_us in [1_000_500, 11_000_500] {
            write_sample(
                &mut writer,
                11,
                timestamp_us,
                ThreadStatus::ON_CPU,
                &[("app.py", "work", 1)],
            )?;
        }
        finish_test_writer(writer)?;

        let timeline_response =
            timeline(&profile, FRAME_BUCKET_US, &QueryScope::default(), limit(20))?;
        assert_eq!(timeline_response["rows"][0]["bucket_start_us"], 500);
        assert_eq!(timeline_response["rows"][0]["samples"], 1);

        let windows_response = windows(
            &profile,
            FRAME_BUCKET_US,
            TopSort::Cumulative,
            &QueryScope::default(),
            limit(1),
            limit(2),
        )?;
        assert_eq!(windows_response["rows"].as_array().map(Vec::len), Some(2));
        assert_eq!(windows_response["rows"][1]["bucket_start_us"], 10_000_000);
        assert_eq!(windows_response["truncated"], false);

        let raw_windows = windows(
            &profile,
            FRAME_BUCKET_US - 1,
            TopSort::Cumulative,
            &QueryScope::default(),
            limit(1),
            limit(2),
        )?;
        assert_eq!(raw_windows["rows"].as_array().map(Vec::len), Some(2));
        assert_eq!(raw_windows["rows"][1]["bucket_start_us"], 9_999_990);
        assert_eq!(raw_windows["truncated"], false);

        let capped_raw_windows = windows(
            &profile,
            FRAME_BUCKET_US - 1,
            TopSort::Cumulative,
            &QueryScope::default(),
            limit(1),
            limit(1),
        )?;
        assert_eq!(capped_raw_windows["rows"].as_array().map(Vec::len), Some(1));
        assert_eq!(capped_raw_windows["truncated"], true);
        Ok(())
    }

    #[test]
    fn capped_queries_report_truncation_only_when_rows_are_omitted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("truncation.bin");
        write_test_profile(&profile)?;

        let top_response = top(
            &profile,
            TopSort::SelfTime,
            &QueryScope::default(),
            limit(1),
        )?;
        assert_eq!(top_response["truncated"], true);

        let exact_timeline = timeline(
            &profile,
            1_000,
            &query_scope(Some(0), Some(1_000), Some(11)),
            limit(1),
        )?;
        assert_eq!(exact_timeline["truncated"], false);
        let capped_timeline = timeline(&profile, 1_000, &QueryScope::default(), limit(1))?;
        assert_eq!(capped_timeline["truncated"], true);
        Ok(())
    }

    #[test]
    fn diff_keeps_percentage_changes_with_equal_counts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("diff.bin");
        let mut writer = new_test_writer(&profile)?;
        for (offset, function) in [
            (0, "shared"),
            (1_000, "a_only"),
            (2_000, "shared"),
            (3_000, "b_only"),
            (4_000, "b_only"),
            (5_000, "b_only"),
        ] {
            write_sample(
                &mut writer,
                11,
                1_000_000 + offset,
                ThreadStatus::ON_CPU,
                &[("app.py", function, 1)],
            )?;
        }
        finish_test_writer(writer)?;

        let response = diff(
            &profile,
            &TimeRange::new(0, 2_000)?,
            &TimeRange::new(2_000, 6_000)?,
            Some(ThreadScope::Thread(NativeThreadId::try_from(11_u64)?)),
            limit(10),
        )?;
        let shared = response["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["frame"]["function"] == "shared"))
            .ok_or_else(|| anyhow!("missing shared frame from diff"))?;
        assert_eq!(shared["delta_samples"], 0);
        assert_eq!(shared["a_percent"], 50.0);
        assert_eq!(shared["b_percent"], 25.0);
        assert_eq!(response["thread_id"], 11);
        Ok(())
    }

    #[test]
    fn summary_counts_all_thread_streams_and_uses_numbers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("threads.bin");
        let mut writer = new_test_writer(&profile)?;
        for thread_id in 1..=21 {
            write_sample(
                &mut writer,
                thread_id,
                1_000_000 + thread_id * 1_000,
                ThreadStatus::ON_CPU,
                &[("app.py", "work", 1)],
            )?;
        }
        finish_test_writer(writer)?;

        let response = summary(&profile, 8_000)?;
        assert_eq!(response["threads"].as_array().map(Vec::len), Some(20));
        assert_eq!(
            response["summary"],
            "Profile has 21 samples across 21 indexed thread/process streams."
        );
        assert_eq!(response["truncated"], true);
        assert_eq!(response["counts"]["unique_stacks"], 1);
        assert_eq!(response["counts"]["frames"], 1);
        assert_eq!(response["counts"]["declared_samples"], 21);
        Ok(())
    }

    #[test]
    fn process_scope_separates_reused_thread_ids() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("process-scope.bin");
        let mut writer = new_test_writer(&profile)?;
        write_sample_for_process(
            &mut writer,
            100,
            11,
            1_000_000,
            ThreadStatus::ON_CPU,
            &[("first.py", "first_process", 1)],
        )?;
        write_sample_for_process(
            &mut writer,
            200,
            11,
            1_001_000,
            ThreadStatus::ON_CPU,
            &[("second.py", "second_process", 1)],
        )?;
        finish_test_writer(writer)?;

        let process_id = ProfileProcessId::try_from(100_u32)?;
        let thread = ThreadScope::Stream {
            process_id,
            thread_id: NativeThreadId::try_from(11_u64)?,
        };
        let scope = QueryScope::new(None, None, Some(thread))?;
        let response = top(&profile, TopSort::SelfTime, &scope, limit(5))?;
        assert_eq!(response["total_samples_in_scope"], 1);
        assert_eq!(response["rows"][0]["frame"]["function"], "first_process");
        assert_eq!(response["scope"]["process_id"], 100);

        let raw_scope = QueryScope::new(Some(0), Some(FRAME_BUCKET_US - 1), Some(thread))?;
        let raw_response = top(&profile, TopSort::SelfTime, &raw_scope, limit(5))?;
        assert_eq!(raw_response["total_samples_in_scope"], 1);
        assert_eq!(
            raw_response["rows"][0]["frame"]["function"],
            "first_process"
        );

        let bucket_scope = QueryScope::new(Some(0), Some(FRAME_BUCKET_US), Some(thread))?;
        let bucket_response = top(&profile, TopSort::SelfTime, &bucket_scope, limit(5))?;
        assert_eq!(bucket_response["total_samples_in_scope"], 1);
        assert_eq!(
            bucket_response["rows"][0]["frame"]["function"],
            "first_process"
        );
        let timeline_response = timeline(&profile, FRAME_BUCKET_US, &bucket_scope, limit(2))?;
        assert_eq!(timeline_response["rows"][0]["samples"], 1);
        Ok(())
    }

    #[test]
    fn scoped_queries_use_composite_indexes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("plans.bin");
        write_test_profile(&profile)?;
        rebuild_index(&profile)?;
        let conn = open_index_readonly(&profile)?;

        let sample_plan = query_plan(
            &conn,
            "SELECT SUM(samples)
             FROM sample_bucket
             WHERE thread_id = 11
               AND bucket_us = 1000000
               AND bucket_start_us >= 0
               AND bucket_start_us < 1000000",
        )?;
        assert!(sample_plan.contains("sample_bucket_thread_range_idx"));

        let stream_plan = query_plan(
            &conn,
            "SELECT SUM(samples)
             FROM sample_bucket
             WHERE process_id = 100
               AND thread_id = 11
               AND bucket_us = 1000000
               AND bucket_start_us >= 0
               AND bucket_start_us < 1000000",
        )?;
        assert!(stream_plan.contains("sample_bucket_stream_range_idx"));

        let frame_plan = query_plan(
            &conn,
            "SELECT frame_id, SUM(samples)
             FROM frame_bucket
             WHERE thread_id = 11
               AND kind = 'cumulative'
               AND bucket_us = 1000000
               AND bucket_start_us >= 0
               AND bucket_start_us < 1000000
             GROUP BY frame_id",
        )?;
        assert!(frame_plan.contains("frame_bucket_thread_kind_range_idx"));

        let edge_plan = query_plan(
            &conn,
            "SELECT parent_frame_id
             FROM stack_edge
             WHERE child_frame_id = 1",
        )?;
        assert!(edge_plan.contains("stack_edge_child_idx"));

        let edge_bucket_plan = query_plan(
            &conn,
            "SELECT parent_frame_id, SUM(samples)
             FROM edge_bucket
             WHERE child_frame_id = 1
               AND bucket_us = 1000000
               AND bucket_start_us >= 0
               AND bucket_start_us < 1000000
             GROUP BY parent_frame_id",
        )?;
        assert!(edge_bucket_plan.contains("edge_bucket_child_range_idx"));
        Ok(())
    }

    fn query_plan(conn: &Connection, sql: &str) -> Result<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let details = stmt
            .query_map([], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(details.join("\n"))
    }
}
