use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::str::FromStr;

#[cfg(test)]
use anyhow::bail;
use anyhow::Result;
use chronon_query::{
    callees, callers, diff, ensure_index, manifest, parse_time_spec, rebuild_index, sql_query,
    stacks, summary, timeline, top, windows, FrameId, NativeThreadId, ProfileProcessId, QueryScope,
    StackFilter, StackId, ThreadScope, TimeRange, TopSort,
};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;

const MIN_OUTPUT_BUDGET: usize = 18;

#[derive(Clone, Copy, Debug)]
struct OutputBudget(usize);

#[derive(Debug, thiserror::Error)]
enum OutputBudgetError {
    #[error("invalid byte budget {input:?}: {source}")]
    Parse {
        input: String,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("byte budget must be at least {minimum}, got {actual}")]
    TooSmall { minimum: usize, actual: usize },
}

impl OutputBudget {
    fn get(self) -> usize {
        self.0
    }
}

impl FromStr for OutputBudget {
    type Err = OutputBudgetError;

    fn from_str(input: &str) -> std::result::Result<Self, Self::Err> {
        let value = input
            .parse::<usize>()
            .map_err(|source| OutputBudgetError::Parse {
                input: input.to_string(),
                source,
            })?;
        if value < MIN_OUTPUT_BUDGET {
            return Err(OutputBudgetError::TooSmall {
                minimum: MIN_OUTPUT_BUDGET,
                actual: value,
            });
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Copy, Debug)]
enum JsonFormat {
    Compact,
    Pretty,
}

impl JsonFormat {
    fn serialize(self, value: &serde_json::Value) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Compact => serde_json::to_vec(value),
            Self::Pretty => serde_json::to_vec_pretty(value),
        }
    }
}

#[derive(Parser)]
#[command(name = "chronon-query")]
#[command(about = "LLM-oriented query prototype for Chronon binary profiles")]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Pretty-print JSON instead of compact JSON.
    #[arg(long, global = true)]
    pretty: bool,

    /// Maximum JSON bytes to return before replacing the response with a compact budget error.
    #[arg(long, global = true, default_value = "200000")]
    budget: OutputBudget,
}

#[derive(Args)]
struct ScopeArgs {
    #[arg(long)]
    from: Option<String>,
    #[arg(long)]
    to: Option<String>,
    #[command(flatten)]
    stream: StreamArgs,
}

#[derive(Args)]
struct StreamArgs {
    #[arg(long)]
    thread: Option<u64>,
    #[arg(long, requires = "thread")]
    process: Option<u32>,
}

#[derive(Subcommand)]
enum Command {
    /// Build or rebuild the sidecar SQLite index.
    Index {
        profile: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Describe the LLM-safe command surface.
    Manifest { profile: Option<PathBuf> },
    /// Return a compact profile overview and suggested follow-up commands.
    Summary { profile: PathBuf },
    /// Return top self or cumulative frames for an optional temporal/thread scope.
    Top {
        profile: PathBuf,
        #[arg(long, value_enum, default_value_t = SortArg::Cumulative)]
        sort: SortArg,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "20")]
        limit: NonZeroUsize,
    },
    /// Return immediate callers of a frame handle.
    Callers {
        profile: PathBuf,
        #[arg(long)]
        frame: FrameId,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "20")]
        limit: NonZeroUsize,
    },
    /// Return immediate callees of a frame handle.
    Callees {
        profile: PathBuf,
        #[arg(long)]
        frame: FrameId,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "20")]
        limit: NonZeroUsize,
    },
    /// Return representative stacks for an optional frame/time/thread scope.
    Stacks {
        profile: PathBuf,
        #[arg(long)]
        contains: Option<FrameId>,
        #[arg(long, conflicts_with = "contains")]
        stack: Option<StackId>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "10")]
        limit: NonZeroUsize,
    },
    /// Return sample counts grouped into temporal buckets.
    Timeline {
        profile: PathBuf,
        #[arg(long, default_value = "100ms")]
        bucket: String,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "200")]
        limit: NonZeroUsize,
    },
    /// Return top frames per temporal bucket for phase discovery.
    Windows {
        profile: PathBuf,
        #[arg(long, default_value = "10s")]
        bucket: String,
        #[arg(long, value_enum, default_value_t = SortArg::SelfTime)]
        sort: SortArg,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long, default_value = "3")]
        top: NonZeroUsize,
        #[arg(long, default_value = "50")]
        limit: NonZeroUsize,
    },
    /// Diff cumulative frames between two temporal windows.
    Diff {
        profile: PathBuf,
        #[arg(long)]
        a: TimeRange,
        #[arg(long)]
        b: TimeRange,
        #[command(flatten)]
        stream: StreamArgs,
        #[arg(long, default_value = "20")]
        limit: NonZeroUsize,
    },
    /// Run a capped read-only SELECT/WITH query against the sidecar index.
    Sql {
        profile: PathBuf,
        query: String,
        #[arg(long, default_value = "50")]
        max_rows: NonZeroUsize,
        #[arg(long, default_value = "50000")]
        max_bytes: NonZeroUsize,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SortArg {
    SelfTime,
    Cumulative,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let value = match cli.command {
        Command::Index { profile, force } => {
            let report = if force {
                rebuild_index(&profile)?
            } else {
                ensure_index(&profile)?
            };
            json!(report)
        }
        Command::Manifest { profile } => manifest(profile.as_deref())?,
        Command::Summary { profile } => summary(&profile, cli.budget.get())?,
        Command::Top {
            profile,
            sort,
            scope,
            limit,
        } => top(&profile, sort.into(), &scope.resolve()?, limit)?,
        Command::Callers {
            profile,
            frame,
            scope,
            limit,
        } => callers(&profile, frame, &scope.resolve()?, limit)?,
        Command::Callees {
            profile,
            frame,
            scope,
            limit,
        } => callees(&profile, frame, &scope.resolve()?, limit)?,
        Command::Stacks {
            profile,
            contains,
            stack,
            scope,
            limit,
        } => {
            let filter = contains
                .map(StackFilter::Contains)
                .or_else(|| stack.map(StackFilter::Stack));
            stacks(&profile, filter, &scope.resolve()?, limit)?
        }
        Command::Timeline {
            profile,
            bucket,
            scope,
            limit,
        } => timeline(
            &profile,
            parse_time_spec(&bucket)?,
            &scope.resolve()?,
            limit,
        )?,
        Command::Windows {
            profile,
            bucket,
            sort,
            scope,
            top,
            limit,
        } => windows(
            &profile,
            parse_time_spec(&bucket)?,
            sort.into(),
            &scope.resolve()?,
            top,
            limit,
        )?,
        Command::Diff {
            profile,
            a,
            b,
            stream,
            limit,
        } => diff(&profile, &a, &b, stream.resolve()?, limit)?,
        Command::Sql {
            profile,
            query,
            max_rows,
            max_bytes,
        } => sql_query(&profile, &query, max_rows, max_bytes)?,
    };
    let format = if cli.pretty {
        JsonFormat::Pretty
    } else {
        JsonFormat::Compact
    };
    print_json(value, format, cli.budget)
}

impl From<SortArg> for TopSort {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::SelfTime => TopSort::SelfTime,
            SortArg::Cumulative => TopSort::Cumulative,
        }
    }
}

