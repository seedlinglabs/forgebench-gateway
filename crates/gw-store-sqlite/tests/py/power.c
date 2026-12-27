/* Test only. A removed rollback journal stays aside until its directory is synced, because
 * until then a power loss can bring it back. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static char aside[4096];
int unlink(const char *path) {
    size_t n = strlen(path);
    if (n > 8 && n < 4000 && strcmp(path + n - 8, "-journal") == 0) {
        snprintf(aside, sizeof aside, "%s.volatile", path);
        return rename(path, aside);
    }
    return ((int (*)(const char *))dlsym(RTLD_NEXT, "unlink"))(path);
}
static int synced(const char *name, int fd) {
    struct stat info;
    int done = ((int (*)(int))dlsym(RTLD_NEXT, name))(fd);
    if (done == 0 && aside[0] && fstat(fd, &info) == 0 && S_ISDIR(info.st_mode)) {
        ((int (*)(const char *))dlsym(RTLD_NEXT, "unlink"))(aside);
        aside[0] = 0;
    }
    return done;
}
int fsync(int fd) { return synced("fsync", fd); }
int fdatasync(int fd) { return synced("fdatasync", fd); }
