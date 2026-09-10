use std::borrow::Cow;

/// Resolves process-relative syscall arguments for display.
pub(super) trait ArgumentResolver {
    /// Describe an open file descriptor in the target thread.
    fn fd_target(&self, fd: i32) -> Option<String>;
    /// Return the target thread's current directory.
    fn current_directory(&self) -> Option<String>;
    /// Read a NUL-terminated path from the target address space.
    fn path_at(&self, address: u64) -> Option<String>;
}

/// How to render a syscall argument that needs process context.
#[derive(Clone, Copy)]
enum ArgumentKind {
    /// Resolve the target of this file descriptor when possible.
    Fd,
    /// Keep this file descriptor as a number.
    RawFd,
    /// Resolve `AT_FDCWD` or the target directory descriptor.
    DirFd,
    /// Read a NUL-terminated path from target memory.
    Path,
}

#[derive(Clone, Copy)]
struct ArgumentSpec {
    index: usize,
    label: &'static str,
    kind: ArgumentKind,
}

const fn argument(index: usize, label: &'static str, kind: ArgumentKind) -> ArgumentSpec {
    assert!(
        index < 6,
        "syscall argument index exceeds the six-register snapshot"
    );
    ArgumentSpec { index, label, kind }
}

const fn fd(index: usize, label: &'static str) -> ArgumentSpec {
    argument(index, label, ArgumentKind::Fd)
}

const fn dirfd(index: usize, label: &'static str) -> ArgumentSpec {
    argument(index, label, ArgumentKind::DirFd)
}

const fn rawfd(index: usize, label: &'static str) -> ArgumentSpec {
    argument(index, label, ArgumentKind::RawFd)
}

const fn path(index: usize, label: &'static str) -> ArgumentSpec {
    argument(index, label, ArgumentKind::Path)
}

const FD0: &[ArgumentSpec] = &[fd(0, "fd")];
const FD0_RAWFD1: &[ArgumentSpec] = &[fd(0, "old_fd"), rawfd(1, "new_fd")];
const PIDFD0: &[ArgumentSpec] = &[fd(0, "pidfd")];
const RULESET_FD0: &[ArgumentSpec] = &[fd(0, "ruleset_fd")];
const PATH0: &[ArgumentSpec] = &[path(0, "path")];
const DIRFD_PATH: &[ArgumentSpec] = &[dirfd(0, "dirfd"), path(1, "path")];
const KEXEC_FDS: &[ArgumentSpec] = &[fd(0, "kernel_fd"), fd(1, "initrd_fd")];
const TEE_FDS: &[ArgumentSpec] = &[fd(0, "in_fd"), fd(1, "out_fd")];
const SENDFILE_FDS: &[ArgumentSpec] = &[fd(0, "out_fd"), fd(1, "in_fd")];
const IN_OUT_FDS: &[ArgumentSpec] = &[fd(0, "in_fd"), fd(2, "out_fd")];
const EPOLL_CTL_FDS: &[ArgumentSpec] = &[fd(0, "epfd"), fd(2, "fd")];
const PERF_GROUP_FD: &[ArgumentSpec] = &[fd(3, "group_fd")];
const PIDFD_GETFD_FDS: &[ArgumentSpec] = &[fd(0, "pidfd"), rawfd(1, "target_fd")];
const MMAP_FD: &[ArgumentSpec] = &[fd(4, "fd")];
const INOTIFY_PATH: &[ArgumentSpec] = &[fd(0, "fd"), path(1, "path")];
const FANOTIFY_PATH: &[ArgumentSpec] = &[fd(0, "fanotify_fd"), dirfd(3, "dirfd"), path(4, "path")];
const RENAME_PATHS: &[ArgumentSpec] = &[
    dirfd(0, "old_dirfd"),
    path(1, "old_path"),
    dirfd(2, "new_dirfd"),
    path(3, "new_path"),
];
const SYMLINKAT_PATHS: &[ArgumentSpec] = &[
    path(0, "target"),
    dirfd(1, "new_dirfd"),
    path(2, "new_path"),
];
const MOVE_MOUNT_PATHS: &[ArgumentSpec] = &[
    dirfd(0, "from_dirfd"),
    path(1, "from_path"),
    dirfd(2, "to_dirfd"),
    path(3, "to_path"),
];
const MOUNT_PATHS: &[ArgumentSpec] = &[path(0, "source"), path(1, "target")];
const PIVOT_ROOT_PATHS: &[ArgumentSpec] = &[path(0, "new_root"), path(1, "put_old")];
const LINK_PATHS: &[ArgumentSpec] = &[path(0, "old_path"), path(1, "new_path")];
const SYMLINK_PATHS: &[ArgumentSpec] = &[path(0, "target"), path(1, "link_path")];

