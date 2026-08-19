use std::num::NonZeroUsize;
use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::json;

use super::rows::{can_use_frame_bucket_windows, count_samples, frame_json, time_bounds};
use crate::db::FRAME_BUCKET_US;
use crate::index::open_index_for_query;
use crate::json::{collect_handles, percent, scope_json};
use crate::types::{
    u64_to_i64, usize_to_i64, BucketWidth, QueryBounds, QueryScope, SqlScope, TopSort,
};

struct TemporalBuckets<'a> {
    width: BucketWidth,
    bounds: QueryBounds,
    scope: &'a QueryScope,
}

pub fn timeline(
    profile: &Path,
    bucket_us: u64,
    scope: &QueryScope,
    limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    let bucket = BucketWidth::new(bucket_us)?;
    let limit = limit.get();
    let conn = open_index_for_query(profile)?;
    if can_use_frame_bucket_windows(scope, bucket) {
        return timeline_from_buckets(&conn, bucket, scope, limit);
    }
    let SqlScope {
        thread_id: thread,
        process_id: process,
        ..
    } = scope.sql_bounds()?;
    let bucket_sql = bucket.sql();
    let total = count_samples(&conn, scope)?;
    let bounds = time_bounds(&conn, scope)?;
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?1");
    let process_filter = process.map_or("AND ?6 IS ?6", |_| "AND r.process_id = ?6");
    let mut stmt = conn.prepare(&format!(
        "WITH RECURSIVE buckets(bucket_start_us) AS (
            SELECT (?3 / ?2) * ?2
            WHERE ?3 < ?4
            UNION ALL
            SELECT bucket_start_us + ?2
            FROM buckets
            WHERE bucket_start_us + ?2 < ?4
              AND ((bucket_start_us + ?2 - ((?3 / ?2) * ?2)) / ?2) < ?5
         ),
         scoped_runs AS MATERIALIZED (
            SELECT b.bucket_start_us,
                   run_overlap_count(
                        r.start_rel_us,
                        r.sample_count,
                        r.interval_us,
                        MAX(b.bucket_start_us, ?3),
                        MIN(b.bucket_start_us + ?2, ?4)
                   ) AS samples
            FROM buckets b
            JOIN sample_run r
              ON r.last_rel_us >= MAX(b.bucket_start_us, ?3)
             AND r.start_rel_us < MIN(b.bucket_start_us + ?2, ?4)
             {thread_filter}
             {process_filter}
         ),
         overlaps AS (
            SELECT bucket_start_us, samples
            FROM scoped_runs
            WHERE samples > 0
         )
         SELECT b.bucket_start_us, COALESCE(SUM(o.samples), 0) AS samples
         FROM buckets b
         LEFT JOIN overlaps o ON o.bucket_start_us = b.bucket_start_us
         GROUP BY b.bucket_start_us
         ORDER BY b.bucket_start_us"
    ))?;
    let rows = stmt
        .query_map(
            params![
                thread,
                bucket_sql,
                bounds.from_us,
                bounds.to_us,
                usize_to_i64(limit.saturating_add(1), "limit")?,
                process
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    timeline_json(
        rows,
        TemporalBuckets {
            width: bucket,
            bounds,
            scope,
        },
        total,
        limit,
    )
}

fn timeline_from_buckets(
    conn: &Connection,
    bucket: BucketWidth,
    scope: &QueryScope,
    limit: usize,
) -> Result<serde_json::Value> {
    let SqlScope {
        thread_id: thread,
        process_id: process,
        ..
    } = scope.sql_bounds()?;
    let bucket_sql = bucket.sql();
    let bounds = time_bounds(conn, scope)?;
    let total = count_samples(conn, scope)?;
    let thread_filter = thread.map_or("", |_| "AND sb.thread_id = ?3");
    let process_filter = process.map_or("AND ?7 IS ?7", |_| "AND sb.process_id = ?7");
    let sample_index = if process.is_some() {
        "sample_bucket_stream_range_idx"
    } else if thread.is_some() {
        "sample_bucket_thread_range_idx"
    } else {
        "sample_bucket_range_idx"
    };
    let mut stmt = conn.prepare(&format!(
        "WITH RECURSIVE buckets(bucket_start_us) AS (
            SELECT (?4 / ?1) * ?1
            WHERE ?4 < ?5
            UNION ALL
            SELECT bucket_start_us + ?1
            FROM buckets
            WHERE bucket_start_us + ?1 < ?5
              AND ((bucket_start_us + ?1 - ((?4 / ?1) * ?1)) / ?1) < ?6
         )
         SELECT b.bucket_start_us, COALESCE(SUM(sb.samples), 0)
         FROM buckets b
         LEFT JOIN sample_bucket AS sb INDEXED BY {sample_index}
           ON sb.bucket_us = ?2
          AND sb.bucket_start_us >= b.bucket_start_us
          AND sb.bucket_start_us < b.bucket_start_us + ?1
          {thread_filter}
          {process_filter}
         GROUP BY b.bucket_start_us
         ORDER BY b.bucket_start_us"
    ))?;
    let rows = stmt
        .query_map(
            params![
                bucket_sql,
                u64_to_i64(FRAME_BUCKET_US, "frame_bucket_us")?,
                thread,
                bounds.from_us,
                bounds.to_us,
                usize_to_i64(limit.saturating_add(1), "limit")?,
                process
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    timeline_json(
        rows,
        TemporalBuckets {
            width: bucket,
            bounds,
            scope,
        },
        total,
        limit,
    )
}

fn timeline_json(
    counts: Vec<(i64, i64)>,
    buckets: TemporalBuckets<'_>,
    total: i64,
    limit: usize,
) -> Result<serde_json::Value> {
    let truncated = counts.len() > limit;
    let rows: Vec<_> = counts
        .into_iter()
        .take(limit)
        .map(|(start, samples)| {
            Ok(json!({
                "bucket_start_us": start.max(buckets.bounds.from_us),
                "bucket_end_us": buckets.width.checked_end(start)?.min(buckets.bounds.to_us),
                "samples": samples,
                "percent": percent(samples, total)
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "summary": format!("Timeline grouped by {}us buckets.", buckets.width.get()),
        "scope": scope_json(buckets.scope),
        "rows": rows,
        "next_actions": [
            "chronon-query top <profile> --from <bucket_start>us --to <bucket_end>us --sort cumulative"
        ],
        "truncated": truncated
    }))
}

pub fn windows(
    profile: &Path,
    bucket_us: u64,
    sort: TopSort,
    scope: &QueryScope,
    top_per_bucket: NonZeroUsize,
    bucket_limit: NonZeroUsize,
) -> Result<serde_json::Value> {
    let bucket = BucketWidth::new(bucket_us)?;
    let top_per_bucket = top_per_bucket.get();
    let bucket_limit = bucket_limit.get();
    let conn = open_index_for_query(profile)?;
    if can_use_frame_bucket_windows(scope, bucket) {
        return windows_from_buckets(&conn, bucket, sort, scope, top_per_bucket, bucket_limit);
    }

    let SqlScope {
        thread_id: thread,
        process_id: process,
        ..
    } = scope.sql_bounds()?;
    let bucket_sql = bucket.sql();
    let bounds = time_bounds(&conn, scope)?;
    let thread_filter = thread.map_or("", |_| "AND r.thread_id = ?1");
    let process_filter = process.map_or("AND ?8 IS ?8", |_| "AND r.process_id = ?8");
    let run_index = if process.is_some() {
        "sample_run_stream_last_idx"
    } else if thread.is_some() {
        "sample_run_thread_last_idx"
    } else {
        "sample_run_last_idx"
    };
    let (frame_expr, join_sql) = match sort {
        TopSort::SelfTime => (
            "st.leaf_frame_id",
            "JOIN stack st ON st.stack_id = o.stack_id",
        ),
        TopSort::Cumulative => (
            "sc.frame_id",
            "JOIN stack_contains_frame sc ON sc.stack_id = o.stack_id",
        ),
    };
    let sql = format!(
        "WITH RECURSIVE buckets(bucket_start_us, ordinal) AS (
            SELECT (
                SELECT MIN((CASE
                    WHEN r.start_rel_us >= ?5 THEN r.start_rel_us
                    ELSE r.start_rel_us +
                         ((?5 - r.start_rel_us + r.interval_us - 1) / r.interval_us) *
                         r.interval_us
                END / ?2) * ?2)
                FROM sample_run AS r INDEXED BY {run_index}
                WHERE r.last_rel_us >= ?5
                  AND r.start_rel_us < ?6
                  {thread_filter}
                  {process_filter}
            ), 1
            WHERE ?5 < ?6
            UNION ALL
            SELECT (
                SELECT MIN((CASE
                    WHEN r.start_rel_us >= b.bucket_start_us + ?2 THEN r.start_rel_us
                    ELSE r.start_rel_us +
                         (((b.bucket_start_us + ?2) - r.start_rel_us + r.interval_us - 1) /
                          r.interval_us) * r.interval_us
                END / ?2) * ?2)
                FROM sample_run AS r INDEXED BY {run_index}
                WHERE r.last_rel_us >= b.bucket_start_us + ?2
                  AND r.start_rel_us < ?6
                  {thread_filter}
                  {process_filter}
            ), ordinal + 1
            FROM buckets b
            WHERE b.bucket_start_us IS NOT NULL
              AND b.ordinal < ?7
         ),
         scoped_runs AS MATERIALIZED (
            SELECT b.bucket_start_us,
                   r.stack_id,
                   run_overlap_count(
                        r.start_rel_us,
                        r.sample_count,
                        r.interval_us,
                        MAX(b.bucket_start_us, ?5),
                        MIN(b.bucket_start_us + ?2, ?6)
                   ) AS samples
            FROM buckets b
            JOIN sample_run r
              ON r.last_rel_us >= MAX(b.bucket_start_us, ?5)
             AND r.start_rel_us < MIN(b.bucket_start_us + ?2, ?6)
             {thread_filter}
             {process_filter}
         ),
         overlaps AS (
            SELECT bucket_start_us, stack_id, samples
            FROM scoped_runs
            WHERE samples > 0
         ),
         counts AS (
            SELECT o.bucket_start_us,
                   {frame_expr} AS frame_id,
                   SUM(o.samples) AS samples
            FROM overlaps o
            {join_sql}
            GROUP BY o.bucket_start_us, frame_id
         ),
         totals AS (
            SELECT bucket_start_us, SUM(samples) AS total_samples
            FROM overlaps
            GROUP BY bucket_start_us
         ),
         ranked AS (
            SELECT counts.bucket_start_us,
                   counts.frame_id,
                   counts.samples,
                   totals.total_samples,
                   ROW_NUMBER() OVER (
                        PARTITION BY counts.bucket_start_us
                        ORDER BY counts.samples DESC, counts.frame_id ASC
                   ) AS rank
            FROM counts
            JOIN totals ON totals.bucket_start_us = counts.bucket_start_us
         )
         SELECT ranked.bucket_start_us,
                ranked.rank,
                ranked.frame_id,
                f.kind,
                f.file,
                f.function,
                f.line,
                f.label,
                ranked.samples,
                ranked.total_samples
         FROM ranked
         JOIN frame f ON f.frame_id = ranked.frame_id
         WHERE ranked.rank <= ?3
         ORDER BY ranked.bucket_start_us, ranked.rank
         LIMIT ?4"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query(params![
        thread,
        bucket_sql,
        usize_to_i64(top_per_bucket, "top")?,
        window_row_limit(top_per_bucket, bucket_limit)?,
        bounds.from_us,
        bounds.to_us,
        usize_to_i64(bucket_limit.saturating_add(1), "limit")?,
        process
    ])?;
    windows_json(
        rows,
        TemporalBuckets {
            width: bucket,
            bounds,
            scope,
        },
        sort,
        top_per_bucket,
        bucket_limit,
    )
}

fn windows_from_buckets(
    conn: &Connection,
    bucket: BucketWidth,
    sort: TopSort,
    scope: &QueryScope,
    top_per_bucket: usize,
    bucket_limit: usize,
) -> Result<serde_json::Value> {
    let SqlScope {
        from_us: from,
        to_us: to,
        thread_id: thread,
        process_id: process,
    } = scope.sql_bounds()?;
    let requested_bucket = bucket.sql();
    let bounds = time_bounds(conn, scope)?;
    let frame_from_filter = from.map_or("", |_| "AND bf.bucket_start_us >= ?4");
    let frame_to_filter = to.map_or("", |_| "AND bf.bucket_start_us < ?5");
    let frame_thread_filter = thread.map_or("", |_| "AND bf.thread_id = ?6");
    let candidate_thread_filter = thread.map_or("", |_| "AND cw.thread_id = ?6");
    let total_from_filter = from.map_or("", |_| "AND tb.bucket_start_us >= ?4");
    let total_to_filter = to.map_or("", |_| "AND tb.bucket_start_us < ?5");
    let total_thread_filter = thread.map_or("", |_| "AND tb.thread_id = ?6");
    let frame_process_filter = process.map_or("AND ?12 IS ?12", |_| "AND bf.process_id = ?12");
    let candidate_process_filter = process.map_or("AND ?12 IS ?12", |_| "AND cw.process_id = ?12");
    let total_process_filter = process.map_or("AND ?12 IS ?12", |_| "AND tb.process_id = ?12");
    let frame_index = if process.is_some() {
        "frame_bucket_stream_kind_range_idx"
    } else if thread.is_some() {
        "frame_bucket_thread_kind_range_idx"
    } else {
        "frame_bucket_kind_range_idx"
    };
    let sample_index = if process.is_some() {
        "sample_bucket_stream_range_idx"
    } else if thread.is_some() {
        "sample_bucket_thread_range_idx"
    } else {
        "sample_bucket_range_idx"
    };

    let mut stmt = conn.prepare(&format!(
        "WITH RECURSIVE candidate_windows(window_start_us, ordinal) AS (
            SELECT (
                SELECT (MIN(cw.bucket_start_us) / ?1) * ?1
                FROM frame_bucket AS cw INDEXED BY {frame_index}
                WHERE cw.bucket_us = ?2
                  AND cw.kind = ?3
                  AND cw.bucket_start_us >= COALESCE(?4, (?9 / ?2) * ?2)
                  AND cw.bucket_start_us < COALESCE(?5, ?10)
                  {candidate_thread_filter}
                  {candidate_process_filter}
            ), 1
            WHERE ?9 < ?10
            UNION ALL
            SELECT (
                SELECT (MIN(cw.bucket_start_us) / ?1) * ?1
                FROM frame_bucket AS cw INDEXED BY {frame_index}
                WHERE cw.bucket_us = ?2
                  AND cw.kind = ?3
                  AND cw.bucket_start_us >= candidate_windows.window_start_us + ?1
                  AND cw.bucket_start_us < COALESCE(?5, ?10)
                  {candidate_thread_filter}
                  {candidate_process_filter}
            ), ordinal + 1
            FROM candidate_windows
            WHERE window_start_us IS NOT NULL
              AND ordinal < ?11
         ),
         counts AS (
            SELECT w.window_start_us,
                   bf.frame_id,
                   SUM(bf.samples) AS samples
            FROM candidate_windows w
            JOIN frame_bucket AS bf INDEXED BY {frame_index}
              ON bf.bucket_start_us >= w.window_start_us
             AND bf.bucket_start_us < w.window_start_us + ?1
            WHERE bf.bucket_us = ?2
              AND bf.kind = ?3
              {frame_from_filter}
              {frame_to_filter}
              {frame_thread_filter}
              {frame_process_filter}
            GROUP BY w.window_start_us, bf.frame_id
         ),
         totals AS (
            SELECT w.window_start_us,
                   SUM(tb.samples) AS total_samples
            FROM candidate_windows w
            JOIN sample_bucket AS tb INDEXED BY {sample_index}
              ON tb.bucket_start_us >= w.window_start_us
             AND tb.bucket_start_us < w.window_start_us + ?1
            WHERE tb.bucket_us = ?2
              {total_from_filter}
              {total_to_filter}
              {total_thread_filter}
              {total_process_filter}
            GROUP BY w.window_start_us
         ),
         ranked AS (
            SELECT counts.window_start_us,
                   counts.frame_id,
                   counts.samples,
                   totals.total_samples,
                   ROW_NUMBER() OVER (
                        PARTITION BY counts.window_start_us
                        ORDER BY counts.samples DESC, counts.frame_id ASC
                   ) AS rank
            FROM counts
            JOIN totals ON totals.window_start_us = counts.window_start_us
         )
         SELECT ranked.window_start_us,
                ranked.rank,
                ranked.frame_id,
                f.kind,
                f.file,
                f.function,
                f.line,
                f.label,
                ranked.samples,
                ranked.total_samples
         FROM ranked
         JOIN frame f ON f.frame_id = ranked.frame_id
         WHERE ranked.rank <= ?7
         ORDER BY ranked.window_start_us, ranked.rank
         LIMIT ?8"
    ))?;

    let rows = stmt.query(params![
        requested_bucket,
        u64_to_i64(FRAME_BUCKET_US, "frame_bucket_us")?,
        sort.as_str(),
        from,
        to,
        thread,
        usize_to_i64(top_per_bucket, "top")?,
        window_row_limit(top_per_bucket, bucket_limit)?,
        bounds.from_us,
        bounds.to_us,
        usize_to_i64(bucket_limit.saturating_add(1), "limit")?,
        process
    ])?;
    windows_json(
        rows,
        TemporalBuckets {
            width: bucket,
            bounds,
            scope,
        },
        sort,
        top_per_bucket,
        bucket_limit,
    )
}

fn window_row_limit(top_per_bucket: usize, bucket_limit: usize) -> Result<i64> {
    usize_to_i64(
        top_per_bucket.saturating_mul(bucket_limit.saturating_add(1)),
        "window row limit",
    )
}

fn windows_json(
    mut rows: rusqlite::Rows<'_>,
    bucket: TemporalBuckets<'_>,
    sort: TopSort,
    top_per_bucket: usize,
    bucket_limit: usize,
) -> Result<serde_json::Value> {
    let mut buckets: Vec<(i64, Vec<serde_json::Value>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let bucket_start: i64 = row.get(0)?;
        let samples: i64 = row.get(8)?;
        let total: i64 = row.get(9)?;
        if buckets
            .last()
            .is_none_or(|(start, _)| *start != bucket_start)
        {
            buckets.push((bucket_start, Vec::new()));
        }
        buckets
            .last_mut()
            .expect("bucket was inserted")
            .1
            .push(json!({
                "rank": row.get::<_, i64>(1)?,
                "frame": frame_json(row, 2)?,
                "samples": samples,
                "percent": percent(samples, total)
            }));
    }

    let truncated = buckets.len() > bucket_limit;
    let rows: Vec<_> = buckets
        .into_iter()
        .take(bucket_limit)
        .map(|(bucket_start, top_frames)| {
            Ok(json!({
                "bucket_start_us": bucket_start.max(bucket.bounds.from_us),
                "bucket_end_us": bucket.width.checked_end(bucket_start)?.min(bucket.bounds.to_us),
                "top": top_frames
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "summary": format!("Top {} frames per {}us time window.", sort.as_str(), bucket.width.get()),
        "scope": scope_json(bucket.scope),
        "sort": sort.as_str(),
        "top_per_bucket": top_per_bucket,
        "rows": rows,
        "handles": {
            "frames": collect_handles('f', &[&rows])
        },
        "next_actions": [
            "chronon-query diff <profile> --a <bucket_a_start>us..<bucket_a_end>us --b <bucket_b_start>us..<bucket_b_end>us",
            "chronon-query top <profile> --from <bucket_start>us --to <bucket_end>us --sort self-time --limit 10",
            "chronon-query stacks <profile> --contains f<ID> --from <bucket_start>us --to <bucket_end>us --limit 3"
        ],
        "truncated": truncated
    }))
}
