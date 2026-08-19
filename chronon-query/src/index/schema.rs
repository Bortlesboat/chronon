use anyhow::Result;
use rusqlite::{Connection, Transaction};

pub(crate) fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE frame(
            frame_id INTEGER PRIMARY KEY,
            kind TEXT NOT NULL,
            file TEXT NOT NULL,
            function TEXT NOT NULL,
            line INTEGER NOT NULL,
            end_line INTEGER NOT NULL,
            column INTEGER NOT NULL,
            end_column INTEGER NOT NULL,
            opcode INTEGER,
            label TEXT NOT NULL
        );
        CREATE TABLE stack(
            stack_id INTEGER PRIMARY KEY,
            depth INTEGER NOT NULL,
            root_frame_id INTEGER,
            leaf_frame_id INTEGER
        );
        CREATE TABLE stack_frame(
            stack_id INTEGER NOT NULL,
            depth_from_root INTEGER NOT NULL,
            frame_id INTEGER NOT NULL,
            PRIMARY KEY(stack_id, depth_from_root)
        );
        CREATE TABLE stack_contains_frame(
            stack_id INTEGER NOT NULL,
            frame_id INTEGER NOT NULL,
            PRIMARY KEY(stack_id, frame_id)
        );
        CREATE TABLE stack_edge(
            stack_id INTEGER NOT NULL,
            parent_frame_id INTEGER NOT NULL,
            child_frame_id INTEGER NOT NULL,
            PRIMARY KEY(stack_id, parent_frame_id, child_frame_id)
        );
        CREATE TABLE sample_run(
            run_id INTEGER PRIMARY KEY,
            start_ts_us INTEGER NOT NULL,
            start_rel_us INTEGER NOT NULL,
            last_ts_us INTEGER NOT NULL,
            last_rel_us INTEGER NOT NULL,
            interval_us INTEGER NOT NULL,
            sample_count INTEGER NOT NULL,
            process_id INTEGER NOT NULL,
            thread_id INTEGER NOT NULL,
            status_bits INTEGER NOT NULL,
            stack_id INTEGER NOT NULL
        );
        CREATE TABLE frame_bucket(
            bucket_us INTEGER NOT NULL,
            bucket_start_us INTEGER NOT NULL,
            thread_id INTEGER NOT NULL,
            process_id INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('self', 'cumulative')),
            frame_id INTEGER NOT NULL,
            samples INTEGER NOT NULL,
            PRIMARY KEY(bucket_us, bucket_start_us, thread_id, process_id, kind, frame_id)
        );
        CREATE TABLE sample_bucket(
            bucket_us INTEGER NOT NULL,
            bucket_start_us INTEGER NOT NULL,
            thread_id INTEGER NOT NULL,
            process_id INTEGER NOT NULL,
            samples INTEGER NOT NULL,
            PRIMARY KEY(bucket_us, bucket_start_us, thread_id, process_id)
        );
        CREATE TABLE edge_bucket(
            bucket_us INTEGER NOT NULL,
            bucket_start_us INTEGER NOT NULL,
            thread_id INTEGER NOT NULL,
            process_id INTEGER NOT NULL,
            parent_frame_id INTEGER NOT NULL,
            child_frame_id INTEGER NOT NULL,
            samples INTEGER NOT NULL,
            PRIMARY KEY(
                bucket_us, bucket_start_us, thread_id, process_id,
                parent_frame_id, child_frame_id
            )
        );
        CREATE TABLE thread(
            thread_id INTEGER NOT NULL,
            process_id INTEGER NOT NULL,
            sample_count INTEGER NOT NULL,
            first_rel_us INTEGER NOT NULL,
            last_rel_us INTEGER NOT NULL,
            end_rel_us INTEGER NOT NULL,
            PRIMARY KEY(thread_id, process_id)
        );
        ",
    )?;
    Ok(())
}

