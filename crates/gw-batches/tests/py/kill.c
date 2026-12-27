/* Test only. Kills the process at its Nth file operation: KILL_AT=N.
 * Sending to and receiving from the provider count too. A kill at the latter leaves a request
 * that the provider has acted on.
 * With KILL_TORN=1 a write puts half of its bytes in the file first. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

static atomic_long calls;

static int due(void) {
    const char *at = getenv("KILL_AT");
    return at && atomic_fetch_add(&calls, 1) + 1 == atol(at);
}
static void die(void) { kill(getpid(), SIGKILL); for (;;) pause(); }
#define REAL(name, ...) ((int (*)(__VA_ARGS__))dlsym(RTLD_NEXT, name))

static ssize_t writing(const char *name, int fd, const void *data, size_t size, off_t at) {
    ssize_t (*real)(int, const void *, size_t, off_t) = dlsym(RTLD_NEXT, name);
    if (due()) {
        if (getenv("KILL_TORN")) real(fd, data, size / 2, at);
        die();
    }
    return real(fd, data, size, at);
}
ssize_t pwrite(int fd, const void *d, size_t n, off_t at) { return writing("pwrite", fd, d, n, at); }
ssize_t pwrite64(int fd, const void *d, size_t n, off_t at) { return writing("pwrite64", fd, d, n, at); }
ssize_t write(int fd, const void *d, size_t n) {
    ssize_t (*real)(int, const void *, size_t) = dlsym(RTLD_NEXT, "write");
    struct stat info;
    if (fd > 2 && fstat(fd, &info) == 0 && S_ISREG(info.st_mode) && due()) {
        if (getenv("KILL_TORN")) real(fd, d, n / 2);
        die();
    }
    return real(fd, d, n);
}
/* SLOW_SYNC_MS=N makes every sync take that long, like a loaded disk. */
static void slow(void) {
    const char *ms = getenv("SLOW_SYNC_MS");
    if (ms) usleep(1000 * atol(ms));
}
int fsync(int fd) { slow(); if (due()) die(); return REAL("fsync", int)(fd); }
int fdatasync(int fd) { slow(); if (due()) die(); return REAL("fdatasync", int)(fd); }
int ftruncate(int fd, off_t n) { if (due()) die(); return REAL("ftruncate", int, off_t)(fd, n); }
int ftruncate64(int fd, off_t n) { if (due()) die(); return REAL("ftruncate64", int, off_t)(fd, n); }
int unlink(const char *p) { if (due()) die(); return REAL("unlink", const char *)(p); }
int linkat(int a, const char *p, int b, const char *q, int f) {
    if (due()) die();
    return REAL("linkat", int, const char *, int, const char *, int)(a, p, b, q, f);
}
int link(const char *p, const char *q) { if (due()) die(); return REAL("link", const char *, const char *)(p, q); }
/* Locks: a kill between taking and releasing them. */
static int locking(const char *name, int fd, int cmd, void *arg) {
    if ((cmd == F_SETLK || cmd == F_SETLKW) && due()) die();
    return ((int (*)(int, int, ...))dlsym(RTLD_NEXT, name))(fd, cmd, arg);
}
int fcntl(int fd, int cmd, ...) { va_list a; va_start(a, cmd); void *p = va_arg(a, void *); va_end(a); return locking("fcntl", fd, cmd, p); }
int fcntl64(int fd, int cmd, ...) { va_list a; va_start(a, cmd); void *p = va_arg(a, void *); va_end(a); return locking("fcntl64", fd, cmd, p); }
ssize_t send(int fd, const void *d, size_t n, int f) {
    if (due()) die();
    return ((ssize_t (*)(int, const void *, size_t, int))dlsym(RTLD_NEXT, "send"))(fd, d, n, f);
}
ssize_t recv(int fd, void *d, size_t n, int f) {
    if (due()) { usleep(30000); die(); }
    return ((ssize_t (*)(int, void *, size_t, int))dlsym(RTLD_NEXT, "recv"))(fd, d, n, f);
}
