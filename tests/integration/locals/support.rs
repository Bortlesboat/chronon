use super::super::support::*;
use chronon::UnwinderConfig;
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;

#[derive(Debug, Clone)]
pub(super) struct BoundValue {
    pub(super) name: String,
    pub(super) value: String,
}

type LocalBindings = Vec<BoundValue>;
type LocalsByFunction = HashMap<String, LocalBindings>;
pub(super) type LocalsByThread = Vec<LocalsByFunction>;
pub(super) type LocalFrameDataByFunction = HashMap<String, chronon_unwind::FrameLocals>;
pub(super) type LocalFrameDataByThread = Vec<LocalFrameDataByFunction>;

pub(super) fn assert_simple_roundtrip_locals(expected: &str, threads: LocalsByThread) {
    let frame_map = &threads[0];
    let first = frame_map.get("first_func").expect("first_func missing");
    let second = frame_map.get("second_func").expect("second_func missing");

    let local = binding_value(first, "the_local").expect("the_local missing");
    let arg = binding_value(second, "the_argument").expect("the_argument missing");
    assert_eq!(local, expected);
    assert_eq!(arg, expected);
}

pub(super) fn run_script_and_get_locals(script_body: &str, locals_enabled: bool) -> LocalsByThread {
    run_script_and_get_locals_with_frames(script_body, locals_enabled, &[])
}

pub(super) fn run_script_and_get_locals_with_frames(
    script_body: &str,
    locals_enabled: bool,
    required_frames: &[&str],
) -> LocalsByThread {
    run_script_and_get_locals_with_mode_and_frames(
        script_body,
        locals_enabled,
        chronon::LocalRenderMode::Normal,
        required_frames,
    )
}

pub(super) fn run_script_and_get_locals_with_mode_and_frames(
    script_body: &str,
    locals_enabled: bool,
    locals_mode: chronon::LocalRenderMode,
    required_frames: &[&str],
) -> LocalsByThread {
    run_script_and_get_frame_data_with_mode_and_frames(
        script_body,
        locals_enabled,
        locals_mode,
        required_frames,
    )
    .into_bindings()
}

pub(super) fn run_script_and_get_frame_data_with_frames(
    script_body: &str,
    locals_enabled: bool,
    required_frames: &[&str],
) -> LocalFrameDataByThread {
    run_script_and_get_frame_data_with_mode_and_frames(
        script_body,
        locals_enabled,
        chronon::LocalRenderMode::Normal,
        required_frames,
    )
}

pub(super) fn run_script_and_get_frame_data_with_mode_and_frames(
    script_body: &str,
    locals_enabled: bool,
    locals_mode: chronon::LocalRenderMode,
    required_frames: &[&str],
) -> LocalFrameDataByThread {
    let (fixture, _stream) = spawn_locals_script(script_body);

    collect_frame_data_from_process(
        fixture.pid(),
        locals_config(locals_enabled, locals_mode),
        required_frames,
    )
}

#[cfg(target_os = "linux")]
pub(super) fn run_script_and_get_locals_for_core(
    script_body: &str,
    locals_enabled: bool,
) -> Option<LocalsByThread> {
    run_script_and_get_locals_for_core_with_mode_and_frames(
        script_body,
        locals_enabled,
        chronon::LocalRenderMode::Normal,
        &[],
    )
}

#[cfg(target_os = "linux")]
fn run_script_and_get_locals_for_core_with_mode_and_frames(
    script_body: &str,
    locals_enabled: bool,
    locals_mode: chronon::LocalRenderMode,
    required_frames: &[&str],
) -> Option<LocalsByThread> {
    run_script_and_get_frame_data_for_core_with_mode_and_frames(
        script_body,
        locals_enabled,
        locals_mode,
        required_frames,
    )
    .map(LocalFrameDataByThreadExt::into_bindings)
}

#[cfg(target_os = "linux")]
fn run_script_and_get_frame_data_for_core_with_mode_and_frames(
    script_body: &str,
    locals_enabled: bool,
    locals_mode: chronon::LocalRenderMode,
    required_frames: &[&str],
) -> Option<LocalFrameDataByThread> {
    let (fixture, _stream) = spawn_locals_script(script_body);

    let core_path = generate_core_file(fixture.pid())?;

    let by_thread = collect_frame_data_from_core(
        &core_path,
        locals_config(locals_enabled, locals_mode),
        required_frames,
    );
    let _ = std::fs::remove_file(core_path);
    Some(by_thread)
}

#[cfg(target_os = "linux")]
pub(super) fn with_core_frame_data(
    script_body: &str,
    locals_enabled: bool,
    required_frames: &[&str],
    skip_label: &str,
    assert_locals: impl FnOnce(LocalFrameDataByThread),
) {
    let Some(threads) = run_script_and_get_frame_data_for_core_with_mode_and_frames(
        script_body,
        locals_enabled,
        chronon::LocalRenderMode::Normal,
        required_frames,
    ) else {
        eprintln!("Skipping {skip_label}: gcore unavailable");
        return;
    };
    assert_locals(threads);
}

