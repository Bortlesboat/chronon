//! Process-owned SIGCHLD notifications for disposable event-wait experiments.

use crate::{Error, Result};
use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

struct Notifications {
    fd: OwnedFd,
    timer_fd: OwnedFd,
    healthy: AtomicBool,
    signal_set: libc::sigset_t,
    was_blocked: bool,
    leased: AtomicBool,
    long_waits_only: bool,
}

static NOTIFICATIONS: OnceLock<Notifications> = OnceLock::new();
static PPOLL_CALLS: AtomicU64 = AtomicU64::new(0);
static PPOLL_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static NOTIFICATIONS_READ: AtomicU64 = AtomicU64::new(0);
static LEASE_FALLBACKS: AtomicU64 = AtomicU64::new(0);
static TIMER_ARMS: AtomicU64 = AtomicU64::new(0);
static TIMER_EXPIRATIONS: AtomicU64 = AtomicU64::new(0);
static TIMER_DISARMS: AtomicU64 = AtomicU64::new(0);
static TIMER_CLEANUP_ERRORS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub struct ExperimentalEventWaitStats {
    pub enabled: bool,
    pub ppoll_calls: u64,
    pub ppoll_timeouts: u64,
    pub notifications_read: u64,
    pub lease_fallbacks: u64,
    pub timer_arms: u64,
    pub timer_expirations: u64,
    pub timer_disarms: u64,
    pub timer_cleanup_errors: u64,
    pub timer_service_healthy: bool,
}

pub fn experimental_event_wait_stats() -> ExperimentalEventWaitStats {
    ExperimentalEventWaitStats {
        enabled: enabled(),
        ppoll_calls: PPOLL_CALLS.load(Ordering::Relaxed),
        ppoll_timeouts: PPOLL_TIMEOUTS.load(Ordering::Relaxed),
        notifications_read: NOTIFICATIONS_READ.load(Ordering::Relaxed),
        lease_fallbacks: LEASE_FALLBACKS.load(Ordering::Relaxed),
        timer_arms: TIMER_ARMS.load(Ordering::Relaxed),
        timer_expirations: TIMER_EXPIRATIONS.load(Ordering::Relaxed),
        timer_disarms: TIMER_DISARMS.load(Ordering::Relaxed),
        timer_cleanup_errors: TIMER_CLEANUP_ERRORS.load(Ordering::Relaxed),
        timer_service_healthy: NOTIFICATIONS
            .get()
            .is_some_and(|state| state.healthy.load(Ordering::Acquire)),
    }
}

fn os_error(operation: &'static str, code: i32) -> Error {
    Error::NativeOperationFailed {
        operation,
        target: None,
        code,
    }
}

/// Own SIGCHLD notifications until this disposable executable exits.
///
/// Call before creating workers. No other code may consume SIGCHLD, change its
/// disposition, or unblock it in the profiler. Configure each exec child with
/// `configure_experimental_event_wait_child` to preserve its inherited policy.
/// This initializer does not install a handler or change the signal disposition.
pub fn enable_experimental_event_wait() -> Result<()> {
    if enabled() {
        return Ok(());
    }
    let tasks = std::fs::read_dir("/proc/self/task").map_err(chronon_process::Error::from)?;
    let mut count = 0;
    for task in tasks {
        task.map_err(chronon_process::Error::from)?;
        count += 1;
    }
    if count != 1 {
        return Err(Error::InvalidData(
            "event wait must be enabled before worker creation".into(),
        ));
    }
    let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut action) } != 0 {
        return Err(os_error(
            "read SIGCHLD disposition",
            nix::errno::Errno::last_raw(),
        ));
    }
    if action.sa_sigaction != libc::SIG_DFL
        || action.sa_flags & (libc::SA_NOCLDSTOP | libc::SA_NOCLDWAIT) != 0
    {
        return Err(Error::InvalidData(
            "event wait requires default SIGCHLD disposition without SA_NOCLDSTOP or SA_NOCLDWAIT"
                .into(),
        ));
    }
    let mut signal_set = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    unsafe {
        libc::sigemptyset(&mut signal_set);
        libc::sigaddset(&mut signal_set, libc::SIGCHLD);
    }
    let mut original = unsafe { std::mem::zeroed::<libc::sigset_t>() };
    let code = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signal_set, &mut original) };
    if code != 0 {
        return Err(os_error("block SIGCHLD for event wait", code));
    }
    let was_blocked = unsafe { libc::sigismember(&original, libc::SIGCHLD) } == 1;
    let raw_fd = unsafe { libc::signalfd(-1, &signal_set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
    if raw_fd < 0 {
        let code = nix::errno::Errno::last_raw();
        if !was_blocked {
            unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &signal_set, std::ptr::null_mut()) };
        }
        return Err(os_error("create SIGCHLD signalfd", code));
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let raw_timer = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if raw_timer < 0 {
        let code = nix::errno::Errno::last_raw();
        if !was_blocked {
            unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &signal_set, std::ptr::null_mut()) };
        }
        return Err(os_error("create event-wait timerfd", code));
    }
    let state = Notifications {
        fd,
        timer_fd: unsafe { OwnedFd::from_raw_fd(raw_timer) },
        healthy: AtomicBool::new(true),
        signal_set,
        was_blocked,
        leased: AtomicBool::new(false),
        long_waits_only: std::env::var("CHRONON_EVENT_LONG_ONLY").as_deref() == Ok("1"),
    };
    NOTIFICATIONS
        .set(state)
        .map_err(|_| Error::InvalidData("event wait initialized concurrently".into()))
}

