//! Manages the process-wide GSYM cache and its restricted conversion workers.

use chronon_native_engine::{
    debug_directories_from_environment, debuginfod_cache_directory, GsymBuildOutcome,
    GsymBuildQueue, GsymBuildRequest, GsymCacheRequest, GsymCacheSession, NativeSymbolizationMode,
};
use chronon_suspend::ProcessExit;
use gsym::convert::{ConversionOptions, ElfConverter};
use gsym_cache::{
    BuildId, ByteLimit, Cache, CacheEpoch, EntryLimit, FailureKind, PopulationOutcome, PrunePolicy,
    MAX_FAILURE_TTL,
};
use rustix::process::{Resource, Rlimit, Signal};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::profiler::run::lifecycle::{kill_child, wait_for_child_exit};

const CACHE_EPOCH: CacheEpoch = CacheEpoch::new(1);
const CACHE_ENV: &str = "CHRONON_GSYM_CACHE_DIR";
const DEFAULT_CACHE_ENV: Option<&str> = option_env!("CHRONON_DEFAULT_GSYM_CACHE_DIR");
const HIDDEN_WORKER_COMMAND: &str = "__chronon-gsym-worker";
const QUEUE_CAPACITY: usize = 256;
const WORKER_TIMEOUT: Duration = Duration::from_secs(120);
const BUSY_WAIT: Duration = Duration::from_secs(30);
const BUSY_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_CACHE_ENTRIES: u64 = 10_000;
const MAX_WORKER_ADDRESS_SPACE: u64 = 4 * 1024 * 1024 * 1024;
const MAX_WORKER_OUTPUT: u64 = 4 * 1024 * 1024 * 1024;
const MAX_WORKER_CPU_SECONDS: u64 = 90;
const MISSING_DEBUG_TTL: Duration = Duration::from_secs(5 * 60);
const PRUNE_INTERVAL: u64 = 64;
const PRUNE_BYTES: u64 = 512 * 1024 * 1024;

type WorkerResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

static START_ATTEMPTED: OnceLock<()> = OnceLock::new();

/// Install the process-wide cache session when full symbolization needs it.
///
/// Startup is attempted once. A failed attempt is not retried in the same
/// process because callers may already have started symbolization without it.
pub fn start_for(mode: NativeSymbolizationMode, generate: bool) {
    if mode == NativeSymbolizationMode::Full {
        START_ATTEMPTED.get_or_init(|| start_inner(generate));
    }
}

fn start_inner(generate: bool) {
    let cache = match cache_from_environment() {
        Ok(cache) => cache,
        Err(error) => {
            if generate {
                tracing::warn!(target: "chronon::gsym_cache", %error, "GSYM cache is unavailable");
            } else {
                // Cached symbols are optional unless generation was requested.
                tracing::debug!(target: "chronon::gsym_cache", %error, "GSYM cache is unavailable");
            }
            return;
        }
    };
    let session = if generate {
        let Some(capacity) = NonZeroUsize::new(QUEUE_CAPACITY) else {
            tracing::error!(target: "chronon::profiler::gsym_cache", "GSYM worker queue capacity must be nonzero");
            return;
        };
        let (session, queue) = GsymCacheSession::new(cache, capacity);
        if let Err(error) = std::thread::Builder::new()
            .name("chronon-gsym".into())
            .spawn(move || run_scheduler(queue))
        {
            tracing::warn!(target: "chronon::gsym_cache", %error, "could not start the GSYM cache worker");
            return;
        }
        session
    } else {
        GsymCacheSession::read_only(cache)
    };
    if session.install().is_err() {
        tracing::debug!(target: "chronon::gsym_cache", "a GSYM cache session is already installed");
    }
}

fn cache_from_environment() -> gsym_cache::Result<Cache> {
    let root = cache_root_override(std::env::var_os(CACHE_ENV), DEFAULT_CACHE_ENV);
    match root {
        Some(root) => Cache::open(root, CACHE_EPOCH),
        None => Cache::open_xdg("chronon", CACHE_EPOCH),
    }
}

fn cache_root_override(runtime: Option<OsString>, built_in: Option<&str>) -> Option<OsString> {
    runtime
        .filter(|value| !value.is_empty())
        .or_else(|| built_in.filter(|value| !value.is_empty()).map(Into::into))
}

/// Serialize conversion workers and coalesce cache bookkeeping between builds.
fn run_scheduler(queue: GsymBuildQueue) {
    let mut prune_attempted = false;
    let mut publications_since_prune = 0_u64;
    let mut bytes_since_prune = 0_u64;
    while let Ok(request) = queue.recv() {
        let request = match request {
            GsymCacheRequest::Build(request) => request,
            GsymCacheRequest::RecordAccess => {
                record_pending_access(&queue);
                continue;
            }
        };
        // Pruning can scan the whole cache. Run it once at startup, then after
        // enough successful publications or published bytes have accumulated.
        let should_prune = !prune_attempted
            || publications_since_prune >= PRUNE_INTERVAL
            || bytes_since_prune >= PRUNE_BYTES;
        let published_bytes = run_conversion_child(queue.cache(), &request, should_prune);
        let outcome = if published_bytes.is_some() {
            GsymBuildOutcome::Published
        } else {
            GsymBuildOutcome::Failed
        };
        queue.finish(request, outcome);
        record_pending_access(&queue);
        if should_prune {
            prune_attempted = true;
            publications_since_prune = 0;
            bytes_since_prune = 0;
        }
        if let Some(bytes) = published_bytes {
            publications_since_prune = publications_since_prune.saturating_add(1);
            bytes_since_prune = bytes_since_prune.saturating_add(bytes);
        }
    }
}

