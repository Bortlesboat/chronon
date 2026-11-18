#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <time.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/timerfd.h>
#include <unistd.h>

/* Disposable Linux fault injection. Never close or change an owned fd. */
static _Atomic unsigned injected;

unsigned chronon_test_fault_count(void) {
    return atomic_load_explicit(&injected, memory_order_relaxed);
}

static int take_fault(const char *mode) {
    const char *requested = getenv("CHRONON_TEST_EVENT_FAULT");
    unsigned expected = 0;
    if (requested == NULL || strcmp(requested, mode) != 0)
        return 0;
    return atomic_compare_exchange_strong_explicit(
        &injected, &expected, 1, memory_order_relaxed, memory_order_relaxed);
}

int timerfd_settime(int fd, int flags, const struct itimerspec *value,
                    struct itimerspec *old_value) {
    if ((flags & TFD_TIMER_ABSTIME) != 0 &&
        (value->it_value.tv_sec != 0 || value->it_value.tv_nsec != 0) &&
        (take_fault("timer-arm") || take_fault("timer-arm-late"))) {
        const char *mode = getenv("CHRONON_TEST_EVENT_FAULT");
        if (strcmp(mode, "timer-arm-late") == 0) {
            struct timespec delay = { .tv_sec = 0, .tv_nsec = 40000000 };
            while (nanosleep(&delay, &delay) != 0 && errno == EINTR) {}
        }
        errno = EIO;
        return -1;
    }
    return syscall(SYS_timerfd_settime, fd, flags, value, old_value);
}

ssize_t read(int fd, void *buffer, size_t count) {
    const char *requested = getenv("CHRONON_TEST_EVENT_FAULT");
    if (requested != NULL && strcmp(requested, "signal-read") == 0 &&
        atomic_load_explicit(&injected, memory_order_relaxed) == 0) {
        char path[64];
        char target[128];
        int length = snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
        if (length > 0 && (size_t)length < sizeof(path)) {
            ssize_t size = readlink(path, target, sizeof(target) - 1);
            if (size >= 0) {
                target[size] = '\0';
                if (strcmp(target, "anon_inode:[signalfd]") == 0 &&
                    take_fault("signal-read")) {
                    errno = EIO;
                    return -1;
                }
            }
        }
    }
    return syscall(SYS_read, fd, buffer, count);
}

int ppoll(struct pollfd *fds, nfds_t count, const struct timespec *timeout,
          const sigset_t *mask) {
    if (count == 2 && take_fault("poll")) {
        errno = EIO;
        return -1;
    }
    struct timespec copy;
    if (timeout != NULL) copy = *timeout;
    return syscall(SYS_ppoll, fds, count, timeout != NULL ? &copy : NULL, mask, _NSIG / 8);
}
