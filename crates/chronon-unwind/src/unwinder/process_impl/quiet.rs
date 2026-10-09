//! Validate reads made while a Linux thread is off-CPU.
//!
//! A numeric `/proc/.../syscall` record means the kernel observed the thread
//! inactive. The scheduler increments `schedstat`'s third field before running
//! it again. An unchanged count therefore validates reads after that observation.
//! Keeping the same descriptor also ties the check to the original thread if
//! its numeric TID is reused.

use std::fs::File;
use std::io::Write;
use std::num::NonZeroU64;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use chronon_process::NativeThreadId;
use rustc_hash::FxHashMap;

/// Own accepted reads and bound the retained task descriptors and frames.
#[derive(Default)]
pub(crate) struct QuietThreads {
    reads: FxHashMap<NativeThreadId, QuietEntry>,
}

enum QuietEntry {
    Read(QuietRead),
    RetryAt(Instant),
}

impl QuietThreads {
    pub(super) fn begin(&mut self, pid: i32, tid: NativeThreadId) -> Option<QuietRead> {
        if let Some(QuietEntry::RetryAt(retry_at)) = self.reads.get(&tid) {
            if Instant::now() < *retry_at {
                return None;
            }
        }
        let read = match self.reads.remove(&tid) {
            Some(QuietEntry::Read(read)) if read.is_unchanged() => Some(read),
            _ => QuietRead::begin(pid, tid),
        };
        if read.is_none() {
            self.retry_later(tid);
        }
        read
    }

    /// Validate all reads before publishing the stack candidate.
    pub(super) fn finish(&mut self, read: QuietRead, sampled_tid: Option<NativeThreadId>) -> bool {
        if sampled_tid.is_some_and(|tid| tid != read.tid) || !read.is_unchanged() {
            self.retry_later(read.tid);
            return false;
        }
        // Locals and grouped interpreter captures still benefit from reusing
        // the scheduler observation when their frames cannot be retained.
        self.insert(read.tid, QuietEntry::Read(read));
        true
    }

    fn retry_later(&mut self, tid: NativeThreadId) {
        // Bound failed procfs probes while continuing normal stopped sampling.
        self.insert(
            tid,
            QuietEntry::RetryAt(Instant::now() + Duration::from_millis(1)),
        );
    }

    fn insert(&mut self, tid: NativeThreadId, entry: QuietEntry) {
        if self.reads.len() >= 128 {
            if let Some(evicted) = self.reads.keys().next().copied() {
                self.reads.remove(&evicted);
            }
        }
        self.reads.insert(tid, entry);
    }
}

pub(super) struct QuietRead {
    pub(super) tid: NativeThreadId,
    pub(super) stack: Option<crate::python::stack::threads::SavedPythonStack>,
    schedstat: File,
    count: NonZeroU64,
}

impl QuietRead {
    pub(super) fn begin(pid: i32, tid: NativeThreadId) -> Option<Self> {
        let schedstat = open_task_file(pid, tid, "schedstat")?;
        let count = schedule_count(&schedstat)?;
        let syscall = open_task_file(pid, tid, "syscall")?;
        syscall_number(&syscall)?;
        Some(Self {
            tid,
            stack: None,
            schedstat,
            count,
        })
    }

    /// Accept the reads only if the thread has not run since the inactivity check.
    pub(super) fn is_unchanged(&self) -> bool {
        schedule_count(&self.schedstat) == Some(self.count)
    }
}

fn open_task_file(pid: i32, tid: NativeThreadId, name: &str) -> Option<File> {
    // Both filenames and the widest decimal pid/tid fit without heap storage.
    let mut buffer = [0; 64];
    let capacity = buffer.len();
    let mut remaining = &mut buffer[..];
    write!(remaining, "/proc/{pid}/task/{tid}/{name}").ok()?;
    let len = capacity - remaining.len();
    File::open(std::ffi::OsStr::from_bytes(&buffer[..len])).ok()
}

fn schedule_count(schedstat: &File) -> Option<NonZeroU64> {
    let mut buffer = [0; 96];
    let len = schedstat.read_at(&mut buffer, 0).ok()?;
    parse_schedule_count(&buffer[..len])
}

fn parse_schedule_count(bytes: &[u8]) -> Option<NonZeroU64> {
    // Older kernels report zero when scheduler accounting is disabled.
    std::str::from_utf8(bytes)
        .ok()?
        .split_ascii_whitespace()
        .nth(2)?
        .parse()
        .ok()
}

/// `None` for a running thread; `-1` also covers waits outside a syscall.
fn syscall_number(syscall: &File) -> Option<i64> {
    let mut buffer = [0; 256];
    let len = syscall.read_at(&mut buffer, 0).ok()?;
    std::str::from_utf8(&buffer[..len])
        .ok()?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_probe_retries_after_its_original_deadline() {
        let mut threads = QuietThreads::default();
        let tid = NativeThreadId::try_from(1u64).unwrap();
        let retry_at = Instant::now() + Duration::from_secs(60);
        threads.insert(tid, QuietEntry::RetryAt(retry_at));
        assert!(threads.begin(-1, tid).is_none());
        assert!(
            matches!(threads.reads.get(&tid), Some(QuietEntry::RetryAt(at)) if *at == retry_at)
        );

        let expired = Instant::now() - Duration::from_secs(1);
        threads.insert(tid, QuietEntry::RetryAt(expired));
        assert!(threads.begin(-1, tid).is_none());
        assert!(matches!(threads.reads.get(&tid), Some(QuietEntry::RetryAt(at)) if *at > expired));
    }

    #[test]
    fn failed_probes_remain_bounded() {
        let mut threads = QuietThreads::default();
        for raw_tid in 1..=256u64 {
            assert!(threads
                .begin(-1, NativeThreadId::try_from(raw_tid).unwrap())
                .is_none());
        }
        assert_eq!(threads.reads.len(), 128);
    }

    #[test]
    fn rejects_unavailable_schedule_counts() {
        assert_eq!(parse_schedule_count(b"12 34 56\n"), NonZeroU64::new(56));
        for value in [b"0 0 0\n".as_slice(), b"", b"1 2\n", b"1 2 unknown\n"] {
            assert_eq!(parse_schedule_count(value), None);
        }
    }
}