fn record_pending_access(queue: &GsymBuildQueue) {
    // Access notifications are coalesced by build ID. Recheck each entry so a
    // notification cannot recreate metadata for an entry removed by pruning.
    for build_id in queue.take_pending_access() {
        if queue.cache().lookup(&build_id).ok().flatten().is_some() {
            drop(queue.cache().record_access(&build_id));
        }
    }
}

/// Convert one image in a child process with bounded CPU, memory, and output.
fn run_conversion_child(
    cache: &Cache,
    request: &GsymBuildRequest,
    should_prune: bool,
) -> Option<u64> {
    let started = Instant::now();
    let mut command = Command::new("/proc/self/exe");
    command
        .arg(HIDDEN_WORKER_COMMAND)
        .arg(cache.root())
        .arg(request.build_id().to_string())
        .arg(request.image())
        .arg(std::process::id().to_string())
        .arg(u8::from(should_prune).to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            tracing::debug!(target: "chronon::gsym_cache", image = %request.image().display(), %error, "could not start GSYM conversion");
            return None;
        }
    };
    let exited_successfully = wait_for_child(&mut child, WORKER_TIMEOUT);
    let published_bytes = if exited_successfully {
        cache
            .lookup(request.build_id())
            .ok()
            .flatten()
            .map(|entry| entry.len())
    } else {
        record_resource_failure(cache, request.build_id());
        None
    };
    tracing::debug!(
        target: "chronon::gsym_cache",
        module = %request.image().display(),
        build_id = %request.build_id(),
        elapsed_ms = started.elapsed().as_millis(),
        success = published_bytes.is_some(),
        "GSYM conversion worker finished"
    );
    published_bytes
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> bool {
    match wait_for_child_exit(child, timeout) {
        Ok(Some(ProcessExit::Exited(0))) => true,
        Ok(_) => false,
        Err(_) => {
            kill_child(child);
            false
        }
    }
}

/// Run the hidden GSYM worker command before normal CLI parsing.
///
/// `None` means this invocation belongs to the public CLI. `Some` is the exit
/// code for a worker invocation and must be returned directly by `main`.
pub fn dispatch_hidden_worker() -> Option<ExitCode> {
    let mut arguments = std::env::args_os();
    let _program = arguments.next();
    if arguments.next().as_deref() != Some(OsStr::new(HIDDEN_WORKER_COMMAND)) {
        return None;
    }
    let result = worker_main(arguments.collect());
    if let Err(error) = result {
        eprintln!("chronon GSYM worker: {error}");
        return Some(ExitCode::FAILURE);
    }
    Some(ExitCode::SUCCESS)
}

fn worker_main(arguments: Vec<OsString>) -> WorkerResult<()> {
    let [root, build_id, image, parent_pid, should_prune]: [OsString; 5] =
        arguments.try_into().map_err(|_| {
            "invalid GSYM worker invocation: expected cache root, build ID, image, parent PID, and prune flag"
        })?;
    let parent_pid = parent_pid
        .to_str()
        .ok_or("parent PID is not UTF-8")?
        .parse::<u32>()?;
    let should_prune = match should_prune.to_str() {
        Some("0") => false,
        Some("1") => true,
        _ => return Err("prune flag must be 0 or 1".into()),
    };
    configure_worker(parent_pid)?;
    let build_id = build_id
        .to_str()
        .ok_or("build ID is not UTF-8")?
        .parse::<BuildId>()?;
    populate(
        &Cache::open(root, CACHE_EPOCH)?,
        &build_id,
        Path::new(&image),
        should_prune,
    )
}

fn configure_worker(expected_parent: u32) -> WorkerResult<()> {
    rustix::process::nice(19)?;
    rustix::process::set_parent_process_death_signal(Some(Signal::TERM))?;
    let actual_parent =
        rustix::process::getppid().and_then(|pid| u32::try_from(pid.as_raw_nonzero().get()).ok());
    // The parent-death signal has a race between fork and prctl. Checking the
    // recorded parent closes that gap before expensive conversion starts.
    if actual_parent != Some(expected_parent) {
        return Err("GSYM worker parent exited during startup".into());
    }
    cap_resource(Resource::Core, 0)?;
    cap_resource(Resource::Cpu, MAX_WORKER_CPU_SECONDS)?;
    cap_resource(Resource::As, MAX_WORKER_ADDRESS_SPACE)?;
    cap_resource(Resource::Fsize, MAX_WORKER_OUTPUT)?;
    Ok(())
}