fn argument_specs(name: &str) -> &'static [ArgumentSpec] {
    match name {
        // Calls whose first argument is an fd. This includes sockets and
        // anonymous kernel descriptors; `/proc/TID/fd/N` resolves both.
        "accept" | "accept4" | "bind" | "close" | "connect" | "epoll_pwait" | "epoll_pwait2"
        | "epoll_wait" | "fallocate" | "fchdir" | "fchmod" | "fchown" | "fcntl" | "fdatasync"
        | "fgetxattr" | "finit_module" | "flistxattr" | "flock" | "fremovexattr" | "fsetxattr"
        | "fstat" | "fstatfs" | "fsync" | "ftruncate" | "getdents" | "getdents64"
        | "getpeername" | "getsockname" | "getsockopt" | "inotify_rm_watch" | "io_uring_enter"
        | "io_uring_register" | "ioctl" | "listen" | "lseek" | "pread64" | "preadv" | "preadv2"
        | "pwrite64" | "pwritev" | "pwritev2" | "quotactl_fd" | "read" | "readahead" | "readv"
        | "recvfrom" | "recvmmsg" | "recvmsg" | "sendmmsg" | "sendmsg" | "sendto" | "setns"
        | "setsockopt" | "shutdown" | "signalfd" | "signalfd4" | "sync_file_range" | "syncfs"
        | "timerfd_gettime" | "timerfd_settime" | "vmsplice" | "write" | "writev" | "dup"
        | "fadvise64" | "fadvise64_64" | "fsconfig" | "fsmount" | "open_by_handle_at"
        | "cachestat" => FD0,
        "landlock_add_rule" | "landlock_restrict_self" => RULESET_FD0,
        "pidfd_send_signal" | "process_madvise" | "process_mrelease" => PIDFD0,
        "dup2" | "dup3" => FD0_RAWFD1,
        "pidfd_getfd" => PIDFD_GETFD_FDS,
        "perf_event_open" => PERF_GROUP_FD,
        "tee" => TEE_FDS,
        "kexec_file_load" => KEXEC_FDS,
        "sendfile" => SENDFILE_FDS,
        "splice" | "copy_file_range" => IN_OUT_FDS,
        "epoll_ctl" => EPOLL_CTL_FDS,
        "mmap" | "mmap2" => MMAP_FD,
        "inotify_add_watch" => INOTIFY_PATH,
        "fanotify_mark" => FANOTIFY_PATH,

        // Calls whose first argument is a pathname in the target's memory.
        "access" | "acct" | "chdir" | "chmod" | "chown" | "chroot" | "creat" | "execve"
        | "getxattr" | "lchown" | "lgetxattr" | "listxattr" | "llistxattr" | "lremovexattr"
        | "lsetxattr" | "lstat" | "mkdir" | "mknod" | "open" | "readlink" | "removexattr"
        | "rmdir" | "setxattr" | "stat" | "statfs" | "swapoff" | "swapon" | "truncate"
        | "unlink" | "uselib" | "umount" | "umount2" => PATH0,
        "link" | "rename" => LINK_PATHS,
        "symlink" => SYMLINK_PATHS,

        // The common *at family: directory fd followed by pathname.
        "execveat" | "faccessat" | "faccessat2" | "fchmodat" | "fchmodat2" | "fchownat"
        | "fstatat64" | "futimesat" | "getxattrat" | "listxattrat" | "mkdirat" | "mknodat"
        | "name_to_handle_at" | "newfstatat" | "open_tree" | "open_tree_attr" | "openat"
        | "openat2" | "readlinkat" | "removexattrat" | "setxattrat" | "statx" | "unlinkat"
        | "utimensat" | "file_getattr" | "file_setattr" | "fspick" | "mount_setattr" => DIRFD_PATH,
        "linkat" | "renameat" | "renameat2" => RENAME_PATHS,
        "symlinkat" => SYMLINKAT_PATHS,
        "move_mount" => MOVE_MOUNT_PATHS,
        "mount" => MOUNT_PATHS,
        "pivot_root" => PIVOT_ROOT_PATHS,
        _ => &[],
    }
}

pub(super) fn format_syscall(
    syscall_number: i64,
    arguments: [u64; 6],
    resolver: &impl ArgumentResolver,
) -> String {
    // Unknown calls keep their number. Known calls show only arguments whose
    // meaning is listed above and whose remote values can be read.
    let syscall = usize::try_from(syscall_number)
        .ok()
        .and_then(syscalls::Sysno::new);
    let Some(syscall) = syscall else {
        return format!("unknown syscall {syscall_number}");
    };
    let name = syscall.name();
    let mut rendered = String::new();
    for spec in argument_specs(name) {
        let Some(argument) = format_argument(*spec, arguments[spec.index], resolver) else {
            continue;
        };
        if !rendered.is_empty() {
            rendered.push_str(", ");
        }
        rendered.push_str(&argument);
    }

    if rendered.is_empty() {
        name.to_string()
    } else {
        format!("{name}({rendered})")
    }
}

