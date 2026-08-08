//! Data types and small utilities shared across the replay paths.
//!
//! Single-source and merged replay share the frame table, merged identity
//! newtypes, replay options, and progress plumbing defined here.

use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::rc::Rc;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use chronon_formats::collectors::binary_format::StatusFlags;
use chronon_unwind::FrameInfo;
use chronon_unwind::ThreadStatus;

use crate::cli::collector_factory::ReplayOptions;
use crate::cli::output::CliDiagnostic;

const REPLAY_PROGRESS_FLUSH_INTERVAL: u64 = 4_096;

pub(super) fn validate_replay_output_path<'a>(
    output: &Path,
    inputs: impl IntoIterator<Item = &'a Path>,
) -> Result<(), CliDiagnostic> {
    let Some(output_identity) =
        file_identity(output).map_err(|error| replay_output_identity_diagnostic(output, &error))?
    else {
        return Ok(());
    };

    for input in inputs {
        let input_identity = file_identity(input)
            .map_err(|error| replay_output_identity_diagnostic(input, &error))?;
        if input_identity.as_ref() == Some(&output_identity) {
            return Err(
                CliDiagnostic::error("Chronon won't overwrite a replay input.")
                    .detail(format!(
                        "The output path `{}` refers to the input profile `{}`.",
                        output.display(),
                        input.display()
                    ))
                    .fix("Choose a different output with `--output` (`-o`)."),
            );
        }
    }

    Ok(())
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;

    match path.metadata() {
        Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> io::Result<Option<std::path::PathBuf>> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn replay_output_identity_diagnostic(path: &Path, error: &io::Error) -> CliDiagnostic {
    CliDiagnostic::error("Chronon couldn't inspect a replay path.")
        .cause(format!("{}: {error}", path.display()))
        .fix("Check that the path is accessible, then retry.")
}

/// Whole-profile frame table, owned by a `MergeSource` for the duration of
/// replay. `Box<[T]>` because it never grows once built and we want owned-
/// without-capacity semantics.
pub(super) type FrameTable = Box<[ReplayFrame]>;

#[derive(Default)]
pub(in crate::cli) struct MergeReplayOptions {
    pub(in crate::cli) downsample_stride: Option<NonZeroUsize>,
    pub(in crate::cli) collector: ReplayOptions,
}

/// Identifies a group of sources that share a real PID namespace; sources from
/// different groups get synthetic PIDs assigned to keep collisions out of the
/// merged output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct IdentityGroup(pub(super) usize);

/// PID written into the merged output. Only [`super::merge::MergeIdentityNamespaces::maybe_map_pid`]
/// can mint one, so it can't be swapped with a raw source PID at a call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct OutputPid(pub(super) i32);

#[derive(Clone)]
pub(super) enum ReplayFrame {
    Python(FrameInfo),
    Native(ReplayNativeFrame),
}

#[derive(Clone)]
pub(super) struct ReplayNativeFrame {
    pub(super) func_name: Rc<str>,
    pub(super) file_or_module: Rc<str>,
    pub(super) line: Option<u32>,
    pub(super) column: Option<u32>,
    pub(super) kind: chronon_unwind::NativeFrameKind,
}

pub(super) struct ReplayProgress<'a> {
    pb: Option<&'a ProgressBar>,
    pending: u64,
}

impl<'a> ReplayProgress<'a> {
    pub(super) fn new(pb: Option<&'a ProgressBar>) -> Self {
        Self { pb, pending: 0 }
    }

    pub(super) fn inc(&mut self, count: u64) {
        self.pending = self.pending.saturating_add(count);
        if self.pending >= REPLAY_PROGRESS_FLUSH_INTERVAL {
            self.flush();
        }
    }

    pub(super) fn flush(&mut self) {
        if self.pending == 0 {
            return;
        }
        if let Some(pb) = self.pb {
            pb.inc(self.pending);
        }
        self.pending = 0;
    }
}

pub(super) fn new_replay_progress_bar(total: u64) -> ProgressBar {
    let pb = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
    if let Ok(style) = ProgressStyle::with_template(
            "  {bar:40.cyan/bright.black} {percent:>3}% \u{2502} {human_pos}/{human_len} samples \u{2502} {per_sec:.dim} \u{2502} eta {eta}",
        )
    {
        pb.set_style(style.progress_chars("\u{2588}\u{2592}\u{2591}"));
    }
    pb.enable_steady_tick(std::time::Duration::from_millis(100));
    pb
}

pub(super) fn statusflags_to_threadstatus(flags: StatusFlags) -> ThreadStatus {
    ThreadStatus::from_bits_truncate(flags.bits() as u32)
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ReplayError {
    #[error("failed to read replay record: {0}")]
    Profile(#[source] chronon_formats::collectors::binary_format::Error),
    #[error("replay collector failed: {0}")]
    Collector(#[source] std::io::Error),
    #[error("ran out of synthetic process IDs for merged replay")]
    SyntheticProcessIdsExhausted,
}

impl From<chronon_formats::collectors::binary_format::Error> for ReplayError {
    fn from(error: chronon_formats::collectors::binary_format::Error) -> Self {
        Self::Profile(error)
    }
}

impl From<std::io::Error> for ReplayError {
    fn from(error: std::io::Error) -> Self {
        Self::Collector(error)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::validate_replay_output_path;
    #[test]
    fn replay_rejects_an_aliased_input() {
        let temp_dir = TempDir::new().expect("tempdir");
        let input = temp_dir.path().join("profile.bin");
        let alias = temp_dir.path().join("alias.bin");
        std::fs::write(&input, b"profile contents").expect("write input");
        std::fs::hard_link(&input, &alias).expect("create hard link");

        let error = validate_replay_output_path(&alias, std::iter::once(input.as_path()))
            .expect_err("replay must not overwrite an aliased input");
        assert_eq!(error.to_string(), "Chronon won't overwrite a replay input.");
    }

    #[cfg(unix)]
    #[test]
    fn replay_preserves_output_identity_errors() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().expect("tempdir");
        let output = temp_dir.path().join("loop");
        symlink(&output, &output).expect("create symlink loop");
        let expected_error = output.metadata().expect_err("symlink loop must fail");

        let error = validate_replay_output_path(&output, std::iter::empty())
            .expect_err("identity errors must not be treated as absent paths");
        assert_eq!(error.to_string(), "Chronon couldn't inspect a replay path.");
        let expected_cause = format!("{}: {expected_error}", output.display());
        assert!(miette::Diagnostic::related(&error)
            .expect("identity error must be retained as a related diagnostic")
            .any(|related| related.to_string() == expected_cause));
    }
}
