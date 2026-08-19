mod runs;
mod schema;

use std::fs;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use chronon_formats::collectors::binary_format::{ProfileReader, ReplayRecordRef};
use rusqlite::{params, Connection, OpenFlags};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use self::runs::{RunSample, RunState, StackInterner};
use self::schema::{create_indexes, create_schema};
use crate::db::{
    index_path, insert_meta, modified_us, numeric_meta, open_index_readonly, parse_meta_i64,
    register_sql_functions, FRAME_BUCKET_US,
};
use crate::types::{u64_to_i64, usize_to_i64};

const INDEX_SCHEMA_VERSION: &str = "9";

#[derive(Debug, Serialize)]
pub struct IndexReport {
    pub profile: String,
    pub index: String,
    #[serde(flatten)]
    pub state: IndexState,
    pub elapsed_ms: u128,
    pub samples: i64,
    pub runs: i64,
    pub unique_stacks: i64,
    pub frames: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebuildReason {
    Forced,
    MissingIndex,
    SchemaChanged,
    SourceSizeChanged,
    SourceModificationTimeChanged,
}

impl RebuildReason {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Forced => "forced rebuild",
            Self::MissingIndex => "missing index",
            Self::SchemaChanged => "schema version changed",
            Self::SourceSizeChanged => "source size changed",
            Self::SourceModificationTimeChanged => "source modification time changed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexState {
    Current,
    Rebuilt(RebuildReason),
}

impl IndexState {
    #[must_use]
    pub const fn was_rebuilt(&self) -> bool {
        matches!(self, Self::Rebuilt(_))
    }

    #[must_use]
    pub fn stale_reason(&self) -> Option<&str> {
        match self {
            Self::Current => None,
            Self::Rebuilt(reason) => Some(reason.as_str()),
        }
    }
}

impl Serialize for IndexState {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("rebuilt", &self.was_rebuilt())?;
        map.serialize_entry("stale_reason", &self.stale_reason())?;
        map.end()
    }
}

enum ValidatedIndex {
    Current(Connection),
    Rebuilt {
        connection: Connection,
        report: IndexReport,
    },
}

pub(crate) struct OpenedIndex {
    pub(crate) connection: Connection,
    pub(crate) report: IndexReport,
    pub(crate) meta: crate::db::NumericMeta,
}

pub fn ensure_index(profile: &Path) -> Result<IndexReport> {
    match open_validated_index(profile)? {
        ValidatedIndex::Rebuilt { report, .. } => Ok(report),
        ValidatedIndex::Current(connection) => {
            let meta = numeric_meta(&connection)?;
            Ok(report_from_meta(profile, &meta))
        }
    }
}

pub(crate) fn open_index_for_query(profile: &Path) -> Result<Connection> {
    Ok(match open_validated_index(profile)? {
        ValidatedIndex::Current(connection) | ValidatedIndex::Rebuilt { connection, .. } => {
            connection
        }
    })
}

pub(crate) fn open_index_and_report(profile: &Path) -> Result<OpenedIndex> {
    let validated = open_validated_index(profile)?;
    let connection = match &validated {
        ValidatedIndex::Current(connection) | ValidatedIndex::Rebuilt { connection, .. } => {
            connection
        }
    };
    let meta = numeric_meta(connection)?;
    let (connection, report) = match validated {
        ValidatedIndex::Current(connection) => {
            let report = report_from_meta(profile, &meta);
            (connection, report)
        }
        ValidatedIndex::Rebuilt { connection, report } => (connection, report),
    };
    Ok(OpenedIndex {
        connection,
        report,
        meta,
    })
}