pub(crate) fn create_indexes(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "
        CREATE INDEX sample_run_start_idx ON sample_run(start_rel_us);
        CREATE INDEX sample_run_last_idx ON sample_run(last_rel_us);
        CREATE INDEX sample_run_thread_start_idx ON sample_run(thread_id, start_rel_us);
        CREATE INDEX sample_run_thread_last_idx ON sample_run(thread_id, last_rel_us);
        CREATE INDEX sample_run_stream_start_idx ON sample_run(process_id, thread_id, start_rel_us);
        CREATE INDEX sample_run_stream_last_idx ON sample_run(process_id, thread_id, last_rel_us);
        CREATE INDEX sample_run_stack_start_idx ON sample_run(stack_id, start_rel_us);
        CREATE INDEX sample_run_status_start_idx ON sample_run(status_bits, start_rel_us);
        CREATE INDEX frame_bucket_kind_range_idx ON frame_bucket(kind, bucket_us, bucket_start_us, frame_id, samples);
        CREATE INDEX frame_bucket_thread_kind_range_idx ON frame_bucket(thread_id, kind, bucket_us, bucket_start_us, frame_id, samples);
        CREATE INDEX frame_bucket_stream_kind_range_idx ON frame_bucket(process_id, thread_id, kind, bucket_us, bucket_start_us, frame_id, samples);
        CREATE INDEX frame_bucket_frame_scope_idx ON frame_bucket(frame_id, kind, bucket_us, bucket_start_us, samples);
        CREATE INDEX frame_bucket_frame_thread_scope_idx ON frame_bucket(frame_id, thread_id, kind, bucket_us, bucket_start_us, samples);
        CREATE INDEX frame_bucket_frame_stream_scope_idx ON frame_bucket(frame_id, process_id, thread_id, kind, bucket_us, bucket_start_us, samples);
        CREATE INDEX sample_bucket_range_idx ON sample_bucket(bucket_us, bucket_start_us, samples);
        CREATE INDEX sample_bucket_thread_range_idx ON sample_bucket(thread_id, bucket_us, bucket_start_us, samples);
        CREATE INDEX sample_bucket_stream_range_idx ON sample_bucket(process_id, thread_id, bucket_us, bucket_start_us, samples);
        CREATE INDEX edge_bucket_parent_range_idx ON edge_bucket(parent_frame_id, bucket_us, bucket_start_us, child_frame_id, samples);
        CREATE INDEX edge_bucket_child_range_idx ON edge_bucket(child_frame_id, bucket_us, bucket_start_us, parent_frame_id, samples);
        CREATE INDEX edge_bucket_thread_parent_range_idx ON edge_bucket(parent_frame_id, thread_id, bucket_us, bucket_start_us, child_frame_id, samples);
        CREATE INDEX edge_bucket_thread_child_range_idx ON edge_bucket(child_frame_id, thread_id, bucket_us, bucket_start_us, parent_frame_id, samples);
        CREATE INDEX edge_bucket_stream_parent_range_idx ON edge_bucket(parent_frame_id, process_id, thread_id, bucket_us, bucket_start_us, child_frame_id, samples);
        CREATE INDEX edge_bucket_stream_child_range_idx ON edge_bucket(child_frame_id, process_id, thread_id, bucket_us, bucket_start_us, parent_frame_id, samples);
        CREATE INDEX stack_contains_frame_idx ON stack_contains_frame(frame_id, stack_id);
        CREATE INDEX stack_edge_parent_idx ON stack_edge(parent_frame_id, child_frame_id, stack_id);
        CREATE INDEX stack_edge_child_idx ON stack_edge(child_frame_id, parent_frame_id, stack_id);
        CREATE INDEX stack_leaf_idx ON stack(leaf_frame_id);
        CREATE INDEX frame_function_idx ON frame(function);
        CREATE INDEX frame_file_line_idx ON frame(file, line);
        ",
    )?;
    Ok(())
}
