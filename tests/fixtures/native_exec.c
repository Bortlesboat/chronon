#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <time.h>
#include <unistd.h>

#ifdef AFTER_EXEC
#define HOT after_exec
#else
#define HOT before_exec
#endif

static const char *exec_trigger;

static double now(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec + (double)ts.tv_nsec / 1000000000.0;
}

__attribute__((noinline, section(".hot"))) void HOT(double duration) {
    double end = now() + duration;
    do {
        for (volatile uint64_t i = 0; i < 200000; ++i) {
            __asm__ volatile("" ::: "memory");
        }
    } while (now() < end && (!exec_trigger || access(exec_trigger, F_OK) != 0));
}

int main(int argc, char **argv) {
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) < 0) return 2;
#ifdef AFTER_EXEC
    struct timespec realtime;
    clock_gettime(CLOCK_REALTIME, &realtime);
    printf("AFTER_EXEC_REALTIME_NS %lld\n",
           (long long)realtime.tv_sec * 1000000000 + realtime.tv_nsec);
    fflush(stdout);
    HOT(1.0);
    return 0;
#else
    if (argc != 3) return 2;
    exec_trigger = argv[2];
    HOT(45.0);
    if (access(exec_trigger, F_OK) != 0) return 2;
    execl(argv[1], argv[1], (char *)0);
    perror("execl");
    return 1;
#endif
}
