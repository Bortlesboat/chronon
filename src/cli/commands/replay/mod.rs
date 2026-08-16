//! Replay command - convert a binary profile into different output formats.
//!
//! Reads a chronon binary profile file and replays samples through the same
//! collectors used by live profiling. The single-source path lives in
//! [`single`]; the multi-source merge path lives in [`merge`].

mod discovery;
mod merge;
mod progress;
mod single;

use std::io::{self, Write};

use crate::cli::output::{fatal_with, with_buffered_stdout, CliDiagnostic};
use crate::cli::ReplayArgs;

pub(in crate::cli) use crate::profiler::replay::MergeBundleOutcome;
pub(in crate::cli) use merge::{bundle_replay_diagnostic, run_merge_from_bundle, CliMergeProgress};

pub(crate) fn run(args: ReplayArgs) -> io::Result<()> {
    with_buffered_stdout(|out| run_inner(out, args))
}

fn run_inner(out: &mut impl Write, args: ReplayArgs) -> io::Result<()> {
    let ReplayArgs {
        inputs,
        format,
        output,
        opcodes,
        merge,
        merge_downsample,
        full_filenames,
        hide_importlib,
    } = args;
    if merge {
        self::merge::run_merged_cli(
            inputs,
            format,
            output,
            opcodes,
            merge_downsample,
            full_filenames,
            hide_importlib,
        );
        Ok(())
    } else {
        let [input] = inputs.as_slice() else {
            fatal_with(
                CliDiagnostic::error("`chronon replay` expects exactly one input unless `--merge` is set.")
                    .fix("Pass a single `.bin` or `.chronon` file, or add `--merge` to replay multiple files/directories."),
            );
        };
        single::run_single(
            out,
            input,
            format,
            output,
            opcodes,
            full_filenames,
            hide_importlib,
        )
    }
}
