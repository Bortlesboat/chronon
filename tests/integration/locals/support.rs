use super::super::support::*;
use chronon::UnwinderConfig;
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;

#[derive(Debug, Clone)]
pub struct BoundValue {
    pub name: String,
    pub value: String,
}

pub fn run_script_and_get_locals(
    script_body: &str,
    locals_enabled: bool,
) -> Vec<HashMap<String, Vec<BoundValue>>> {
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time
{script_body}
"#
    )
    .replace("{port}", &port.to_string());

    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            locals: locals_enabled,
            ..Default::default()
        },
        ..Default::default()
    };

    collect_locals_from_process(fixture.pid(), config)
}

#[cfg(target_os = "linux")]
pub fn run_script_and_get_locals_for_core(
    script_body: &str,
    locals_enabled: bool,
) -> Option<Vec<HashMap<String, Vec<BoundValue>>>> {
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import socket
import time
{script_body}
"#
    )
    .replace("{port}", &port.to_string());

    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept");
    wait_for_signal(&mut stream, b"ready").expect("Failed to receive ready signal");

    let config = UnwinderConfig {
        python: chronon::PythonUnwindConfig {
            locals: locals_enabled,
            ..Default::default()
        },
        ..Default::default()
    };

    let core_path = generate_core_file(fixture.pid())?;

    let by_thread = collect_locals_from_core(&core_path, config);
    let _ = std::fs::remove_file(core_path);
    Some(by_thread)
}

pub fn simple_roundtrip_script(argument_literal: &str) -> String {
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

pub fn binding_value<'a>(bindings: &'a [BoundValue], name: &str) -> Option<&'a str> {
    bindings
        .iter()
        .find(|b| b.name == name)
        .map(|b| b.value.as_str())
}

fn collect_frame_bindings_by_func(
    thread: &chronon::ThreadInfo,
) -> HashMap<String, Vec<BoundValue>> {
    let mut out = HashMap::new();
    let mut locals_iter = thread.python_frame_locals.as_ref().map(|v| v.iter());

    for frame in thread.stack.frames() {
        let Some(py) = frame.as_python() else {
            continue;
        };
        if py.is_synthetic() {
            continue;
        }
        if let Some(iter) = locals_iter.as_mut() {
            if let Some(frame_locals) = iter.next() {
                let vals = frame_locals
                    .bindings
                    .iter()
                    .map(|b| BoundValue {
                        name: b.name.clone(),
                        value: b.value.clone(),
                    })
                    .collect();
                out.insert(frame.func_name().to_string(), vals);
            }
        }
    }

    out
}

fn collect_locals_from_process(
    pid: i32,
    config: UnwinderConfig,
) -> Vec<HashMap<String, Vec<BoundValue>>> {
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
            .map(collect_frame_bindings_by_func)
            .collect();

        if !by_thread.is_empty() {
            break;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    assert!(
        !by_thread.is_empty(),
        "No thread traces collected from process"
    );
    by_thread
}

#[cfg(target_os = "linux")]
fn collect_locals_from_core(
    core_path: &std::path::Path,
    config: UnwinderConfig,
) -> Vec<HashMap<String, Vec<BoundValue>>> {
    let mut by_thread = Vec::new();
    for _ in 0..MAX_TRIES {
        let mut unwinder =
            chronon::RemoteUnwinder::from_core_file(core_path, chronon::LibDiscoveryMethod::Auto)
                .expect("Failed to create core unwinder");
        unwinder.apply_config(config);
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
            .map(collect_frame_bindings_by_func)
            .collect();

        if !by_thread.is_empty() {
            break;
        }
        std::thread::sleep(RETRY_DELAY);
    }
    assert!(
        !by_thread.is_empty(),
        "No thread traces collected from core"
    );
    by_thread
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
