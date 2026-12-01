#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int pipefd[2];
/* Use the kernel directly so the CFI checks are independent of whether the
 * host libc's nanosleep and pthread mutex wrappers require rbp. */
static atomic_int lock;
static atomic_int ready;
static volatile unsigned work;

static long millis(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int sleep_ms(long ms) {
    struct timespec t = {ms / 1000, (ms % 1000) * 1000000};
    return syscall(SYS_nanosleep, &t, NULL);
}

__attribute__((noinline)) static int sleep_wait(void) {
    return sleep_ms(1000);
}

__attribute__((noinline)) static int lock_wait(void) {
    atomic_store(&ready, 1);
    while (atomic_exchange(&lock, 1)) {
        int rc = syscall(SYS_futex, &lock, FUTEX_WAIT_PRIVATE, 1, NULL, NULL, 0);
        if (rc && errno != EAGAIN) return errno;
    }
    atomic_store(&lock, 0);
    return 0;
}

static void *waiter(void *arg) {
    (void)arg;
    return (void *)(long)lock_wait();
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    const char *kind = argv[1];
    long start = millis(), rc;
    if (!strcmp(kind, "sleep")) {
        while (millis() - start < 180) work++;
        rc = sleep_wait();
    } else if (!strcmp(kind, "lock")) {
        pthread_t thread;
        void *result;
        atomic_store(&lock, 1);
        if (pthread_create(&thread, NULL, waiter, NULL)) return 2;
        while (!atomic_load(&ready)) sched_yield();
        if (sleep_ms(1000)) return 2;
        atomic_store(&lock, 0);
        if (syscall(SYS_futex, &lock, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0) < 0
            || pthread_join(thread, &result)) return 2;
        rc = (long)result;
    } else if (!strcmp(kind, "read")) {
        if (pipe(pipefd)) return 2;
        pid_t child = fork();
        if (child < 0) return 2;
        if (!child) {
            close(pipefd[0]);
            _exit(sleep_ms(1000) || write(pipefd[1], "x", 1) != 1);
        }
        close(pipefd[1]);
        char byte = 0;
        rc = read(pipefd[0], &byte, 1);
        int status;
        if (waitpid(child, &status, 0) != child || status || byte != 'x') return 2;
    } else if (!strcmp(kind, "futex")) {
        int value = 0;
        struct timespec t = {1, 0};
        rc = syscall(SYS_futex, &value, FUTEX_WAIT_PRIVATE, 0, &t, NULL, 0);
        rc = rc == -1 ? errno : rc;
    } else if (!strcmp(kind, "epoll")) {
        int fd = epoll_create1(EPOLL_CLOEXEC);
        struct epoll_event event;
        if (fd < 0) return 2;
        rc = epoll_wait(fd, &event, 1, 1000);
    } else if (!strcmp(kind, "poll")) {
        rc = poll(NULL, 0, 1000);
    } else {
        return 2;
    }
    printf("%ld %ld\n", rc, millis() - start);
    return rc != (!strcmp(kind, "read") ? 1 : !strcmp(kind, "futex") ? ETIMEDOUT : 0);
}