impl ScopeArgs {
    fn resolve(&self) -> Result<QueryScope> {
        let from_us = self.from.as_deref().map(parse_time_spec).transpose()?;
        let to_us = self.to.as_deref().map(parse_time_spec).transpose()?;
        Ok(QueryScope::new(from_us, to_us, self.stream.resolve()?)?)
    }
}

impl StreamArgs {
    fn resolve(&self) -> Result<Option<ThreadScope>> {
        let Some(thread_id) = self.thread else {
            return Ok(None);
        };
        let thread_id = NativeThreadId::try_from(thread_id)?;
        Ok(Some(match self.process {
            Some(process_id) => ThreadScope::Stream {
                process_id: ProfileProcessId::try_from(process_id)?,
                thread_id,
            },
            None => ThreadScope::Thread(thread_id),
        }))
    }
}

fn print_json(value: serde_json::Value, format: JsonFormat, budget: OutputBudget) -> Result<()> {
    let bytes = render_json(&value, format, budget)?;
    let stdout = io::stdout();
    let mut output = stdout.lock();
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    Ok(())
}

fn render_json(
    value: &serde_json::Value,
    format: JsonFormat,
    budget: OutputBudget,
) -> Result<Vec<u8>> {
    let bytes = format.serialize(value)?;
    if bytes.len() <= budget.get() {
        return Ok(bytes);
    }

    let fallback = json!({
        "summary": "Response exceeded the requested JSON byte budget.",
        "truncated": true,
        "budget_exceeded": true,
        "budget": {
            "max_bytes": budget.get(),
            "actual_bytes": bytes.len()
        },
        "next_actions": [
            "rerun with a smaller --limit",
            "increase --budget if the larger response is intentional"
        ]
    });
    let fallback = format.serialize(&fallback)?;
    if fallback.len() <= budget.get() {
        return Ok(fallback);
    }

    let minimal = serde_json::to_vec(&json!({ "truncated": true }))?;
    debug_assert_eq!(minimal.len(), MIN_OUTPUT_BUDGET);
    debug_assert!(minimal.len() <= budget.get());
    Ok(minimal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_fallback_never_exceeds_the_requested_size() -> Result<()> {
        let value = json!({ "payload": "x".repeat(1_000) });
        let rendered = render_json(&value, JsonFormat::Compact, OutputBudget::from_str("64")?)?;
        assert_eq!(rendered, br#"{"truncated":true}"#);
        assert_eq!(
            OutputBudget::from_str("1").unwrap_err().to_string(),
            "byte budget must be at least 18, got 1"
        );
        Ok(())
    }

    #[test]
    fn diff_accepts_thread_scope() -> Result<()> {
        let cli = Cli::try_parse_from([
            "chronon-query",
            "diff",
            "profile.bin",
            "--a",
            "0s..1s",
            "--b",
            "1s..2s",
            "--thread",
            "42",
            "--process",
            "100",
        ])?;
        let Command::Diff { stream, .. } = cli.command else {
            bail!("expected diff command");
        };
        assert_eq!(stream.thread, Some(42));
        assert_eq!(stream.process, Some(100));
        Ok(())
    }

    #[test]
    fn row_limits_must_be_nonzero() {
        let result = Cli::try_parse_from(["chronon-query", "top", "profile.bin", "--limit", "0"]);
        let error = match result {
            Ok(_) => panic!("zero limit should be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }
}
