//! Best-effort Linux OS thread names, independent of Python's `Thread.name`.

use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use lru::LruCache;

use crate::{NativeThreadId, Pid};

const CACHE_CAPACITY: usize = 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Read the OS name of a live Linux thread.
///
/// Names set by `pthread_setname_np` or `prctl(PR_SET_NAME)` are exposed through
/// procfs. Linux truncates them to 15 bytes. Missing or inaccessible threads
/// return `None`; invalid UTF-8 bytes are replaced for display.
#[must_use]
pub fn thread_name(pid: Pid, tid: NativeThreadId) -> Option<String> {
    if pid.as_raw() <= 0 {
        return None;
    }
    let bytes = std::fs::read(format!("/proc/{}/task/{}/comm", pid.as_raw(), tid.as_u64())).ok()?;
    // A thread name may itself contain whitespace, including newlines.
    let name = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    Some(String::from_utf8_lossy(name).into_owned())
}

struct CachedName {
    checked_at: Instant,
    name: Option<String>,
}

/// Bounded cache that reports newly observed names and subsequent renames.
///
/// Each cached thread is queried at most once per second, including failed reads.
/// A failed refresh preserves the previous name. Eviction lets short-lived
/// threads release their cache entries without affecting recorded metadata.
pub struct ThreadNameCache {
    names: LruCache<(i32, NativeThreadId), CachedName>,
}

impl Default for ThreadNameCache {
    fn default() -> Self {
        Self {
            names: LruCache::new(NonZeroUsize::new(CACHE_CAPACITY).unwrap()),
        }
    }
}

impl ThreadNameCache {
    /// Return a name only when it is first read or changes after a refresh.
    pub fn refresh(&mut self, pid: Pid, tid: NativeThreadId) -> Option<&str> {
        self.refresh_at(pid, tid, Instant::now())
    }

    fn refresh_at(&mut self, pid: Pid, tid: NativeThreadId, now: Instant) -> Option<&str> {
        let key = (pid.as_raw(), tid);
        if let Some(previous) = self.names.get(&key) {
            if now.duration_since(previous.checked_at) < REFRESH_INTERVAL {
                return None;
            }
        }
        let name = thread_name(pid, tid);
        if let Some(previous) = self.names.get_mut(&key) {
            previous.checked_at = now;
            let name = name?;
            if previous.name.as_deref() == Some(&name) {
                return None;
            }
            previous.name = Some(name);
        } else {
            self.names.put(
                key,
                CachedName {
                    checked_at: now,
                    name,
                },
            );
        }
        self.names.peek(&key)?.name.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_os_names_and_refreshes_renames() {
        std::thread::spawn(|| {
            let pid = Pid::this();
            // SAFETY: gettid takes no arguments and only queries this thread.
            let tid = NativeThreadId::try_from(unsafe { libc::syscall(libc::SYS_gettid) } as u64)
                .unwrap();
            let set_name = |name: &std::ffi::CStr| {
                // SAFETY: pthread_self identifies this live thread and name is NUL-terminated.
                assert_eq!(
                    unsafe { libc::pthread_setname_np(libc::pthread_self(), name.as_ptr()) },
                    0
                );
            };
            set_name(c"pt_data_pin");
            assert_eq!(thread_name(pid, tid).as_deref(), Some("pt_data_pin"));
            let mut cache = ThreadNameCache::default();
            let now = Instant::now();
            assert_eq!(cache.refresh_at(pid, tid, now), Some("pt_data_pin"));
            set_name(c"pt_autograd_0");
            assert_eq!(cache.refresh_at(pid, tid, now), None);
            assert_eq!(
                cache.refresh_at(pid, tid, now + REFRESH_INTERVAL),
                Some("pt_autograd_0")
            );
            set_name(c" spaced name ");
            assert_eq!(thread_name(pid, tid).as_deref(), Some(" spaced name "));
        })
        .join()
        .unwrap();
        assert_eq!(
            thread_name(Pid::from_raw(0), NativeThreadId::try_from(1_u64).unwrap()),
            None
        );
    }
}
