//! Rust side of the hybrid C/Rust fixture used by integration tests.

use std::ffi::c_void;
use std::hint::black_box;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicU8, Ordering};

unsafe extern "C" {
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn pause() -> c_int;
}

/// Callback invoked from the Rust portion of a hybrid stack.
type HybridCallback = extern "C" fn(*mut c_void);
/// Releases the opaque callback argument after the callback returns.
type HybridCleanup = extern "C" fn(*mut c_void);

const LEAF_SIGNAL_SINGLE_THREAD: u8 = 0;
const LEAF_SIGNAL_MIXED_HYBRID: u8 = 1;

static LEAF_SIGNAL_MODE: AtomicU8 = AtomicU8::new(LEAF_SIGNAL_SINGLE_THREAD);

const READY_SINGLE_THREAD: &[u8] = b"ready\n";
const READY_MIXED_HYBRID: &[u8] = b"hybrid_ready\n";
const READY_NATIVE_ONLY: &[u8] = b"native_ready\n";

#[inline(never)]
fn send_ready_signal(fd: c_int, signal: &[u8]) {
    // SAFETY: signal is readable for its length. The fixture supplies a live
    // pipe descriptor and ignores write failure during process teardown.
    unsafe {
        let _ = write(fd, signal.as_ptr().cast(), signal.len());
    }
}

#[inline(never)]
fn rust_leaf_signal() -> &'static [u8] {
    match LEAF_SIGNAL_MODE.load(Ordering::Relaxed) {
        LEAF_SIGNAL_MIXED_HYBRID => READY_MIXED_HYBRID,
        _ => READY_SINGLE_THREAD,
    }
}

#[inline(never)]
#[no_mangle]
/// Enter the Rust fixture and retain a separate stack frame around the callback.
pub extern "C" fn rust_entry(callback: HybridCallback, callback_arg: *mut c_void) {
    rust_middle(callback, callback_arg);
} // line_marker:rust_entry

#[inline(never)]
#[no_mangle]
/// Invoke `callback` once with the opaque argument supplied by the caller.
pub extern "C" fn rust_middle(callback: HybridCallback, callback_arg: *mut c_void) {
    callback(callback_arg);
} // line_marker:rust_middle

#[inline(never)]
#[no_mangle]
/// Signal readiness, then run a busy Rust leaf loop.
///
/// This function does not return.
pub extern "C" fn rust_leaf(ready_fd: c_int) -> ! {
    send_ready_signal(ready_fd, rust_leaf_signal());

    let mut state: u64 = 0;
    loop {
        state ^= 0x9E37_79B9_7F4A_7C15; // line_marker:rust_leaf_loop_start
        black_box(state); // line_marker:rust_leaf_loop_end
    }
}

#[inline(never)]
#[no_mangle]
/// Signal readiness, then block in a native-only Rust thread.
///
/// This function does not return.
pub extern "C" fn rust_native_leaf(ready_fd: c_int) -> ! {
    send_ready_signal(ready_fd, READY_NATIVE_ONLY);

    loop {
        // SAFETY: pause takes no arguments and blocks until a signal arrives.
        // Unlike poll, this wait keeps its syscall identity across Linux
        // profiler interrupts instead of entering restart_syscall.
        unsafe {
            pause(); // line_marker:rust_native_leaf_loop_start
        }
        black_box(()); // line_marker:rust_native_leaf_loop_end
    }
}

#[inline(never)]
#[no_mangle]
/// Start a detached Rust thread that enters the hybrid callback stack.
///
/// The caller must keep `callback_arg` valid until `cleanup` receives it.
/// `cleanup` runs once if the callback returns.
pub extern "C" fn rust_spawn_hybrid_thread(
    callback: HybridCallback,
    callback_arg: *mut c_void,
    cleanup: HybridCleanup,
) {
    let callback_arg = callback_arg as usize;
    std::thread::spawn(move || {
        LEAF_SIGNAL_MODE.store(LEAF_SIGNAL_MIXED_HYBRID, Ordering::Relaxed);
        let callback_arg = callback_arg as *mut c_void;
        rust_entry(callback, callback_arg);
        cleanup(callback_arg);
    });
}

#[inline(never)]
#[no_mangle]
/// Start a detached thread in [`rust_native_leaf`].
pub extern "C" fn rust_spawn_native_thread(ready_fd: c_int) {
    std::thread::spawn(move || rust_native_leaf(ready_fd));
}
