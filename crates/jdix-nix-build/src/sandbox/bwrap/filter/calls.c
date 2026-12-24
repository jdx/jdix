/* Print what a builder sees of the calls the filter is about: the error, or
 * what it did, and the mode of the file or directory after it. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>
#include <dirent.h>
#include <stdlib.h>

#ifndef SYS_fchmodat2
#define SYS_fchmodat2 452
#endif

static const char *path = "file";

static void prepare(void) {
    unlink("file"); rmdir("dir"); unlink("new"); rmdir("new");
    close(open("file", O_CREAT | O_WRONLY, 0644));
    mkdir("dir", 0755);
}

static void show(const char *call, long mode, long result) {
    int error = result < 0 ? errno : 0;
    struct stat st;
    /* An older kernel has no fchmodat2, but a filter answers for it. */
    printf("%s %lo: %s", call, mode,
           !error ? "ok" : error == EPERM ? "EPERM" : error == EOPNOTSUPP ? "EOPNOTSUPP"
           : error == ENOSYS ? "ENOSYS" : error == ENODATA ? "ENODATA" : strerror(error));
    if (mode) {
        if (lstat(path, &st)) printf(", nothing"); else printf(", %o", st.st_mode & 07777);
    }
    printf("\n");
}

#define FILE_CALL(name, ...) do { prepare(); path = "file"; show(name, m, __VA_ARGS__); } while (0)
#define DIR_CALL(name, ...) do { prepare(); path = "dir"; show(name, m, __VA_ARGS__); } while (0)
#define NEW_CALL(name, ...) do { prepare(); path = "new"; show(name, m, __VA_ARGS__); } while (0)

#ifdef __x86_64__
static long i386(long number, long a, long b, long c, long d, long e) {
    long result;
    __asm__ volatile("int $0x80" : "=a"(result)
                     : "a"(number), "b"(a), "c"(b), "d"(c), "S"(d), "D"(e)
                     : "memory", "r8", "r9", "r10", "r11");
    result = (int)result;
    if (result < 0) { errno = -result; return -1; }
    return result;
}

static int has_i386(void) {
    pid_t child = fork();
    int status;
    if (!child) _exit(i386(20, 0, 0, 0, 0, 0) == getpid() ? 0 : 1);
    return waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status);
}
#endif

