use chronon_process::{NativeThreadId, Pid};
use rustc_hash::FxHashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

type ThreadMappings = FxHashMap<NativeThreadId, (NativeThreadId, u64, bool)>;

#[derive(Default)]
pub(super) enum NamespaceLifetimes {
    #[default]
    Probe,
    Metadata,
    Pidfds(ThreadPidfds),
}

impl NamespaceLifetimes {
    pub(super) fn validate_mappings(&mut self, ids: &mut ThreadMappings) {
        if let Self::Pidfds(watcher) = self {
            if let Err(error) = watcher.validate(ids) {
                tracing::debug!(%error, "Thread exit monitoring failed; using procfs identity checks");
                *self = Self::Metadata;
            }
        }
    }

    pub(super) fn clear(&mut self) {
        if let Self::Pidfds(watcher) = self {
            watcher.threads.clear();
            watcher.pollfds.clear();
        }
    }

    // False means the thread exited or its numeric ID was reused during binding.
    pub(super) fn track(
        &mut self,
        pid: Pid,
        target: NativeThreadId,
        reader: NativeThreadId,
        inode: u64,
    ) -> bool {
        if matches!(self, Self::Probe) {
            // NSpid includes every namespace level below this procfs mount.
            // Comparing numeric PIDs alone would miss coincident IDs in a borrowed view.
            *self = if std::fs::read_to_string("/proc/self/status")
                .is_ok_and(|status| procfs_uses_active_namespace(&status))
            {
                Self::Pidfds(ThreadPidfds::default())
            } else {
                Self::Metadata
            };
        }
        if let Self::Pidfds(watcher) = self {
            match watcher.watch(pid, target, reader, inode) {
                Ok(live) => return live,
                Err(error) => {
                    tracing::debug!(%error, "Thread pidfds unavailable; using procfs identity checks");
                    *self = Self::Metadata;
                }
            }
        }
        true
    }
}

fn procfs_uses_active_namespace(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))
        .is_some_and(|ids| ids.split_whitespace().count() == 1)
}