fn open_validated_index(profile: &Path) -> Result<ValidatedIndex> {
    let idx = index_path(profile);
    if !idx.exists() {
        let report = build_index(profile, RebuildReason::MissingIndex)?;
        return Ok(ValidatedIndex::Rebuilt {
            connection: open_index_readonly(profile)?,
            report,
        });
    }

    let profile_meta = fs::metadata(profile)
        .with_context(|| format!("failed to stat profile {}", profile.display()))?;
    let conn = Connection::open_with_flags(
        &idx,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    if let Some(reason) = stale_reason_from_connection(&profile_meta, &conn)? {
        drop(conn);
        let report = build_index(profile, reason)?;
        return Ok(ValidatedIndex::Rebuilt {
            connection: open_index_readonly(profile)?,
            report,
        });
    }
    register_sql_functions(&conn)?;
    Ok(ValidatedIndex::Current(conn))
}

fn report_from_meta(profile: &Path, meta: &crate::db::NumericMeta) -> IndexReport {
    IndexReport {
        profile: profile.display().to_string(),
        index: index_path(profile).display().to_string(),
        state: IndexState::Current,
        elapsed_ms: 0,
        samples: meta.logical_samples,
        runs: meta.runs,
        unique_stacks: meta.unique_stacks,
        frames: meta.frames,
    }
}

pub fn rebuild_index(profile: &Path) -> Result<IndexReport> {
    build_index(profile, RebuildReason::Forced)
}

fn build_index(profile: &Path, rebuild_reason: RebuildReason) -> Result<IndexReport> {
    let started = Instant::now();
    let idx_path = index_path(profile);
    let reader = ProfileReader::open(profile)
        .map_err(|err| anyhow!("failed to open Chronon binary profile: {err}"))?;
    let profile_meta = fs::metadata(profile)
        .with_context(|| format!("failed to stat profile {}", profile.display()))?;
    let source_size = u64_to_i64(profile_meta.len(), "source size")?;
    let source_modified_us = u64_to_i64(modified_us(&profile_meta)?, "source modified time")?;
    let start_timestamp_us = u64_to_i64(reader.start_timestamp(), "profile start timestamp")?;
    let sample_interval_us = u64_to_i64(
        reader.sample_interval().map_or(0, NonZeroU64::get),
        "profile sample interval",
    )?;
    let declared_sample_count = i64::from(reader.sample_count());

    let parent = idx_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create sidecar dir {}", parent.display()))?;
    let temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("failed to reserve temporary index in {}", parent.display()))?;
    let mut conn = Connection::open(temporary.path()).with_context(|| {
        format!(
            "failed to create temporary index {}",
            temporary.path().display()
        )
    })?;
    conn.pragma_update(None, "journal_mode", "OFF")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;

    create_schema(&conn)?;
    let tx = conn.transaction()?;

    insert_meta(&tx, "schema_version", INDEX_SCHEMA_VERSION)?;
    insert_meta(&tx, "source_path", &profile.display().to_string())?;
    insert_meta(&tx, "source_size", &source_size.to_string())?;
    insert_meta(&tx, "source_modified_us", &source_modified_us.to_string())?;
    insert_meta(&tx, "start_timestamp_us", &start_timestamp_us.to_string())?;
    let stats = reader.stats();
    insert_meta(&tx, "sample_interval_us", &sample_interval_us.to_string())?;
    insert_meta(
        &tx,
        "declared_sample_count",
        &declared_sample_count.to_string(),
    )?;
    insert_meta(&tx, "thread_count", &stats.thread_count.to_string())?;
    insert_meta(&tx, "compression", stats.compression)?;
    insert_meta(&tx, "frame_bucket_us", &FRAME_BUCKET_US.to_string())?;
    insert_meta(&tx, "frame_order", "root_to_leaf")?;
    insert_meta(
        &tx,
        "frame_order_note",
        "Profile frames and sidecar stacks are root-to-leaf; leaf/self is final.",
    )?;

    {
        let mut insert_frame = tx.prepare(
            "INSERT INTO frame(
                frame_id, kind, file, function, line, end_line, column, end_column, opcode, label
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let strings = reader.strings();
        for (idx, frame) in reader.frames().iter().enumerate() {
            let file = reader_string(strings, frame.file_name_idx)?;
            let function = reader_string(strings, frame.func_name_idx)?;
            let opcode = frame.position.opcode.map(i64::from);
            let label = frame_label(function, file, frame.position.lineno);
            insert_frame.execute(params![
                usize_to_i64(idx, "frame ID")?,
                format!("{:?}", frame.kind),
                file,
                function,
                frame.position.lineno,
                frame.position.end_lineno,
                frame.position.column,
                frame.position.end_column,
                opcode,
                label,
            ])?;
        }
    }

    let mut stacks = StackInterner::default();
    let sample_interval_us = reader.sample_interval().unwrap_or(NonZeroU64::MIN);
    let frame_bucket_us =
        NonZeroU64::new(FRAME_BUCKET_US).expect("frame bucket width must be nonzero");
    let mut run_state = RunState::new(
        reader.start_timestamp(),
        sample_interval_us,
        frame_bucket_us,
    );
    let mut cursor = reader
        .replay_records()
        .map_err(|err| anyhow!("failed to open profile replay cursor: {err}"))?;
    {
        let mut insert_run = tx.prepare(
            "INSERT INTO sample_run(
                run_id, start_ts_us, start_rel_us, last_ts_us, last_rel_us,
                interval_us, sample_count, process_id, thread_id, status_bits, stack_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        while let Some(record) = cursor.next_record() {
            match record.map_err(|err| anyhow!("failed to decode profile sample: {err}"))? {
                ReplayRecordRef::Sample(sample) => {
                    let stack_id = stacks.intern(&tx, sample.frames)?;
                    run_state.push(
                        &tx,
                        &mut insert_run,
                        &stacks,
                        RunSample {
                            thread_id: sample.thread_id,
                            process_id: sample.process_id,
                            timestamp_us: sample.timestamp_us,
                            status: sample.status,
                            stack_id,
                        },
                    )?;
                }
                ReplayRecordRef::Repeat(run) => {
                    let stack_id = stacks.intern(&tx, run.frames)?;
                    for entry in run.entries {
                        run_state.push(
                            &tx,
                            &mut insert_run,
                            &stacks,
                            RunSample {
                                thread_id: entry.thread_id,
                                process_id: entry.process_id,
                                timestamp_us: entry.timestamp_us,
                                status: entry.status,
                                stack_id,
                            },
                        )?;
                    }
                }
            }
        }
        run_state.finish(&tx, &mut insert_run, &stacks)?;
    }
    tx.execute(
        "INSERT INTO thread(
            thread_id, process_id, sample_count,
            first_rel_us, last_rel_us, end_rel_us
         )
         SELECT thread_id, process_id, SUM(sample_count),
                MIN(start_rel_us), MAX(last_rel_us), MAX(last_rel_us + interval_us)
         FROM sample_run
         GROUP BY thread_id, process_id",
        [],
    )?;
    insert_meta(
        &tx,
        "logical_sample_count",
        &run_state.logical_sample_count().to_string(),
    )?;
    insert_meta(&tx, "run_count", &run_state.next_run_id().to_string())?;
    insert_meta(&tx, "unique_stack_count", &stacks.len().to_string())?;
    insert_meta(&tx, "frame_count", &reader.frames().len().to_string())?;
    create_indexes(&tx)?;
    tx.execute_batch("ANALYZE")?;
    tx.commit()?;
    drop(conn);
    temporary
        .persist(&idx_path)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to install index {}", idx_path.display()))?;

    Ok(IndexReport {
        profile: profile.display().to_string(),
        index: idx_path.display().to_string(),
        state: IndexState::Rebuilt(rebuild_reason),
        elapsed_ms: started.elapsed().as_millis(),
        samples: run_state.logical_sample_count(),
        runs: run_state.next_run_id(),
        unique_stacks: usize_to_i64(stacks.len(), "unique stack count")?,
        frames: usize_to_i64(reader.frames().len(), "frame count")?,
    })
}

fn stale_reason_from_connection(
    profile_meta: &fs::Metadata,
    conn: &Connection,
) -> Result<Option<RebuildReason>> {
    let (schema_version, indexed_size, indexed_modified): (
        Option<String>,
        Option<String>,
        Option<String>,
    ) = conn.query_row(
        "SELECT MAX(CASE WHEN key = 'schema_version' THEN value END),
                MAX(CASE WHEN key = 'source_size' THEN value END),
                MAX(CASE WHEN key = 'source_modified_us' THEN value END)
         FROM meta",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let parse_i64 = |key: &str, value: Option<String>| -> Result<Option<i64>> {
        value
            .as_deref()
            .map(|value| parse_meta_i64(key, value))
            .transpose()
    };
    let indexed_size = parse_i64("source_size", indexed_size)?;
    let indexed_modified = parse_i64("source_modified_us", indexed_modified)?;
    if schema_version.as_deref() != Some(INDEX_SCHEMA_VERSION) {
        return Ok(Some(RebuildReason::SchemaChanged));
    }
    if indexed_size != Some(u64_to_i64(profile_meta.len(), "source_size")?) {
        return Ok(Some(RebuildReason::SourceSizeChanged));
    }
    if indexed_modified
        != Some(u64_to_i64(
            modified_us(profile_meta)?,
            "source_modified_us",
        )?)
    {
        return Ok(Some(RebuildReason::SourceModificationTimeChanged));
    }
    Ok(None)
}

fn reader_string(strings: &[String], idx: u32) -> Result<&str> {
    let index = usize::try_from(idx).context("profile string index does not fit usize")?;
    strings
        .get(index)
        .map(String::as_str)
        .with_context(|| format!("profile references missing string index {idx}"))
}

fn frame_label(function: &str, file: &str, line: i32) -> String {
    if line >= 0 {
        format!("{function} ({file}:{line})")
    } else {
        format!("{function} ({file})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_build_preserves_existing_index() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("invalid.bin");
        fs::write(&profile, b"not a Chronon profile")?;

        let existing_index = index_path(&profile);
        fs::create_dir_all(existing_index.parent().expect("index has a parent"))?;
        fs::write(&existing_index, b"existing index")?;

        assert!(build_index(&profile, RebuildReason::Forced).is_err());
        assert_eq!(fs::read(existing_index)?, b"existing index");
        Ok(())
    }
}