int main(void) {
    static const long modes[] = {0755, 01755, 02755, 04755, 06755, 0104644};
    char list[4096];
    int fd;
    umask(0);
    DIR *open_files = opendir("/proc/self/fd");
    for (struct dirent *entry; (entry = readdir(open_files));)
        if (entry->d_name[0] != '.' && atoi(entry->d_name) != dirfd(open_files))
            printf("fd %s\n", entry->d_name);
    closedir(open_files);
    for (unsigned i = 0; i < sizeof modes / sizeof *modes; i++) {
        long m = modes[i];
        prepare(); path = "file"; fd = open("file", O_RDONLY); show("fchmod", m, syscall(SYS_fchmod, fd, m)); close(fd);
        prepare(); path = "dir"; fd = open("dir", O_RDONLY); show("fchmod dir", m, syscall(SYS_fchmod, fd, m)); close(fd);
        FILE_CALL("fchmodat", syscall(SYS_fchmodat, AT_FDCWD, "file", m));
        DIR_CALL("fchmodat dir", syscall(SYS_fchmodat, AT_FDCWD, "dir", m));
        FILE_CALL("fchmodat2", syscall(SYS_fchmodat2, AT_FDCWD, "file", m, AT_SYMLINK_NOFOLLOW));
        NEW_CALL("openat", syscall(SYS_openat, AT_FDCWD, "new", O_CREAT | O_WRONLY, m));
        NEW_CALL("mkdirat", syscall(SYS_mkdirat, AT_FDCWD, "new", m & 07777));
        NEW_CALL("mknodat", syscall(SYS_mknodat, AT_FDCWD, "new", S_IFREG | (m & 07777), 0));
#ifdef __x86_64__
        FILE_CALL("chmod", syscall(SYS_chmod, "file", m));
        DIR_CALL("chmod dir", syscall(SYS_chmod, "dir", m));
        NEW_CALL("open", syscall(SYS_open, "new", O_CREAT | O_WRONLY, m));
        NEW_CALL("creat", syscall(SYS_creat, "new", m));
        NEW_CALL("mkdir", syscall(SYS_mkdir, "new", m & 07777));
        NEW_CALL("mknod", syscall(SYS_mknod, "new", S_IFREG | (m & 07777), 0));
#endif
    }
    prepare(); path = "file"; fd = open("file", O_RDWR);
    show("setxattr", 0, syscall(SYS_setxattr, "file", "user.a", "x", 1, 0));
    show("lsetxattr", 0, syscall(SYS_lsetxattr, "file", "user.a", "x", 1, 0));
    show("fsetxattr", 0, syscall(SYS_fsetxattr, fd, "user.a", "x", 1, 0));
    show("getxattr", 0, syscall(SYS_getxattr, "file", "user.none", list, sizeof list));
    show("lgetxattr", 0, syscall(SYS_lgetxattr, "file", "user.none", list, sizeof list));
    show("fgetxattr", 0, syscall(SYS_fgetxattr, fd, "user.none", list, sizeof list));
    show("listxattr", 0, syscall(SYS_listxattr, "file", list, sizeof list));
    show("llistxattr", 0, syscall(SYS_llistxattr, "file", list, sizeof list));
    show("flistxattr", 0, syscall(SYS_flistxattr, fd, list, sizeof list));
    show("removexattr", 0, syscall(SYS_removexattr, "file", "user.none"));
#ifdef __x86_64__
    long m = 04755;
    /* Without the filter most kernels have no x32 calls at all. */
    FILE_CALL("x32 chmod", syscall(0x40000000 | SYS_chmod, "file", m));
    FILE_CALL("x32 fchmodat", syscall(0x40000000 | SYS_fchmodat, AT_FDCWD, "file", m));
    show("x32 listxattr", 0, syscall(0x40000000 | SYS_listxattr, "file", list, sizeof list));
    if (!has_i386()) { printf("no i386\n"); return 0; }
    /* 32-bit calls need addresses below 4 GiB. */
    char *low = mmap((void *)0x10000000, 4096, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (low == MAP_FAILED) return 3;
    char *file = strcpy(low, "file"), *new = strcpy(low + 16, "new"), *name = strcpy(low + 32, "user.none");
    for (m = 0755; m; m = m == 0755 ? 01755 : m == 01755 ? 02755 : m == 02755 ? 04755 : 0) {
        FILE_CALL("i386 chmod", i386(15, (long)file, m, 0, 0, 0));
        FILE_CALL("i386 fchmodat", i386(306, AT_FDCWD, (long)file, m, 0, 0));
        FILE_CALL("i386 fchmodat2", i386(452, AT_FDCWD, (long)file, m, 0, 0));
        prepare(); path = "file"; fd = open("file", O_RDONLY); show("i386 fchmod", m, i386(94, fd, m, 0, 0, 0)); close(fd);
        NEW_CALL("i386 open", i386(5, (long)new, O_CREAT | O_WRONLY, m, 0, 0));
        NEW_CALL("i386 mkdir", i386(39, (long)new, m, 0, 0, 0));
    }
    prepare(); fd = open("file", O_RDWR);
    show("i386 setxattr", 0, i386(226, (long)file, (long)name, (long)file, 1, 0));
    show("i386 lsetxattr", 0, i386(227, (long)file, (long)name, (long)file, 1, 0));
    show("i386 fsetxattr", 0, i386(228, fd, (long)name, (long)file, 1, 0));
    show("i386 getxattr", 0, i386(229, (long)file, (long)name, (long)low + 64, 99, 0));
    show("i386 lgetxattr", 0, i386(230, (long)file, (long)name, (long)low + 64, 99, 0));
    show("i386 fgetxattr", 0, i386(231, fd, (long)name, (long)low + 64, 99, 0));
    show("i386 listxattr", 0, i386(232, (long)file, (long)low + 64, 99, 0, 0));
    show("i386 llistxattr", 0, i386(233, (long)file, (long)low + 64, 99, 0, 0));
    show("i386 flistxattr", 0, i386(234, fd, (long)low + 64, 99, 0, 0));
    show("i386 removexattr", 0, i386(235, (long)file, (long)name, 0, 0, 0));
#endif
    return 0;
}
