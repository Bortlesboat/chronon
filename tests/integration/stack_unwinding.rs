use super::support::*;

#[test]
fn test_remote_stack_trace() {
    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import time, sys, socket, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def bar():
    for x in range(100):
        if x == 50:
            baz()

def baz():
    foo()

def foo():
    sock.sendall(b"ready:thread\n"); time.sleep(10_000)

t = threading.Thread(target=bar)
t.start()
sock.sendall(b"ready:main\n"); t.join()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept connection");
    wait_for_signals(&mut stream, &[b"ready:main", b"ready:thread"])
        .expect("Failed to receive ready signals");

    // WHEN
    let trace = get_stack_trace_with_retry(fixture.pid()).expect("Failed to get stack trace");

    // THEN
    let found_thread =
        find_thread_with_frame(&trace, |f| f == "foo").expect("Worker thread not found");
    let funcnames: Vec<String> = found_thread
        .stack
        .iter_all()
        .map(|f| f.func_name().to_string())
        .collect();
    assert!(
        funcnames.len() >= 6,
        "Expected at least 6 frames (foo, baz, bar, Thread.run, Thread._bootstrap_inner, Thread._bootstrap), got {}. Funcnames: {:?}",
        funcnames.len(),
        funcnames
    );
    let expected_funcs = [
        "foo",
        "baz",
        "bar",
        "Thread.run",
        "Thread._bootstrap_inner",
        "Thread._bootstrap",
    ];
    assert_eq!(
        &funcnames[..6],
        expected_funcs,
        "First 6 frames should match expected call chain"
    );
    let found_main = find_frame_in_trace(&trace, |f| f == "<module>");
    assert!(found_main, "Main thread stack trace not found");
}

#[test]
fn test_only_active_thread() {
    use std::fmt::Write;

    // GIVEN
    let (listener, port) = create_server_socket_ephemeral();
    let script = format!(
        r#"
import time, sys, socket, threading

sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
sock.connect(('localhost', {port}))

def worker_thread(name, barrier, ready_event):
    barrier.wait()
    ready_event.wait()
    time.sleep(10_000)

def main_work():
    sock.sendall(b"working\n")
    count = 0
    while count < 100000000:
        count += 1
        if count % 10000000 == 0:
            pass
    sock.sendall(b"done\n")

num_threads = 3
barrier = threading.Barrier(num_threads + 1)
ready_event = threading.Event()

threads = []
for i in range(num_threads):
    t = threading.Thread(target=worker_thread, args=(f"Worker-{{i}}", barrier, ready_event))
    t.start()
    threads.append(t)

barrier.wait()
sock.sendall(b"ready\n")
ready_event.set()
main_work()
"#
    );
    let fixture = PythonFixture::spawn_script(&script);
    let mut stream = accept_with_timeout(&listener).expect("Failed to accept connection");
    wait_for_signal(&mut stream, b"working").expect("Failed to receive working signal");
    let config = chronon::UnwinderConfig::default();
    let mut unwinder = create_unwinder_with_config_and_retry(fixture.pid(), config)
        .expect("Failed to create unwinder");

    // Skip test for free-threaded builds - there's no GIL so no "active thread" concept
    if unwinder.is_free_threaded() {
        return;
    }

    let active_config = chronon::UnwinderConfig {
        profiling: chronon::ProfilingConfig {
            only_active_thread: true,
            ..Default::default()
        },
        ..Default::default()
    };
    if let Err(error) = unwinder.apply_config(active_config) {
        panic!("failed to apply active-thread config: {error}");
    }
    let mut unwinder = unwinder
        .init(chronon::ThreadSelection::OnlyActive)
        .expect("Failed to initialize unwinder");

    // WHEN
    let mut found_only_one = false;
    let mut last_trace_debug = String::new();
    for attempt in 0..MAX_TRIES {
        if let Ok(trace) = unwinder.get_stack_trace() {
            let total_threads: usize = trace.iter().map(|i| i.threads.len()).sum();
            last_trace_debug = format!(
                "Attempt {}: {} interpreters, {} total threads",
                attempt,
                trace.len(),
                total_threads
            );
            if total_threads > 0 {
                for (i, interp) in trace.iter().enumerate() {
                    for (j, thread) in interp.threads.iter().enumerate() {
                        let funcs: Vec<String> = thread
                            .stack
                            .iter_all()
                            .map(|f| f.func_name().to_string())
                            .collect();
                        let _ = write!(last_trace_debug, " [interp {i} thread {j}: {funcs:?}]");
                    }
                }
            }

            if total_threads == 1 {
                found_only_one = true;
                let thread = &trace[0].threads[0];
                let has_main_work = thread.stack.iter_all().any(|f| f.is_func("main_work"));
                if has_main_work {
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // THEN
    assert!(
        found_only_one,
        "Expected only_active_thread to return single thread. Last trace: {last_trace_debug}"
    );
}