fn cap_resource(resource: Resource, limit: u64) -> std::io::Result<()> {
    Ok(rustix::process::setrlimit(
        resource,
        tightened_limit(rustix::process::getrlimit(resource), limit),
    )?)
}

/// Lower both sides of an inherited resource limit without raising either one.
fn tightened_limit(current: Rlimit, requested: u64) -> Rlimit {
    let maximum = current
        .maximum
        .map_or(requested, |maximum| maximum.min(requested));
    Rlimit {
        current: Some(
            current
                .current
                .map_or(maximum, |current| current.min(maximum)),
        ),
        maximum: Some(maximum),
    }
}

/// Acquire one cache population lease, convert the image, and publish atomically.
fn populate(
    cache: &Cache,
    build_id: &BuildId,
    image: &Path,
    should_prune: bool,
) -> WorkerResult<()> {
    if should_prune {
        prune(cache);
    }
    // A separate profiler may own the lease. Wait for its publication instead
    // of starting duplicate work, but do not block this worker indefinitely.
    let deadline = Instant::now() + BUSY_WAIT;
    let population = loop {
        match cache.try_begin_population(build_id)? {
            PopulationOutcome::Present(_) => {
                return Ok(());
            }
            PopulationOutcome::Suppressed(_) => return Ok(()),
            PopulationOutcome::Acquired(population) => break population,
            PopulationOutcome::Busy if Instant::now() < deadline => {
                std::thread::sleep(BUSY_POLL_INTERVAL);
            }
            PopulationOutcome::Busy => return Err("timed out waiting to populate GSYM".into()),
        }
    };
    let report = match converter().convert_path(image) {
        Ok(report) => report,
        Err(error) => {
            let (kind, lifetime) = conversion_failure(&error);
            population.record_failure_for(kind, lifetime)?;
            return Err(error.into());
        }
    };
    if report.stats.dwarf_functions == 0 {
        population.record_failure_for(FailureKind::MissingInput, MISSING_DEBUG_TTL)?;
        return Err("conversion found no DWARF functions".into());
    }
    // The population writer owns the temporary entry. Only publish after the
    // complete GSYM payload has been written successfully.
    let mut writer = population.into_writer()?;
    if let Err(error) = report.builder.write_to(&mut writer) {
        let (kind, lifetime) = conversion_failure(&error);
        writer.record_failure_for(kind, lifetime)?;
        return Err(error.into());
    }
    drop(writer.publish()?.into_entry());
    Ok(())
}

fn converter() -> ElfConverter {
    let options = ConversionOptions {
        debug_directories: debug_directories_from_environment(),
        debuginfod_cache: debuginfod_cache_directory(),
        ..ConversionOptions::default()
    };
    ElfConverter::new(options)
}

fn conversion_failure(error: &gsym::Error) -> (FailureKind, Duration) {
    match error {
        gsym::Error::Io(_) | gsym::Error::IoAtPath { .. } => {
            (FailureKind::TransientIo, Duration::from_secs(30))
        }
        gsym::Error::NotElf { .. } => (FailureKind::UnsupportedInput, MAX_FAILURE_TTL),
        _ => (FailureKind::MalformedInput, MAX_FAILURE_TTL),
    }
}

fn record_resource_failure(cache: &Cache, build_id: &BuildId) {
    if let Ok(PopulationOutcome::Acquired(population)) = cache.try_begin_population(build_id) {
        drop(
            population
                .record_failure_for(FailureKind::ResourceExhausted, Duration::from_secs(10 * 60)),
        );
    }
}

fn prune(cache: &Cache) {
    let Some(bytes) = ByteLimit::new(MAX_CACHE_BYTES) else {
        tracing::error!(target: "chronon::profiler::gsym_cache", "GSYM cache byte limit must be nonzero");
        return;
    };
    let Some(entries) = EntryLimit::new(MAX_CACHE_ENTRIES) else {
        tracing::error!(target: "chronon::profiler::gsym_cache", "GSYM cache entry limit must be nonzero");
        return;
    };
    let policy = PrunePolicy::new(bytes).max_entries(entries);
    if let Err(error) = cache.prune(policy) {
        tracing::debug!(target: "chronon::gsym_cache", %error, "GSYM cache pruning failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_cache_root_precedes_the_built_in_default() {
        assert_eq!(
            cache_root_override(Some("/runtime".into()), Some("/built-in")),
            Some("/runtime".into())
        );
        assert_eq!(
            cache_root_override(Some(OsString::new()), Some("/built-in")),
            Some("/built-in".into())
        );
        assert_eq!(cache_root_override(None, Some("")), None);
    }

    #[test]
    fn worker_limits_never_raise_inherited_limits() {
        assert_eq!(
            tightened_limit(
                Rlimit {
                    current: Some(1),
                    maximum: Some(8),
                },
                4,
            ),
            Rlimit {
                current: Some(1),
                maximum: Some(4),
            }
        );
        assert_eq!(
            tightened_limit(
                Rlimit {
                    current: None,
                    maximum: None,
                },
                4,
            ),
            Rlimit {
                current: Some(4),
                maximum: Some(4),
            }
        );
    }
}