#[cfg(target_os = "linux")]
pub(super) fn with_core_locals(
    script_body: &str,
    locals_enabled: bool,
    required_frames: &[&str],
    skip_label: &str,
    assert_locals: impl FnOnce(LocalsByThread),
) {
    with_core_locals_with_mode(
        script_body,
        locals_enabled,
        chronon::LocalRenderMode::Normal,
        required_frames,
        skip_label,
        assert_locals,
    );
}

#[cfg(target_os = "linux")]
pub(super) fn with_core_locals_with_mode(
    script_body: &str,
    locals_enabled: bool,
    locals_mode: chronon::LocalRenderMode,
    required_frames: &[&str],
    skip_label: &str,
    assert_locals: impl FnOnce(LocalsByThread),
) {
    let Some(threads) = run_script_and_get_locals_for_core_with_mode_and_frames(
        script_body,
        locals_enabled,
        locals_mode,
        required_frames,
    ) else {
        eprintln!("Skipping {skip_label}: gcore unavailable");
        return;
    };
    assert_locals(threads);
}

fn spawn_locals_script(script_body: &str) -> (PythonFixture, std::net::TcpStream) {
    let script = format!(
        r#"
import socket
import time
{script_body}
"#
    );
    spawn_ready_python_fixture(&script, b"ready").expect("Failed to receive ready signal")
}

fn locals_config(locals_enabled: bool, locals_mode: chronon::LocalRenderMode) -> UnwinderConfig {
    UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            locals: locals_enabled.then_some(locals_mode),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(super) fn simple_roundtrip_script(argument_literal: &str) -> String {
    format!(
        r#"
sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {{port}}))

def first_func():
    the_local = {argument_literal}
    second_func({argument_literal})

def second_func(the_argument):
    sock.sendall(b"ready")
    time.sleep(10_000)

first_func()
"#
    )
}

pub(super) fn binding_value<'a>(bindings: &'a [BoundValue], name: &str) -> Option<&'a str> {
    bindings
        .iter()
        .find(|b| b.name == name)
        .map(|b| b.value.as_str())
}

pub(super) fn render_plain(
    preview: &chronon_python_engine::preview::CapturedValue,
    width: usize,
) -> String {
    let mut formatter = crate::value_render::Formatter::new(false, 64 << 20, 64 << 20);
    let rendered = formatter.value(preview, width);
    assert!(
        !formatter.exhausted(),
        "test formatter allowance exhausted: {preview:?}"
    );
    rendered.styled
}

/// Render a named frame's binding at an unbounded width, so the returned string
/// reflects exactly what the engine captured with no CLI width-fitting. Used to
/// assert that `--locals=verbose` captures full values (no truncation markers).
pub(super) fn frame_binding_full(
    threads: &[LocalFrameDataByFunction],
    required_frames: &[&str],
    frame_name: &str,
    binding_name: &str,
) -> String {
    let data = frame_data(threads, required_frames, frame_name);
    let binding = data
        .variables()
        .iter()
        .find(|b| b.name().value.equals_str(binding_name))
        .unwrap_or_else(|| panic!("{binding_name} missing"));
    render_plain(binding.value(), usize::MAX)
}

pub(super) fn local_value<'a>(bindings: &'a [BoundValue], name: &str) -> &'a str {
    binding_value(bindings, name).unwrap_or_else(|| panic!("{name} missing"))
}

fn frame_map_with<'a, V>(
    threads: &'a [HashMap<String, V>],
    functions: &[&str],
) -> &'a HashMap<String, V> {
    threads
        .iter()
        .find(|frame_map| {
            functions
                .iter()
                .all(|function| frame_map.contains_key(*function))
        })
        .expect("expected thread with requested Python frames")
}

pub(super) fn frame_bindings<'a>(
    threads: &'a [LocalsByFunction],
    required_frames: &[&str],
    frame_name: &str,
) -> &'a [BoundValue] {
    frame_map_with(threads, required_frames)
        .get(frame_name)
        .map(Vec::as_slice)
        .unwrap_or_else(|| panic!("{frame_name} missing"))
}

pub(super) fn frame_data<'a>(
    threads: &'a [LocalFrameDataByFunction],
    required_frames: &[&str],
    frame_name: &str,
) -> &'a chronon_unwind::FrameLocals {
    frame_map_with(threads, required_frames)
        .get(frame_name)
        .unwrap_or_else(|| panic!("{frame_name} missing"))
}

pub(super) fn assert_contains<I, S>(value: &str, needles: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for needle in needles {
        let needle = needle.as_ref();
        assert!(value.contains(needle), "missing {needle} in {value}");
    }
}

pub(super) fn assert_not_contains<I, S>(value: &str, needles: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for needle in needles {
        let needle = needle.as_ref();
        assert!(!value.contains(needle), "unexpected {needle} in {value}");
    }
}