fn bind_thread(pid: Pid, reader: NativeThreadId, inode: u64) -> io::Result<Option<OwnedFd>> {
    let tid =
        i32::try_from(reader.as_u64()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // PIDFD_THREAD is O_EXCL in Linux's pidfd UAPI, available since Linux 6.9.
    // SAFETY: pidfd_open takes an integer TID and flags, with no pointer arguments.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, tid, libc::O_EXCL) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    // SAFETY: pidfd_open returned a new descriptor owned by this call.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    // Open the pidfd before checking identity. If the numeric ID was reused
    // between the status read and pidfd_open, this rejects the replacement.
    match std::fs::metadata(format!("/proc/{pid}/task/{reader}/status")) {
        Ok(metadata) if metadata.ino() == inode => Ok(Some(fd)),
        Ok(_) => Ok(None),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Default)]
pub(super) struct ThreadPidfds {
    threads: FxHashMap<NativeThreadId, OwnedFd>,
    pollfds: Vec<libc::pollfd>,
}

impl ThreadPidfds {
    fn watch(
        &mut self,
        pid: Pid,
        target: NativeThreadId,
        reader: NativeThreadId,
        inode: u64,
    ) -> io::Result<bool> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.threads.entry(target) {
            let Some(fd) = bind_thread(pid, reader, inode)? else {
                return Ok(false);
            };
            entry.insert(fd);
        }
        Ok(true)
    }

    fn validate(&mut self, ids: &mut ThreadMappings) -> io::Result<()> {
        if self.threads.is_empty() {
            return Ok(());
        }
        self.pollfds.clear();
        self.pollfds
            .extend(self.threads.values().map(|fd| libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }));
        // SAFETY: pollfds is initialized contiguous storage; timeout zero never blocks.
        let ready = unsafe {
            libc::poll(
                self.pollfds.as_mut_ptr(),
                self.pollfds.len() as libc::nfds_t,
                0,
            )
        };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        // Reject all errors before marking any cached mapping validated.
        if ready > 0
            && self
                .pollfds
                .iter()
                .any(|fd| fd.revents & (libc::POLLERR | libc::POLLNVAL) != 0)
        {
            return Err(io::Error::other("invalid thread pidfd events"));
        }
        let mut gone = Vec::new();
        // Both iterators use the same unchanged map order. Only visited Python
        // threads have handles, even when the mapping cache includes native workers.
        for ((&target, _fd), event) in self.threads.iter().zip(&self.pollfds) {
            if event.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                ids.remove(&target);
                gone.push(target);
            } else if let Some((_, _, validated)) = ids.get_mut(&target) {
                *validated = true;
            }
        }
        for target in gone {
            self.threads.remove(&target);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn procfs_namespace_probe_rejects_borrowed_views_even_with_equal_ids() {
        assert!(procfs_uses_active_namespace("Name: test\nNSpid:\t1000\n"));
        assert!(!procfs_uses_active_namespace("NSpid:\t1000\t1000\n"));
        assert!(!procfs_uses_active_namespace("NSpid:\t1000\t5\n"));
        assert!(!procfs_uses_active_namespace("NSpid:\n"));
        assert!(!procfs_uses_active_namespace("Name: test\n"));
    }

    fn inode(reader: NativeThreadId) -> u64 {
        std::fs::metadata(format!("/proc/{}/task/{reader}/status", Pid::this()))
            .unwrap()
            .ino()
    }

    fn unsupported(error: &io::Error) -> bool {
        matches!(
            error.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EPERM)
        )
    }

    #[test]
    fn only_watched_mappings_are_validated() {
        let reader = NativeThreadId::try_from(Pid::this().as_raw()).unwrap();
        let target = NativeThreadId::try_from(42_u64).unwrap();
        let unvisited = NativeThreadId::try_from(43_u64).unwrap();
        let inode = inode(reader);
        let mut ids = ThreadMappings::default();
        ids.insert(target, (reader, inode, false));
        ids.insert(unvisited, (reader, inode, false));
        let mut watcher = ThreadPidfds::default();
        match watcher.watch(Pid::this(), target, reader, inode) {
            Ok(live) => assert!(live),
            Err(error) if unsupported(&error) => return,
            Err(error) => panic!("{error}"),
        }
        assert_eq!(watcher.threads.len(), 1);
        watcher.validate(&mut ids).unwrap();
        assert!(ids[&target].2);
        assert!(!ids[&unvisited].2);
    }

    #[test]
    fn exited_thread_is_removed_while_process_stays_alive() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            // SAFETY: gettid has no arguments and returns the caller's TID.
            ready_tx
                .send(unsafe { libc::syscall(libc::SYS_gettid) } as u64)
                .unwrap();
            exit_rx.recv().unwrap();
        });
        let reader = NativeThreadId::try_from(ready_rx.recv().unwrap()).unwrap();
        let target = NativeThreadId::try_from(42_u64).unwrap();
        let inode = inode(reader);
        let mut ids = ThreadMappings::default();
        ids.insert(target, (reader, inode, false));
        let mut watcher = ThreadPidfds::default();
        match watcher.watch(Pid::this(), target, reader, inode) {
            Ok(live) => assert!(live),
            Err(error) if unsupported(&error) => {
                exit_tx.send(()).unwrap();
                thread.join().unwrap();
                return;
            }
            Err(error) => panic!("{error}"),
        }
        exit_tx.send(()).unwrap();
        thread.join().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while ids.contains_key(&target) && std::time::Instant::now() < deadline {
            watcher.validate(&mut ids).unwrap();
            std::thread::yield_now();
        }
        assert!(!ids.contains_key(&target));
        assert!(watcher.threads.is_empty());
    }

    #[test]
    fn changed_inode_does_not_get_a_handle() {
        let reader = NativeThreadId::try_from(Pid::this().as_raw()).unwrap();
        match bind_thread(Pid::this(), reader, u64::MAX) {
            Ok(fd) => assert!(fd.is_none()),
            Err(error) => assert!(unsupported(&error)),
        }
    }
}