/// Restore only the SIGCHLD mask bit changed by the experiment before exec.
/// Other signal-mask changes made by the executable remain intact.
pub fn configure_experimental_event_wait_child(command: &mut std::process::Command) {
    let Some(state) = NOTIFICATIONS.get() else {
        return;
    };
    let signal_set = state.signal_set;
    let how = if state.was_blocked {
        libc::SIG_BLOCK
    } else {
        libc::SIG_UNBLOCK
    };
    // SAFETY: the callback only invokes async-signal-safe sigprocmask and forms
    // an OS error. Its mask and mode are copied before fork.
    unsafe {
        command.pre_exec(move || {
            if libc::sigprocmask(how, &signal_set, std::ptr::null_mut()) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

/// Restore the saved SIGCHLD mask bit in a disposable fork child.
///
/// # Safety
/// Call only after fork in the child, before its own work or exec. Calling this
/// in a profiler thread can divert notifications from the signalfd owner.
pub unsafe fn restore_experimental_event_wait_mask_in_child() -> std::io::Result<()> {
    let Some(state) = NOTIFICATIONS.get() else {
        return Ok(());
    };
    let how = if state.was_blocked {
        libc::SIG_BLOCK
    } else {
        libc::SIG_UNBLOCK
    };
    if unsafe { libc::sigprocmask(how, &state.signal_set, std::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(crate) fn enabled() -> bool {
    NOTIFICATIONS.get().is_some()
}

pub(crate) struct WaitLease {
    state: &'static Notifications,
    timer_armed: Cell<bool>,
    timer_used: Cell<bool>,
}

pub(crate) fn try_lease() -> Option<WaitLease> {
    let state = NOTIFICATIONS.get()?;
    if state.healthy.load(Ordering::Acquire)
        && state
            .leased
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    {
        if state.healthy.load(Ordering::Acquire) {
            return Some(WaitLease {
                state,
                timer_armed: Cell::new(false),
                timer_used: Cell::new(false),
            });
        }
        state.leased.store(false, Ordering::Release);
    }
    LEASE_FALLBACKS.fetch_add(1, Ordering::Relaxed);
    None
}

impl Drop for WaitLease {
    fn drop(&mut self) {
        if self.timer_used.get() {
            let disarmed = unsafe { std::mem::zeroed::<libc::itimerspec>() };
            let reset = unsafe {
                libc::timerfd_settime(
                    self.state.timer_fd.as_raw_fd(),
                    0,
                    &disarmed,
                    std::ptr::null_mut(),
                )
            };
            // Successful disarm cancels the callback and clears timerfd ticks.
            if reset == 0 {
                TIMER_DISARMS.fetch_add(1, Ordering::Relaxed);
            } else {
                TIMER_CLEANUP_ERRORS.fetch_add(1, Ordering::Relaxed);
                self.state.healthy.store(false, Ordering::Release);
            }
        }
        self.state.leased.store(false, Ordering::Release);
    }
}

impl WaitLease {
    pub(crate) fn disable(&self) {
        self.state.healthy.store(false, Ordering::Release);
    }

    pub(crate) fn drain_one(&self) -> Result<()> {
        let mut info = unsafe { std::mem::zeroed::<libc::signalfd_siginfo>() };
        let count = unsafe {
            libc::read(
                self.state.fd.as_raw_fd(),
                (&mut info as *mut libc::signalfd_siginfo).cast(),
                std::mem::size_of_val(&info),
            )
        };
        if count == std::mem::size_of_val(&info) as isize {
            NOTIFICATIONS_READ.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if count < 0 {
            let code = nix::errno::Errno::last_raw();
            if code == libc::EAGAIN || code == libc::EINTR {
                return Ok(());
            }
            return Err(os_error("read SIGCHLD signalfd", code));
        }
        Err(Error::InvalidData("short SIGCHLD signalfd read".into()))
    }

    fn arm_timer(&self, deadline: Instant) -> Result<bool> {
        let mut monotonic = unsafe { std::mem::zeroed::<libc::timespec>() };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut monotonic) } != 0 {
            return Err(os_error(
                "read event-wait clock",
                nix::errno::Errno::last_raw(),
            ));
        }
        // Sampling the kernel clock first avoids extending the original budget
        // if this thread is descheduled between the two clock reads.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        let nanos = monotonic.tv_nsec as u64 + u64::from(remaining.subsec_nanos());
        let seconds = monotonic.tv_sec
            + remaining.as_secs() as libc::time_t
            + (nanos / 1_000_000_000) as libc::time_t;
        let timer = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: seconds,
                tv_nsec: (nanos % 1_000_000_000) as libc::c_long,
            },
        };
        if unsafe {
            libc::timerfd_settime(
                self.state.timer_fd.as_raw_fd(),
                libc::TFD_TIMER_ABSTIME,
                &timer,
                std::ptr::null_mut(),
            )
        } != 0
        {
            return Err(os_error(
                "arm event-wait timerfd",
                nix::errno::Errno::last_raw(),
            ));
        }
        self.timer_armed.set(true);
        self.timer_used.set(true);
        TIMER_ARMS.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    fn consume_timer(&self) -> Result<()> {
        let mut expired = 0u64;
        let count = unsafe {
            libc::read(
                self.state.timer_fd.as_raw_fd(),
                (&mut expired as *mut u64).cast(),
                std::mem::size_of::<u64>(),
            )
        };
        if count == std::mem::size_of::<u64>() as isize {
            self.timer_armed.set(false);
            TIMER_EXPIRATIONS.fetch_add(expired, Ordering::Relaxed);
            PPOLL_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if count < 0 {
            let code = nix::errno::Errno::last_raw();
            if code == libc::EAGAIN || code == libc::EINTR {
                return Ok(());
            }
            return Err(os_error("read event-wait timerfd", code));
        }
        Err(Error::InvalidData("short event-wait timerfd read".into()))
    }

    pub(crate) fn wait_until(&self, deadline: Instant) -> Result<()> {
        if Instant::now() >= deadline {
            return Ok(());
        }
        if !self.timer_armed.get() && !self.arm_timer(deadline)? {
            return Ok(());
        }
        let mut pollfds = [
            libc::pollfd {
                fd: self.state.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.state.timer_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        PPOLL_CALLS.fetch_add(1, Ordering::Relaxed);
        // The timerfd owns the deadline. A null mask keeps SIGCHLD blocked.
        let result =
            unsafe { libc::ppoll(pollfds.as_mut_ptr(), 2, std::ptr::null(), std::ptr::null()) };
        if result < 0 {
            let code = nix::errno::Errno::last_raw();
            if code == libc::EINTR {
                return Ok(());
            }
            return Err(os_error("poll event-wait descriptors", code));
        }
        if pollfds
            .iter()
            .any(|fd| fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            return Err(os_error("event-wait descriptor unavailable", libc::EIO));
        }
        if pollfds[1].revents & libc::POLLIN != 0 {
            // An early expiry from clock conversion returns to the original
            // Instant deadline check. A later wait may rearm that same deadline.
            self.consume_timer()?;
        }
        Ok(())
    }
}

#[cfg(feature = "bench-stop-wait")]
pub fn benchmark_drain_notification() -> Result<()> {
    let lease = try_lease().expect("benchmark owns notifications");
    lease.drain_one()
}

#[cfg(feature = "bench-stop-wait")]
pub fn benchmark_notification_wait(timeout: std::time::Duration) -> Result<()> {
    let lease = try_lease().expect("benchmark owns notifications");
    let deadline = Instant::now() + timeout;
    lease.drain_one()?;
    loop {
        let expirations = TIMER_EXPIRATIONS.load(Ordering::Relaxed);
        lease.wait_until(deadline)?;
        if Instant::now() >= deadline || TIMER_EXPIRATIONS.load(Ordering::Relaxed) == expirations {
            return Ok(());
        }
    }
}

#[cfg(feature = "bench-stop-wait")]
pub fn benchmark_with_notification_lease<R>(run: impl FnOnce() -> R) -> R {
    let _lease = try_lease().expect("benchmark owns notifications");
    run()
}

pub(crate) fn long_waits_only() -> bool {
    NOTIFICATIONS
        .get()
        .is_some_and(|state| state.long_waits_only)
}