/// Converts engine-local values to the stable strings used by assertions.
trait LocalFrameDataByThreadExt {
    /// Render every binding with the test harness width.
    fn into_bindings(self) -> LocalsByThread;
}

/// Width the test harness renders values at. Pinned (not read from `$COLUMNS`)
/// so assertions on rendered strings are environment-independent, and wide
/// enough to match the engine's old 256-char value cap.
pub(super) const TEST_RENDER_WIDTH: usize = 256;

impl LocalFrameDataByThreadExt for LocalFrameDataByThread {
    fn into_bindings(self) -> LocalsByThread {
        self.into_iter()
            .map(|frames| {
                frames
                    .into_iter()
                    .map(|(name, data)| {
                        (
                            name,
                            data.variables()
                                .iter()
                                .map(|binding| BoundValue {
                                    name: binding.name().value.to_utf8().expect(
                                        "fixture binding name must contain Unicode scalars",
                                    ),
                                    value: render_plain(binding.value(), TEST_RENDER_WIDTH),
                                })
                                .collect(),
                        )
                    })
                    .collect()
            })
            .collect()
    }
}

fn collect_frame_data_by_func(thread: &chronon_unwind::ThreadInfo) -> LocalFrameDataByFunction {
    let mut out = HashMap::new();
    let mut locals_iter = thread.python_frame_locals.as_ref().map(|v| v.iter());

    for frame in thread.stack.iter_all() {
        let Some(py) = frame.as_python() else {
            continue;
        };
        if py.is_synthetic() {
            continue;
        }
        if let Some(iter) = locals_iter.as_mut() {
            if let Some(frame_locals) = iter.next() {
                out.insert(frame.func_name().to_string(), frame_locals.clone());
            }
        }
    }

    out
}

fn collect_frame_data_from_process(
    pid: i32,
    config: UnwinderConfig,
    required_frames: &[&str],
) -> LocalFrameDataByThread {
    let mut by_thread = Vec::new();
    for _ in 0..MAX_TRIES {
        let unwinder =
            create_unwinder_with_config_and_retry(pid, config).expect("Failed to create unwinder");
        let Ok(mut unwinder) = unwinder.init(chronon::ThreadSelection::AllThreads) else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };
        let Ok(trace) = unwinder.get_stack_trace() else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };

        by_thread = trace
            .iter()
            .flat_map(|interp| &interp.threads)
            .map(collect_frame_data_by_func)
            .collect();

        if has_required_frames(&by_thread, required_frames) {
            break;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    assert!(
        has_required_frames(&by_thread, required_frames),
        "No thread traces collected from process with required frames: {required_frames:?}"
    );
    by_thread
}

#[cfg(target_os = "linux")]
fn collect_frame_data_from_core(
    core_path: &std::path::Path,
    config: UnwinderConfig,
    required_frames: &[&str],
) -> LocalFrameDataByThread {
    let mut by_thread = Vec::new();
    for _ in 0..MAX_TRIES {
        let Ok(unwinder) = chronon::PythonUnwinder::from_core_file_with_config(
            core_path,
            chronon::LibDiscoveryMethod::Auto,
            config,
        ) else {
            continue;
        };
        let Ok(mut unwinder) = unwinder.init(chronon::ThreadSelection::AllThreads) else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };
        let Ok(trace) = unwinder.get_stack_trace() else {
            std::thread::sleep(RETRY_DELAY);
            continue;
        };

        by_thread = trace
            .iter()
            .flat_map(|interp| &interp.threads)
            .map(collect_frame_data_by_func)
            .collect();

        if has_required_frames(&by_thread, required_frames) {
            break;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    assert!(
        has_required_frames(&by_thread, required_frames),
        "No thread traces collected from core with required frames: {required_frames:?}"
    );
    by_thread
}

fn has_required_frames<V>(threads: &[HashMap<String, V>], required_frames: &[&str]) -> bool {
    !threads.is_empty()
        && (required_frames.is_empty()
            || threads.iter().any(|frame_map| {
                required_frames
                    .iter()
                    .all(|frame_name| frame_map.contains_key(*frame_name))
            }))
}

#[cfg(target_os = "linux")]
fn generate_core_file(pid: i32) -> Option<PathBuf> {
    let core_dir = std::env::temp_dir();
    let prefix = core_dir.join(format!("chronon-locals-core-{pid}"));
    let core_path = PathBuf::from(format!("{}.{}", prefix.display(), pid));

    let result = Command::new("gcore")
        .args(["-o", prefix.to_str().expect("utf8 temp path")])
        .arg(pid.to_string())
        .output();

    match result {
        Ok(output) if output.status.success() => Some(core_path),
        Ok(output) => {
            eprintln!("gcore failed: {}", String::from_utf8_lossy(&output.stderr));
            None
        }
        Err(e) => {
            eprintln!("gcore not available: {e}");
            None
        }
    }
}