fn format_argument(
    spec: ArgumentSpec,
    raw: u64,
    resolver: &impl ArgumentResolver,
) -> Option<String> {
    match spec.kind {
        ArgumentKind::Fd => Some(format_fd(spec.label, raw_fd(raw), resolver)),
        ArgumentKind::RawFd => Some(format!("{}={}", spec.label, raw_fd(raw))),
        ArgumentKind::DirFd => {
            let fd = raw_fd(raw);
            if fd == nix::libc::AT_FDCWD {
                let label = cwd_label(spec.label);
                Some(match resolver.current_directory() {
                    Some(cwd) => format!("{label}={cwd}"),
                    None => format!("{label}=AT_FDCWD"),
                })
            } else {
                Some(format_fd(spec.label, fd, resolver))
            }
        }
        ArgumentKind::Path => resolver
            .path_at(raw)
            .map(|path| format!("{}={path}", spec.label)),
    }
}

fn format_fd(label: &str, fd: i32, resolver: &impl ArgumentResolver) -> String {
    if fd >= 0 {
        if let Some(target) = resolver.fd_target(fd) {
            if label == "fd" {
                return target;
            }
            return format!("{}={target}", resolved_fd_label(label));
        }
    }
    format!("{label}={fd}")
}

fn resolved_fd_label(label: &str) -> Cow<'_, str> {
    if let Some(label) = label.strip_suffix("_fd") {
        Cow::Borrowed(label)
    } else if let Some(prefix) = label.strip_suffix("dirfd") {
        if prefix.is_empty() {
            Cow::Borrowed("dir")
        } else {
            Cow::Owned(format!("{prefix}dir"))
        }
    } else {
        Cow::Borrowed(label)
    }
}

fn cwd_label(label: &str) -> Cow<'_, str> {
    match label.strip_suffix("dirfd") {
        Some("") => Cow::Borrowed("cwd"),
        Some(prefix) => Cow::Owned(format!("{prefix}cwd")),
        None => Cow::Borrowed(label),
    }
}

fn raw_fd(raw: u64) -> i32 {
    raw as u32 as i32
}

#[cfg(test)]
mod tests {
    use super::{format_syscall, ArgumentResolver};
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeResolver {
        fds: HashMap<i32, String>,
        paths: HashMap<u64, String>,
        cwd: Option<String>,
    }

    impl ArgumentResolver for FakeResolver {
        fn fd_target(&self, fd: i32) -> Option<String> {
            self.fds.get(&fd).cloned()
        }

        fn current_directory(&self) -> Option<String> {
            self.cwd.clone()
        }

        fn path_at(&self, address: u64) -> Option<String> {
            self.paths.get(&address).cloned()
        }
    }

    fn number(name: &str) -> i64 {
        name.parse::<syscalls::Sysno>().unwrap().id().into()
    }

    #[test]
    fn resolves_fd_target_for_read() {
        // GIVEN
        let mut resolver = FakeResolver::default();
        resolver.fds.insert(7, "/tmp/input.txt".to_string());

        // WHEN
        let rendered = format_syscall(number("read"), [7, 0, 4096, 0, 0, 0], &resolver);

        // THEN
        assert_eq!(rendered, "read(/tmp/input.txt)");
    }

    #[test]
    fn resolves_openat_directory_and_path() {
        // GIVEN
        let mut resolver = FakeResolver {
            cwd: Some("/srv/app".to_string()),
            ..FakeResolver::default()
        };
        resolver.paths.insert(0x1234, "\"data.json\"".to_string());

        // WHEN
        let rendered = format_syscall(
            number("openat"),
            [(-100i64) as u64, 0x1234, 0, 0, 0, 0],
            &resolver,
        );

        // THEN
        assert_eq!(rendered, "openat(cwd=/srv/app, path=\"data.json\")");
    }

    #[test]
    fn retains_numeric_fds_when_procfs_cannot_resolve_them() {
        // GIVEN
        let resolver = FakeResolver::default();

        // WHEN
        let read = format_syscall(number("read"), [9, 0, 0, 0, 0, 0], &resolver);
        let anonymous_mmap =
            format_syscall(number("mmap"), [0, 0, 0, 0, (-1i64) as u64, 0], &resolver);

        // THEN
        assert_eq!(read, "read(fd=9)");
        assert_eq!(anonymous_mmap, "mmap(fd=-1)");
    }

    #[test]
    fn keeps_decoded_arguments_when_a_path_is_unreadable() {
        // GIVEN
        let resolver = FakeResolver {
            cwd: Some("/srv/app".to_string()),
            ..FakeResolver::default()
        };

        // WHEN
        let rendered = format_syscall(
            number("openat"),
            [(-100i64) as u64, 0xdead, 0, 0, 0, 0],
            &resolver,
        );

        // THEN
        assert_eq!(rendered, "openat(cwd=/srv/app)");
    }

    #[test]
    fn keeps_unknown_syscall_number() {
        // GIVEN
        let resolver = FakeResolver::default();
        let unknown = (syscalls::Sysno::table_size() + 100) as i64;

        // WHEN
        let rendered = format_syscall(unknown, [0; 6], &resolver);

        // THEN
        assert_eq!(rendered, format!("unknown syscall {unknown}"));
    }
}
