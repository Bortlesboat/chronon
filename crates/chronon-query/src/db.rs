use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use rusqlite::functions::FunctionFlags;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};

const INDEX_DIR_SUFFIX: &str = ".chrononq";
pub(crate) const FRAME_BUCKET_US: u64 = 1_000_000;

pub fn index_path(profile: &Path) -> PathBuf {
    let mut sidecar_name = profile
        .file_name()
        .unwrap_or_else(|| OsStr::new("profile"))
        .to_os_string();
    sidecar_name.push(INDEX_DIR_SUFFIX);
    profile
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(sidecar_name)
        .join("index.sqlite")
}

pub(crate) fn open_index_readonly(profile: &Path) -> Result<Connection> {
    let idx = index_path(profile);
    let conn = Connection::open_with_flags(
        &idx,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("failed to open index {}", idx.display()))?;
    register_sql_functions(&conn)?;
    Ok(conn)
}

pub(crate) fn register_sql_functions(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "run_overlap_count",
        5,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let start_rel_us = ctx.get::<i64>(0)?;
            let sample_count = ctx.get::<i64>(1)?;
            let interval_us = ctx.get::<i64>(2)?;
            let from_us = ctx.get::<Option<i64>>(3)?;
            let to_us = ctx.get::<Option<i64>>(4)?;
            Ok(run_overlap_count(
                start_rel_us,
                sample_count,
                interval_us,
                from_us,
                to_us,
            ))
        },
    )?;
    Ok(())
}

pub(crate) fn run_overlap_count(
    start_rel_us: i64,
    sample_count: i64,
    interval_us: i64,
    from_us: Option<i64>,
    to_us: Option<i64>,
) -> i64 {
    if sample_count <= 0 || interval_us <= 0 {
        return 0;
    }

    let start = i128::from(start_rel_us);
    let count = i128::from(sample_count);
    let interval = i128::from(interval_us);
    let from = from_us.map(i128::from);
    let to = to_us.map(i128::from);

    let first_idx = match from {
        Some(from) if from > start => ceil_div(from - start, interval).min(count),
        _ => 0,
    };
    let after_idx = match to {
        Some(to) if to <= start => 0,
        Some(to) => ceil_div(to - start, interval).min(count),
        None => count,
    };
    i64::try_from((after_idx - first_idx).max(0))
        .expect("overlap count cannot exceed the i64 sample count")
}

fn ceil_div(numerator: i128, denominator: i128) -> i128 {
    debug_assert!(numerator >= 0);
    debug_assert!(denominator > 0);
    (numerator + denominator - 1) / denominator
}

pub(crate) fn insert_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn meta_string(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn meta_i64(conn: &Connection, key: &str) -> Result<Option<i64>> {
    meta_string(conn, key)?
        .map(|value| parse_meta_i64(key, &value))
        .transpose()
}

pub(crate) fn parse_meta_i64(key: &str, value: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .with_context(|| format!("index metadata {key:?} is not a valid integer"))
}

#[derive(Debug)]
pub(crate) struct NumericMeta {
    pub(crate) logical_samples: i64,
    pub(crate) runs: i64,
    pub(crate) unique_stacks: i64,
    pub(crate) frames: i64,
    pub(crate) start_timestamp_us: i64,
    pub(crate) sample_interval_us: i64,
    pub(crate) declared_samples: i64,
}

pub(crate) fn numeric_meta(conn: &Connection) -> Result<NumericMeta> {
    let mut stmt = conn.prepare(
        "SELECT key, value
         FROM meta
         WHERE key IN (
            'logical_sample_count', 'run_count', 'unique_stack_count', 'frame_count',
            'start_timestamp_us', 'sample_interval_us', 'declared_sample_count'
         )",
    )?;
    let values: BTreeMap<String, String> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let required = |key: &str| -> Result<i64> {
        let value = values
            .get(key)
            .with_context(|| format!("index is missing required metadata {key:?}"))?;
        parse_meta_i64(key, value)
    };
    Ok(NumericMeta {
        logical_samples: required("logical_sample_count")?,
        runs: required("run_count")?,
        unique_stacks: required("unique_stack_count")?,
        frames: required("frame_count")?,
        start_timestamp_us: required("start_timestamp_us")?,
        sample_interval_us: required("sample_interval_us")?,
        declared_samples: required("declared_sample_count")?,
    })
}

pub(crate) fn modified_us(meta: &fs::Metadata) -> Result<u64> {
    let modified = meta
        .modified()
        .context("failed to read source modification time")?;
    let elapsed = modified
        .duration_since(UNIX_EPOCH)
        .context("source modification time is before the Unix epoch")?;
    u64::try_from(elapsed.as_micros()).context("source modification time exceeds u64 microseconds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn run_overlap_count_handles_unaligned_bounds() {
        assert_eq!(run_overlap_count(0, 5, 1_000, None, None), 5);
        assert_eq!(run_overlap_count(0, 5, 1_000, Some(0), Some(2_000)), 2);
        assert_eq!(run_overlap_count(0, 5, 1_000, Some(1), Some(2_001)), 2);
        assert_eq!(run_overlap_count(0, 5, 1_000, Some(1_001), Some(3_000)), 1);
        assert_eq!(run_overlap_count(0, 5, 1_000, Some(1_001), Some(3_001)), 2);
        assert_eq!(
            run_overlap_count(10_000, 5, 1_000, Some(0), Some(10_000)),
            0
        );
    }

    #[test]
    fn malformed_numeric_metadata_is_an_error() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES
                ('logical_sample_count', 'not-a-number'),
                ('run_count', '1'),
                ('unique_stack_count', '1'),
                ('frame_count', '1'),
                ('start_timestamp_us', '1'),
                ('sample_interval_us', '1'),
                ('declared_sample_count', '1');",
        )?;
        let meta_error = meta_i64(&conn, "logical_sample_count").unwrap_err();
        assert_eq!(
            meta_error.to_string(),
            "index metadata \"logical_sample_count\" is not a valid integer"
        );
        let aggregate_error = numeric_meta(&conn).unwrap_err();
        assert_eq!(
            aggregate_error.to_string(),
            "index metadata \"logical_sample_count\" is not a valid integer"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_profile_names_have_distinct_index_paths() {
        let first = PathBuf::from(std::ffi::OsString::from_vec(b"profile-\x80.bin".to_vec()));
        let second = PathBuf::from(std::ffi::OsString::from_vec(b"profile-\x81.bin".to_vec()));

        assert_ne!(index_path(&first), index_path(&second));
        assert_eq!(
            index_path(&first).parent().and_then(Path::file_name),
            Some(std::ffi::OsString::from_vec(b"profile-\x80.bin.chrononq".to_vec()).as_os_str())
        );
    }
}
