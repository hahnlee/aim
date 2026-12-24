// File syscalls: pipes, dup3, fcntl, stat/statx, getdents64, *at calls,
// renameat2, fallocate, copies (splice through a pipe), memfd seals,
// O_TMPFILE and inotify.
// argv[1] is a writable directory.
#include <dirent.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/inotify.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static char base[256];

static const char* p(const char* name) {
  static char buf[4][512];
  static int n;
  char* b = buf[n++ % 4];
  snprintf(b, 512, "%s/%s", base, name);
  return b;
}

static int make(const char* name, const char* data) {
  int fd = open(p(name), O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
  if (fd >= 0 && data) write(fd, data, strlen(data));
  return fd;
}

static void pipes_and_dup(void) {
  int fds[2];
  CHECK(pipe2(fds, O_CLOEXEC | O_NONBLOCK) == 0);
  CHECK((fcntl(fds[0], F_GETFD) & FD_CLOEXEC) && (fcntl(fds[1], F_GETFL) & O_NONBLOCK));
  char c;
  CHECK(read(fds[0], &c, 1) == -1 && errno == EAGAIN);
  // The size a pipe reports is what it holds, and what it refuses it lacks.
  int size = fcntl(fds[1], F_GETPIPE_SZ);
  CHECK(size >= 4096 && fcntl(fds[0], F_SETPIPE_SZ, 4096) == size);
  CHECK(fcntl(fds[1], F_SETPIPE_SZ, 1 << 30) == -1 && (errno == EPERM || errno == ENOMEM));
  CHECK(fcntl(fds[1], F_GETPIPE_SZ) == size);
  char page[4096] = {0};
  int held = 0;
  while (write(fds[1], page, sizeof page) == sizeof page) held += sizeof page;
  CHECK(errno == EAGAIN && held == size);
  while (read(fds[0], page, sizeof page) > 0) {}
  int null = open("/dev/null", O_RDWR);
  CHECK(fcntl(null, F_GETPIPE_SZ) == -1 && errno == EBADF);
  struct iovec v[2] = {{"ab", 2}, {"cde", 3}};
  CHECK(vmsplice(fds[1], v, 2, 0) == 5);
  char out[4];
  struct iovec w[2] = {{out, 1}, {out + 1, 3}};
  CHECK(vmsplice(fds[0], w, 2, 0) == 4 && !memcmp(out, "abcd", 4));
  CHECK(read(fds[0], &c, 1) == 1 && c == 'e');
  CHECK(vmsplice(fds[1], v, 0, 0) == 0 && vmsplice(fds[1], v, 2, 0x10) == -1 && errno == EINVAL);
  CHECK(vmsplice(null, v, 2, 0) == -1 && errno == EBADF);
  close(null);
  struct iovec big = {malloc(size + 1), size + 1};
  CHECK(vmsplice(fds[1], &big, 1, SPLICE_F_GIFT) > 0);
  while (vmsplice(fds[1], &big, 1, SPLICE_F_NONBLOCK) > 0) {}
  CHECK(errno == EAGAIN);
  free(big.iov_base);
  while (read(fds[0], page, sizeof page) > 0) {}
  int d = dup3(fds[1], 100, O_CLOEXEC);
  CHECK(d == 100 && (fcntl(100, F_GETFD) & FD_CLOEXEC));
  CHECK(dup3(100, 100, 0) == -1 && errno == EINVAL);
  int e = fcntl(fds[0], F_DUPFD_CLOEXEC, 200);
  CHECK(e >= 200 && (fcntl(e, F_GETFD) & FD_CLOEXEC));
  CHECK(write(100, "p", 1) == 1 && read(e, &c, 1) == 1 && c == 'p');
  close(e);
  close(d);
  close(fds[0]);
  close(fds[1]);
}

// Only open and memfd_create give a description O_LARGEFILE, which is
// 0400000 in the kernel (0 for a 64-bit program).
static void largefile_flag(void) {
  const int largefile = 0400000;
  int fds[2], unix_fds[2];
  CHECK(pipe(fds) == 0 && fcntl(fds[0], F_GETFL) == O_RDONLY && fcntl(fds[1], F_GETFL) == O_WRONLY);
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, unix_fds) == 0);
  CHECK(fcntl(unix_fds[0], F_GETFL) == O_RDWR);
  int epoll = epoll_create1(0);
  CHECK(epoll >= 0 && fcntl(epoll, F_GETFL) == O_RDWR);
  int memory = syscall(SYS_memfd_create, "flags", 0);
  CHECK(memory >= 0 && fcntl(memory, F_GETFL) == (O_RDWR | largefile));
  int file = make("flags", NULL);
  CHECK(file >= 0 && fcntl(file, F_GETFL) == (O_RDWR | largefile));
  int device = open("/dev/null", O_WRONLY);
  CHECK(device >= 0 && fcntl(device, F_GETFL) == (O_WRONLY | largefile));
  int dir = open(base, O_RDONLY | O_DIRECTORY);
  CHECK(dir >= 0 && (fcntl(dir, F_GETFL) & largefile));
  CHECK(mkfifo(p("named"), 0600) == 0);
  int fifo = open(p("named"), O_RDWR);
  CHECK(fifo >= 0 && fcntl(fifo, F_GETFL) == (O_RDWR | largefile));
  int all[] = {fds[0], fds[1], unix_fds[0], unix_fds[1], epoll, memory, file, device, dir, fifo};
  for (int i = 0; i < 10; i++) close(all[i]);
  CHECK(unlink(p("flags")) == 0 && unlink(p("named")) == 0);
}

static void stat_layout(void) {
  int fd = make("stat.txt", "12345");
  CHECK(fd >= 0);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 5 && st.st_nlink == 1);
  struct stat st2;
  CHECK(stat(p("stat.txt"), &st2) == 0 && st2.st_ino == st.st_ino && st2.st_dev == st.st_dev);
  CHECK(fstatat(fd, "", &st2, AT_EMPTY_PATH) == 0 && st2.st_ino == st.st_ino);
  CHECK(symlink("stat.txt", p("stat.lnk")) == 0 || errno == EEXIST);
  CHECK(lstat(p("stat.lnk"), &st2) == 0 && S_ISLNK(st2.st_mode));
  CHECK(stat(p("stat.lnk"), &st2) == 0 && st2.st_ino == st.st_ino);
  char link[64];
  ssize_t n = readlinkat(AT_FDCWD, p("stat.lnk"), link, sizeof link);
  CHECK(n == 8 && memcmp(link, "stat.txt", 8) == 0);
  struct statx sx;
  CHECK(statx(AT_FDCWD, p("stat.txt"), 0, STATX_BASIC_STATS, &sx) == 0);
  CHECK(sx.stx_size == 5 && sx.stx_ino == st.st_ino && S_ISREG(sx.stx_mode));
  CHECK((sx.stx_mask & STATX_BASIC_STATS) == STATX_BASIC_STATS);
  CHECK(sx.stx_mtime.tv_sec == st.st_mtim.tv_sec);
  CHECK(stat("/system/bin/sh", &st2) == 0);
  CHECK(stat(p("missing"), &st2) == -1 && errno == ENOENT);
  // Reusing a descriptor must switch between regular and socket metadata.
  int saved = dup(fd), pair[2];
  CHECK(saved >= 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
  CHECK(dup2(pair[0], fd) == fd);
  CHECK(fstat(fd, &st2) == 0 && S_ISSOCK(st2.st_mode));
  CHECK(fstat(pair[0], &st) == 0 && st.st_ino == st2.st_ino);
  CHECK(fchmod(saved, 0600) == 0 && dup2(saved, fd) == fd);
  CHECK(fstat(fd, &st2) == 0 && S_ISREG(st2.st_mode) && (st2.st_mode & 0777) == 0600);
  CHECK(stat(p("stat.txt"), &st) == 0 && st.st_ino == st2.st_ino && st.st_uid == st2.st_uid);
  close(pair[0]);
  close(pair[1]);
  close(saved);
  close(fd);
  unlink(p("stat.lnk"));
  unlink(p("stat.txt"));
}

static void getdents_types(void) {
  CHECK(mkdir(p("d"), 0755) == 0 || errno == EEXIST);
  close(make("d/file", "x"));
  mkdir(p("d/sub"), 0755);
  symlink("file", p("d/link"));
  DIR* d = opendir(p("d"));
  CHECK(d != NULL);
  int seen = 0;
  struct dirent* e;
  while ((e = readdir(d)) != NULL) {
    if (!strcmp(e->d_name, "file")) seen |= e->d_type == DT_REG ? 1 : 0x100;
    if (!strcmp(e->d_name, "sub")) seen |= e->d_type == DT_DIR ? 2 : 0x100;
    if (!strcmp(e->d_name, "link")) seen |= e->d_type == DT_LNK ? 4 : 0x100;
    if (!strcmp(e->d_name, ".")) seen |= 8;
  }
  CHECK(seen == 15);
  rewinddir(d);
  int count = 0;
  while (readdir(d)) count++;
  CHECK(count == 5);
  closedir(d);
  // A tiny buffer still makes progress, one entry at a time.
  int fd = open(p("d"), O_RDONLY | O_DIRECTORY);
  char buf[40];
  int entries = 0;
  long n;
  while ((n = syscall(SYS_getdents64, fd, buf, sizeof buf)) > 0) entries++;
  CHECK(n == 0 && entries == 5);
  close(fd);
  // The image's directories list too.
  d = opendir("/system/bin");
  CHECK(d != NULL);
  count = 0;
  while (readdir(d)) count++;
  CHECK(count > 100);
  closedir(d);
}

static void at_calls(void) {
  int dfd = open(base, O_RDONLY | O_DIRECTORY);
  CHECK(dfd >= 0);
  CHECK(mkdirat(dfd, "at", 0700) == 0 || errno == EEXIST);
  CHECK(unlinkat(dfd, "at", 0) == -1 && errno == EISDIR);
  CHECK(symlinkat("at", dfd, "at.lnk") == 0);
  CHECK(unlinkat(dfd, "at.lnk", AT_REMOVEDIR) == -1 && errno == ENOTDIR);
  CHECK(unlinkat(dfd, "at.lnk", 0) == 0);
  int fd = openat(dfd, "at/f", O_CREAT | O_WRONLY | O_TRUNC, 0600);
  CHECK(fd >= 0);
  CHECK(faccessat(dfd, "at/f", R_OK | W_OK, 0) == 0);
  CHECK(syscall(SYS_faccessat2, dfd, "at/f", R_OK, AT_EACCESS) == 0);
  CHECK(faccessat(dfd, "at/none", F_OK, 0) == -1 && errno == ENOENT);
  CHECK(fchmodat(dfd, "at/f", 0640, 0) == 0);
  struct stat st;
  CHECK(fstatat(dfd, "at/f", &st, 0) == 0 && (st.st_mode & 0777) == 0640);
  CHECK(symlinkat("f", dfd, "at/ref") == 0);
  CHECK(faccessat(dfd, "at/ref", R_OK, 0) == 0);
  CHECK(write(fd, "abc", 3) == 3);
  CHECK(fstatat(dfd, "at/ref", &st, 0) == 0 && st.st_size == 3);
  // Finish a nested absolute link, then the relative target, then the
  // caller's suffix. NOFOLLOW applies only to that final component.
  CHECK(symlinkat(base, dfd, "absolute") == 0);
  CHECK(symlinkat("../absolute/at", dfd, "at/again") == 0);
  CHECK(fstatat(dfd, "at/again//ref", &st, AT_SYMLINK_NOFOLLOW) == 0 && S_ISLNK(st.st_mode));
  CHECK(fstatat(dfd, "at/again//ref", &st, 0) == 0 && S_ISREG(st.st_mode) && st.st_size == 3);
  CHECK(unlinkat(dfd, "at/again", 0) == 0);
  CHECK(unlinkat(dfd, "absolute", 0) == 0);
  CHECK(linkat(dfd, "at/f", dfd, "at/g", 0) == 0);
  CHECK(fstatat(dfd, "at/f", &st, 0) == 0 && st.st_nlink == 2);
  struct timespec ts[2] = {{1000000000, 0}, {1000000000, 500}};
  CHECK(utimensat(dfd, "at/f", ts, 0) == 0);
  CHECK(fstatat(dfd, "at/f", &st, 0) == 0 && st.st_mtim.tv_sec == 1000000000);
  struct timespec omit[2] = {{0, UTIME_NOW}, {0, UTIME_OMIT}};
  CHECK(utimensat(dfd, "at/f", omit, 0) == 0);
  // Darwin's own UTIME_NOW and UTIME_OMIT are no times.
  long invalid[] = {-1, -2, 1000000000};
  for (int i = 0; i < 3; i++) {
    struct timespec bad[2] = {{0, UTIME_OMIT}, {0, invalid[i]}};
    CHECK(utimensat(dfd, "at/f", bad, 0) == -1 && errno == EINVAL);
  }
  CHECK(fstatat(dfd, "at/f", &st, 0) == 0 && st.st_mtim.tv_sec == 1000000000 && st.st_atim.tv_sec > 1000000000);
  CHECK(unlinkat(dfd, "at", 0) == -1 && errno == EISDIR);
  CHECK(unlinkat(dfd, "at/f", 1) == -1 && errno == EINVAL);
  CHECK(unlinkat(dfd, "at/g", 0) == 0);
  CHECK(unlinkat(dfd, "at", AT_REMOVEDIR) == -1 && errno == ENOTEMPTY);
  CHECK(unlinkat(dfd, "at/f", 0) == 0);
  CHECK(faccessat(dfd, "at/ref", F_OK, 0) == -1 && errno == ENOENT);
  CHECK(syscall(SYS_faccessat2, dfd, "at/ref", F_OK, AT_SYMLINK_NOFOLLOW) == 0);
  CHECK(fstatat(dfd, "at/ref", &st, AT_SYMLINK_NOFOLLOW) == 0 && S_ISLNK(st.st_mode));
  CHECK(unlinkat(dfd, "at/ref", 0) == 0);
  CHECK(unlinkat(dfd, "at", AT_REMOVEDIR) == 0);
  CHECK(unlinkat(dfd, "at", 0) == -1 && errno == ENOENT);
  CHECK(mkdirat(dfd, "at", 0700) == 0);
  CHECK(remove(p("at")) == 0);
  // The image is read-only under a path map.
  CHECK(open("/system/build.prop", O_RDWR) == -1 && errno == EROFS);
  CHECK(mkdir("/system/new-dir", 0755) == -1 && errno == EROFS);
  CHECK(access("/system/build.prop", W_OK) == -1 && errno == EROFS);
  close(fd);
  close(dfd);
}

// Following a relative link rechecks search access on its target's parent.
static void openat_link_permissions(void) {
  int dfd = open(base, O_RDONLY | O_DIRECTORY);
  CHECK(dfd >= 0);
  CHECK(mkdirat(dfd, "gate", 0755) == 0);
  CHECK(fchownat(dfd, "gate", 10001, 10001, 0) == 0);
  int fd = make("gate/file", "x");
  CHECK(fd >= 0 && fchmod(fd, 0644) == 0);
  close(fd);
  CHECK(symlinkat("gate/file", dfd, "via") == 0);
  fflush(stdout);
  FORK_OR_SKIP(c);
  if (c == 0) {
    if (setresgid(10001, 10001, 10001) || setresuid(10001, 10001, 10001)) _exit(1);
    int held = openat(dfd, "via", O_RDONLY);
    if (held < 0) _exit(2);
    if (fchmodat(dfd, "gate", 0600, 0)) _exit(3);
    if (openat(dfd, "via", O_RDONLY) != -1 || errno != EACCES) _exit(4);
    if (openat(dfd, "gate/missing", O_RDONLY) != -1 || errno != EACCES) _exit(5);
    if (openat(dfd, "via", O_RDONLY | O_NOFOLLOW) != -1 || errno != ELOOP) _exit(6);
    if (openat(dfd, "via", O_CREAT | O_EXCL | O_WRONLY, 0600) != -1 || errno != EEXIST)
      _exit(7);
    char b;
    if (read(held, &b, 1) != 1 || b != 'x') _exit(8);
    if (fchmodat(dfd, "gate", 0700, 0) || openat(dfd, "via", O_RDONLY) < 0) _exit(9);
    _exit(0);
  }
  int status;
  CHECK(waitpid(c, &status, 0) == c && WIFEXITED(status));
  if (WEXITSTATUS(status)) printf("child failed at step %d\n", WEXITSTATUS(status));
  CHECK(WEXITSTATUS(status) == 0);
  close(dfd);
}

// A fork child knows the owners its parent read, and sees a later chown
// or chmod by either process, as every process sees one inode.
static void owners_across_fork(void) {
  int fd = make("owned", "x");
  CHECK(fd >= 0);
  close(fd);
  CHECK(chown(p("owned"), 10123, 10124) == 0 && chmod(p("owned"), 0640) == 0);
  struct stat st;
  CHECK(stat(p("owned"), &st) == 0 && st.st_uid == 10123 && (st.st_mode & 0777) == 0640);
  int go[2], done[2];
  CHECK(pipe(go) == 0 && pipe(done) == 0);
  fflush(stdout);
  FORK_OR_SKIP(c);
  if (c == 0) {
    char b;
    if (stat(p("owned"), &st) != 0 || st.st_uid != 10123 || st.st_gid != 10124 ||
        (st.st_mode & 0777) != 0640)
      _exit(1);
    if (write(done[1], "r", 1) != 1 || read(go[0], &b, 1) != 1) _exit(2);
    if (stat(p("owned"), &st) != 0 || (st.st_mode & 0777) != 0600 || st.st_uid != 2000) _exit(3);
    _exit(chmod(p("owned"), 0604) == 0 ? 0 : 4);
  }
  char b;
  CHECK(read(done[0], &b, 1) == 1);
  CHECK(chmod(p("owned"), 0600) == 0 && chown(p("owned"), 2000, -1) == 0);
  CHECK(write(go[1], "g", 1) == 1);
  int status;
  CHECK(waitpid(c, &status, 0) == c && WIFEXITED(status));
  if (WEXITSTATUS(status)) printf("child failed at step %d\n", WEXITSTATUS(status));
  CHECK(WEXITSTATUS(status) == 0);
  CHECK(stat(p("owned"), &st) == 0 && (st.st_mode & 0777) == 0604 && st.st_uid == 2000);
  close(go[0]);
  close(go[1]);
  close(done[0]);
  close(done[1]);
  unlink(p("owned"));
}

static void rename2(void) {
  close(make("r1", "one"));
  close(make("r2", "two"));
  CHECK(renameat2(AT_FDCWD, p("r1"), AT_FDCWD, p("r2"), RENAME_NOREPLACE) == -1 && errno == EEXIST);
  CHECK(renameat2(AT_FDCWD, p("r1"), AT_FDCWD, p("r2"), RENAME_EXCHANGE) == 0);
  char b[4] = {0};
  int fd = open(p("r1"), O_RDONLY);
  CHECK(read(fd, b, 3) == 3 && !strcmp(b, "two"));
  close(fd);
  CHECK(rename(p("r1"), p("r3")) == 0);
  CHECK(access(p("r1"), F_OK) == -1 && errno == ENOENT);
  unlink(p("r2"));
  unlink(p("r3"));
}

static void truncate_setid(void) {
  int fd = make("setid", "abc");
  CHECK(fd >= 0 && fchmod(fd, 06750) == 0);
  fflush(stdout);
  FORK_OR_SKIP(c);
  if (c == 0) {
    if (setresgid(10001, 10001, 10001) || setresuid(10001, 10001, 10001)) _exit(1);
    struct stat st;
    if (ftruncate(fd, 1) || fstat(fd, &st) || (st.st_mode & 07777) != 0750) _exit(2);
    if (ftruncate(fd, 5) || fstat(fd, &st) || (st.st_mode & 07777) != 0750) _exit(3);
    _exit(0);
  }
  int status;
  CHECK(waitpid(c, &status, 0) == c && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  close(fd);
  unlink(p("setid"));
}

static void sizes_and_sync(void) {
  int fd = make("size", "abc");
  CHECK(ftruncate(fd, 100000) == 0);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && st.st_size == 100000);
  CHECK(fallocate(fd, 0, 0, 200000) == 0 && fstat(fd, &st) == 0 && st.st_size == 200000);
  CHECK(fallocate(fd, FALLOC_FL_KEEP_SIZE, 0, 300000) == 0 && fstat(fd, &st) == 0 && st.st_size == 200000);
  // The blocks are reserved, past the size with KEEP_SIZE.
  CHECK(st.st_blocks * 512 >= 300000);
  // A sparse file's blocks below its size are reserved too.
  int sparse = open(p("sparse"), O_RDWR | O_CREAT | O_TRUNC, 0600);
  CHECK(sparse >= 0 && ftruncate(sparse, 1 << 20) == 0);
  CHECK(fallocate(sparse, 0, 0, 1 << 20) == 0 && fstat(sparse, &st) == 0);
  CHECK(st.st_size == 1 << 20 && st.st_blocks * 512 >= 1 << 20);
  close(sparse);
  CHECK(fstat(fd, &st) == 0);
  // A reservation the volume cannot hold fails, and the size stays.
  CHECK(fallocate(fd, 0, 0, (off_t)1 << 40) == -1 && errno == ENOSPC);
  CHECK(fstat(fd, &st) == 0 && st.st_size == 200000);
  CHECK(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, 65536) == 0);
  char z;
  CHECK(pread(fd, &z, 1, 0) == 1 && z == 0);
  CHECK(sync_file_range(fd, 0, 0, SYNC_FILE_RANGE_WRITE) == 0);
  CHECK(fsync(fd) == 0 && fdatasync(fd) == 0);
  CHECK(truncate(p("size"), 1) == 0 && fstat(fd, &st) == 0 && st.st_size == 1);
  CHECK(flock(fd, LOCK_EX | LOCK_NB) == 0 && flock(fd, LOCK_UN) == 0);
  struct flock l = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 0, .l_len = 10};
  CHECK(fcntl(fd, F_OFD_SETLK, &l) == 0);
  // An OFD lock and a process lock have different owners: they conflict.
  CHECK(fcntl(fd, F_SETLK, &l) == -1 && errno == EAGAIN);
  l.l_type = F_UNLCK;
  CHECK(fcntl(fd, F_OFD_SETLK, &l) == 0);
  l.l_type = F_WRLCK;
  CHECK(fcntl(fd, F_SETLK, &l) == 0);
  struct flock q = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_len = 10};
  CHECK(fcntl(fd, F_GETLK, &q) == 0 && q.l_type == F_UNLCK);
  struct iovec v[2] = {{"hel", 3}, {"lo", 2}};
  CHECK(pwritev(fd, v, 2, 10) == 5);
  char out[5];
  struct iovec r = {out, 5};
  CHECK(preadv(fd, &r, 1, 10) == 5 && memcmp(out, "hello", 5) == 0);
  close(fd);
  unlink(p("size"));
}

// A hole that starts and ends inside of blocks.
static void hole_in_blocks(void) {
  static char data[3 * 4096], seen[sizeof data];
  memset(data, 'x', sizeof data);
  int fd = make("hole", NULL), keep = FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE;
  off_t holes[][2] = {{0, 5}, {10, 20}, {4000, 200}, {100, 9000}, {4096, 4096}, {9000, 100000}};
  for (int i = 0; i < 6; i++) {
    CHECK(pwrite(fd, data, sizeof data, 0) == sizeof data);
    CHECK(fallocate(fd, keep, holes[i][0], holes[i][1]) == 0);
    CHECK(lseek(fd, 0, SEEK_END) == sizeof data);
    CHECK(pread(fd, seen, sizeof seen, 0) == sizeof seen);
    int wrong = 0;
    for (off_t at = 0; at < sizeof seen; at++) {
      int hole = at >= holes[i][0] && at < holes[i][0] + holes[i][1];
      wrong += seen[at] != (hole ? 0 : 'x');
    }
    CHECK(wrong == 0);
  }
  close(fd);
  unlink(p("hole"));
}

#define FAILS(call, error) CHECK((errno = 0, (call) == -1 && errno == (error)))

// A name that ends in `/` is a directory's, through a symlink too.
static void trailing_slashes(void) {
  close(make("file", "x"));
  mkdir(p("dir"), 0755);
  symlink("file", p("to-file"));
  symlink("dir", p("to-dir"));
  symlink("nowhere", p("to-none"));
  struct stat st;
  const char* files[] = {"file/", "to-file/"};
  for (int i = 0; i < 2; i++) {
    const char* file = p(files[i]);
    FAILS(open(file, O_RDONLY), ENOTDIR);
    FAILS(stat(file, &st), ENOTDIR);
    FAILS(lstat(file, &st), ENOTDIR);
    FAILS(access(file, F_OK), ENOTDIR);
    FAILS(chmod(file, 0600), ENOTDIR);
    FAILS(truncate(file, 0), ENOTDIR);
    FAILS(utimensat(AT_FDCWD, file, NULL, 0), ENOTDIR);
    FAILS(readlink(file, (char[8]){0}, 8), ENOTDIR);
    FAILS(link(file, p("new")), ENOTDIR);
    FAILS(unlink(file), ENOTDIR);
    FAILS(rename(file, p("new")), ENOTDIR);
  }
  CHECK(lstat(p("to-dir/"), &st) == 0 && S_ISDIR(st.st_mode));
  FAILS(readlink(p("to-dir/"), (char[8]){0}, 8), EINVAL);
  FAILS(rmdir(p("to-dir/")), ENOTDIR);
  int fd = open(p("to-dir/"), O_RDONLY | O_NOFOLLOW);
  CHECK(fd >= 0);
  close(fd);
  FAILS(stat(p("to-none/"), &st), ENOENT);
  FAILS(rename(p("file"), p("new/")), ENOTDIR);
  FAILS(link(p("file"), p("new/")), ENOENT);
  FAILS(symlink("file", p("new/")), ENOENT);
  FAILS(symlink("file", p("dir/")), EEXIST);
  CHECK(rename(p("dir/"), p("moved/")) == 0 && mkdir(p("dir/"), 0755) == 0);
  // Nor does open make a directory, or a file by a directory's name.
  FAILS(open(p("new/"), O_RDWR | O_CREAT, 0600), EISDIR);
  FAILS(open(p("dir/"), O_RDONLY | O_CREAT, 0600), EISDIR);
  FAILS(open(p("dir"), O_RDONLY | O_CREAT, 0600), EISDIR);
  FAILS(open(p("dir"), O_RDONLY | O_CREAT | O_EXCL, 0600), EEXIST);
  FAILS(open(p("dir"), O_RDONLY | O_CREAT | O_DIRECTORY, 0600), EINVAL);
  FAILS(access(p("new"), F_OK), ENOENT);
  // A hard link of a symlink is of it, not of what it names.
  CHECK(link(p("to-none"), p("linked")) == 0);
  CHECK(lstat(p("linked"), &st) == 0 && st.st_mode == (S_IFLNK | 0777) && st.st_nlink == 2);
  const char* names[] = {"file", "to-file", "to-dir", "to-none", "linked"};
  for (int i = 0; i < 5; i++) unlink(p(names[i]));
  rmdir(p("dir"));
  rmdir(p("moved"));
}

// posix_fadvise(2) and readahead(2): what they refuse, and that they take
// every range and advice they define.
static void read_ahead(void) {
  int fd = make("ahead", "0123456789");
  CHECK(fd >= 0);
  for (int advice = POSIX_FADV_NORMAL; advice <= POSIX_FADV_NOREUSE; advice++) {
    CHECK(posix_fadvise(fd, 0, 0, advice) == 0);
  }
  CHECK(posix_fadvise(fd, 4, INT64_MAX, POSIX_FADV_WILLNEED) == 0);
  CHECK(posix_fadvise(fd, 100, 1, POSIX_FADV_WILLNEED) == 0);
  CHECK(posix_fadvise(fd, 0, 0, 6) == EINVAL && posix_fadvise(fd, 0, 0, -1) == EINVAL);
  CHECK(posix_fadvise(fd, 0, -1, POSIX_FADV_NORMAL) == EINVAL);
  CHECK(readahead(fd, 0, 10) == 0 && readahead(fd, 100, 10) == 0 && readahead(fd, 0, 0) == 0);
  CHECK(readahead(fd, 0, (size_t)-1) == -1 && errno == EINVAL);
  CHECK(lseek(fd, 0, SEEK_CUR) == 10);
  close(fd);
  CHECK(posix_fadvise(fd, 0, 0, POSIX_FADV_NORMAL) == EBADF);
  CHECK(readahead(fd, 0, 1) == -1 && errno == EBADF);

  int path = open(p("ahead"), O_PATH);
  CHECK(path >= 0 && posix_fadvise(path, 0, 0, POSIX_FADV_NORMAL) == EBADF);
  CHECK(readahead(path, 0, 1) == -1 && errno == EBADF);
  close(path);
  int out = open(p("ahead"), O_WRONLY);
  CHECK(out >= 0 && posix_fadvise(out, 0, 0, POSIX_FADV_WILLNEED) == 0);
  CHECK(readahead(out, 0, 1) == -1 && errno == EBADF);
  close(out);

  int fds[2];
  CHECK(pipe(fds) == 0);
  CHECK(posix_fadvise(fds[0], 0, -1, 6) == ESPIPE);
  CHECK(readahead(fds[0], 0, 1) == -1 && errno == EINVAL);
  CHECK(readahead(fds[1], 0, 1) == -1 && errno == EBADF);
  close(fds[0]);
  close(fds[1]);
  int other[] = {open(base, O_RDONLY | O_DIRECTORY), open("/dev/null", O_RDONLY),
                 socket(AF_UNIX, SOCK_STREAM, 0), epoll_create1(0)};
  for (int i = 0; i < 4; i++) {
    CHECK(other[i] >= 0 && posix_fadvise(other[i], 0, 0, POSIX_FADV_WILLNEED) == 0);
    CHECK(readahead(other[i], 0, 1) == -1 && errno == EINVAL);
    close(other[i]);
  }
  int mem = syscall(SYS_memfd_create, "ahead", 0);
  CHECK(mem >= 0 && posix_fadvise(mem, 0, 0, POSIX_FADV_WILLNEED) == 0 && readahead(mem, 0, 1) == 0);
  close(mem);
}

static void copies(void) {
  int src = make("src", "copy me please");
  int dst = make("dst", NULL);
  off_t off = 5;
  CHECK(sendfile(dst, src, &off, 4) == 4 && off == 9);
  loff_t in = 0, outo = 100;
  CHECK(copy_file_range(src, &in, dst, &outo, 4, 0) == 4 && in == 4 && outo == 104);
  char b[8] = {0};
  CHECK(pread(dst, b, 4, 0) == 4 && !memcmp(b, "me p", 4));
  CHECK(pread(dst, b, 4, 100) == 4 && !memcmp(b, "copy", 4));
  // A large request on a short file advances both implicit offsets only
  // by the bytes copied. An EOF probe leaves them and the suffix alone.
  CHECK(lseek(src, 5, SEEK_SET) == 5 && lseek(dst, 8, SEEK_SET) == 8);
  CHECK(copy_file_range(src, NULL, dst, NULL, 1 << 30, 0) == 9);
  CHECK(copy_file_range(src, NULL, dst, NULL, 1 << 30, 0) == 0);
  CHECK(lseek(src, 0, SEEK_CUR) == 14 && lseek(dst, 0, SEEK_CUR) == 17);
  char tail[9];
  CHECK(pread(dst, tail, 9, 8) == 9 && !memcmp(tail, "me please", 9));
  CHECK(pread(dst, b, 4, 100) == 4 && !memcmp(b, "copy", 4));
  int wo = open(p("src"), O_WRONLY);
  CHECK(wo >= 0);
  CHECK(copy_file_range(wo, NULL, dst, NULL, 1 << 30, 0) == -1 && errno == EBADF);
  CHECK(lseek(dst, 0, SEEK_CUR) == 17);
  close(wo);
  // An output that cannot be written, or appends, takes no input, not
  // even at its end.
  int ro = open(p("dst"), O_RDONLY), append = open(p("dst"), O_WRONLY | O_APPEND);
  CHECK(ro >= 0 && append >= 0);
  for (loff_t at = 0; at <= 14; at += 14) {
    CHECK(lseek(src, at, SEEK_SET) == at);
    loff_t from = at, to = 3;
    CHECK(copy_file_range(src, NULL, ro, NULL, 4, 0) == -1 && errno == EBADF);
    CHECK(copy_file_range(src, &from, ro, &to, 4, 0) == -1 && errno == EBADF);
    CHECK(copy_file_range(src, &from, append, &to, 4, 0) == -1 && errno == EBADF);
    CHECK(sendfile(ro, src, NULL, 4) == -1 && errno == EBADF);
    CHECK(from == at && to == 3 && lseek(src, 0, SEEK_CUR) == at);
  }
  // Neither does a bad output offset.
  loff_t kept = 1;
  CHECK(copy_file_range(src, &kept, dst, (loff_t *)8, 4, 0) == -1 && errno == EFAULT && kept == 1);
  CHECK(pread(dst, b, 4, 0) == 4 && !memcmp(b, "me p", 4));
  int dir = open(p("."), O_RDONLY | O_DIRECTORY), null = open("/dev/null", O_RDWR);
  CHECK(copy_file_range(dir, NULL, dst, NULL, 4, 0) == -1 && errno == EISDIR);
  CHECK(copy_file_range(src, NULL, null, NULL, 4, 0) == -1 && errno == EINVAL);
  close(ro);
  close(append);
  close(dir);
  close(null);
  int pp[2];
  pipe(pp);
  loff_t s0 = 0;
  CHECK(splice(src, &s0, pp[1], NULL, 4, 0) == 4 && s0 == 4);
  CHECK(read(pp[0], b, 4) == 4 && !memcmp(b, "copy", 4));
  close(pp[0]);
  close(pp[1]);
  close(src);
  close(dst);
  unlink(p("src"));
  unlink(p("dst"));
}

// A splice from a socket into a pipe moves what fits at once, even when
// asked for more than the pipe holds; the caller drains the pipe after
// (FileUtils' copy, as PackageInstaller streams an APK).
static void splice_through_a_pipe(void) {
  int sv[2], pp[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && pipe(pp) == 0);
  static char data[256 << 10];
  for (size_t i = 0; i < sizeof(data); i++) data[i] = (char)(i * 7);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(sv[0]);
    size_t sent = 0;
    while (sent < sizeof(data)) {
      ssize_t n = write(sv[1], data + sent, sizeof(data) - sent);
      if (n <= 0) _exit(1);
      sent += n;
    }
    _exit(0);
  }
  close(sv[1]);
  alarm(20);
  int dst = make("spliced", NULL);
  size_t total = 0;
  for (;;) {
    ssize_t t = splice(sv[0], NULL, pp[1], NULL, 512 << 10, SPLICE_F_MOVE | SPLICE_F_MORE);
    CHECK(t >= 0);
    if (t == 0) break;
    while (t > 0) {
      ssize_t m = splice(pp[0], NULL, dst, NULL, t, SPLICE_F_MOVE | SPLICE_F_MORE);
      CHECK(m > 0);
      t -= m;
      total += m;
    }
  }
  alarm(0);
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(total == sizeof(data));
  static char back[256 << 10];
  CHECK(pread(dst, back, sizeof(back), 0) == (ssize_t)sizeof(back) && !memcmp(back, data, sizeof(data)));
  // A full pipe with SPLICE_F_NONBLOCK: EAGAIN instead of waiting.
  char fill[4096] = {0};
  CHECK(fcntl(pp[1], F_SETFL, O_NONBLOCK) == 0);
  while (write(pp[1], fill, sizeof(fill)) > 0) {
  }
  CHECK(fcntl(pp[1], F_SETFL, 0) == 0);
  int src = make("spliced2", "x");
  loff_t o = 0;
  CHECK(splice(src, &o, pp[1], NULL, 1, SPLICE_F_NONBLOCK) == -1 && errno == EAGAIN);
  close(src);
  close(dst);
  close(sv[0]);
  close(pp[0]);
  close(pp[1]);
  unlink(p("spliced"));
  unlink(p("spliced2"));
}

// What a non-blocking socket does not take stays in the pipe.
static void splice_leaves_the_rest_in_the_pipe(void) {
  for (int tcp = 0; tcp < 2; tcp++) {
    int sv[2], pp[2];
    if (tcp) {
      struct sockaddr_in at = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
      socklen_t n = sizeof at;
      int l = socket(AF_INET, SOCK_STREAM, 0);
      CHECK(bind(l, (void*)&at, n) == 0 && listen(l, 1) == 0 && getsockname(l, (void*)&at, &n) == 0);
      sv[1] = socket(AF_INET, SOCK_STREAM, 0);
      CHECK(connect(sv[1], (void*)&at, n) == 0);
      sv[0] = accept(l, NULL, NULL);
      close(l);
    } else {
      CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    }
    CHECK(pipe2(pp, O_NONBLOCK) == 0);
    for (int i = 0; i < 2; i++) CHECK(fcntl(sv[i], F_SETFL, O_NONBLOCK) == 0);
    // Byte i is byte i % 4 of the number i / 4.
#define AT(i) ((unsigned char)((i) / 4 >> (i) % 4 * 8))
    const size_t size = 16 << 20;
    size_t in = 0, held = 0, out = 0;
    int full = 0;
    alarm(20);
    while (out < size) {
      unsigned char page[4096];
      ssize_t n;
      while (in < size) {
        size_t some = size - in < sizeof page ? size - in : sizeof page;
        for (size_t i = 0; i < some; i++) page[i] = AT(in + i);
        if ((n = write(pp[1], page, some)) <= 0) break;
        in += n;
        held += n;
      }
      while (held > 0 && (n = splice(pp[0], NULL, sv[1], NULL, held, SPLICE_F_NONBLOCK)) > 0) held -= n;
      if (held > 0) {
        CHECK(errno == EAGAIN);
        full++;
      }
      // Odd amounts, so that the socket's room is never a whole page.
      unsigned char got[4093];
      for (int i = 0; i < 7 && (n = read(sv[0], got, sizeof got)) > 0; i++) {
        for (int j = 0; j < n; j++, out++) CHECK(got[j] == AT(out));
      }
    }
    alarm(0);
    CHECK(full > 0 && held == 0);
    // An empty pipe is not the socket's matter: EAGAIN, then its end.
    CHECK(splice(pp[0], NULL, sv[1], NULL, 1, 0) == -1 && errno == EAGAIN);
    close(pp[1]);
    CHECK(splice(pp[0], NULL, sv[1], NULL, 1, 0) == 0);
    for (int i = 0; i < 2; i++) close(sv[i]);
    close(pp[0]);
  }
}

static void memfd_and_seals(void) {
  int fd = memfd_create("sysio", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0);
  CHECK(write(fd, "sealed", 6) == 6);
  char link[64] = {0};
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
  CHECK(readlink(path, link, sizeof link) > 0 && !strcmp(link, "/memfd:sysio (deleted)"));
  CHECK(ftruncate(fd, 16384) == 0);
  char* m = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(m != MAP_FAILED && !memcmp(m, "sealed", 6));
  m[0] = 'S';
  char b;
  CHECK(pread(fd, &b, 1, 0) == 1 && b == 'S');
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) == 0);
  CHECK(ftruncate(fd, 100) == -1 && errno == EPERM);
  CHECK(ftruncate(fd, 1 << 20) == -1 && errno == EPERM);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE) == 0);
  CHECK(write(fd, "x", 1) == -1 && errno == EPERM);
  CHECK(mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0) == MAP_FAILED && errno == EPERM);
  CHECK(mmap(NULL, 16384, PROT_READ, MAP_SHARED, fd, 0) != MAP_FAILED);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SEAL) == 0);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EPERM);
  CHECK(fcntl(fd, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE | F_SEAL_SEAL));
  int plain = memfd_create("nosealing", 0);
  CHECK(fcntl(plain, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EPERM);
  close(plain);
  munmap(m, 16384);
  close(fd);
}

static int listed(const char* dir) {
  DIR* d = opendir(dir);
  if (!d) return -1;
  int n = 0;
  struct dirent* e;
  while ((e = readdir(d)) != NULL) n += strcmp(e->d_name, ".") && strcmp(e->d_name, "..");
  closedir(d);
  return n;
}

// O_TMPFILE: an unnamed file in a directory that linkat names later, by
// its /proc/self/fd link (as tombstoned names a tombstone) or by
// AT_EMPTY_PATH, unless it was opened O_EXCL (open(2), linkat(2)).
static void tmpfile_and_linkat(void) {
  CHECK(mkdir(p("tmp"), 0755) == 0);
  int dfd = open(p("tmp"), O_RDONLY | O_DIRECTORY | O_CLOEXEC);
  CHECK(dfd >= 0);
  CHECK(open(p("tmp"), O_TMPFILE | O_RDONLY, 0600) == -1 && errno == EINVAL);
  CHECK(open(p("tmp"), O_TMPFILE | O_CREAT | O_RDWR, 0600) == -1 && errno == EINVAL);
  close(make("tmp-file", "x"));
  CHECK(open(p("tmp-file"), O_TMPFILE | O_RDWR, 0600) == -1 && errno == ENOTDIR);
  int fd = open(p("tmp"), O_TMPFILE | O_WRONLY | O_CLOEXEC, 0640);
  CHECK(fd >= 0);
  CHECK(write(fd, "tomb", 4) == 4);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 4);
  CHECK(listed(p("tmp")) == 0);
  char link[64], target[512], want[512];
  snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
  ssize_t n = readlink(link, target, sizeof target - 1);
  CHECK(n > 0);
  target[n] = 0;
  snprintf(want, sizeof want, "%s/#%llu (deleted)", p("tmp"), (unsigned long long)st.st_ino);
  CHECK(!strcmp(target, want));
  CHECK(linkat(AT_FDCWD, link, dfd, "named", AT_SYMLINK_FOLLOW) == 0);
  CHECK(listed(p("tmp")) == 1);
  // The name is the same file: later writes show through it.
  CHECK(write(fd, "stone", 5) == 5);
  struct stat named;
  CHECK(stat(p("tmp/named"), &named) == 0);
  CHECK(named.st_ino == st.st_ino && named.st_size == 9);
  close(fd);
  // An existing name is not replaced.
  fd = open(p("tmp"), O_TMPFILE | O_RDWR, 0600);
  CHECK(fd >= 0);
  CHECK(linkat(fd, "", dfd, "named", AT_EMPTY_PATH) == -1 && errno == EEXIST);
  CHECK(linkat(fd, "", dfd, "second", AT_EMPTY_PATH) == 0);
  CHECK(listed(p("tmp")) == 2);
  close(fd);
  // With O_EXCL it can never be linked.
  fd = open(p("tmp"), O_TMPFILE | O_RDWR | O_EXCL, 0600);
  CHECK(fd >= 0);
  CHECK(linkat(fd, "", dfd, "never", AT_EMPTY_PATH) == -1 && errno == ENOENT);
  close(fd);
  CHECK(listed(p("tmp")) == 2);
  close(dfd);
}

// No entry survives until read, so a directory snapshot alone loses the batch.
static void inotify_transient(void) {
  CHECK(mkdir(p("batch"), 0700) == 0);
  int in = inotify_init1(IN_NONBLOCK);
  int wd = inotify_add_watch(in, p("batch"), IN_CREATE | IN_DELETE | IN_MOVE);
  CHECK(wd > 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(in);
    if (mkdir(p("batch/a"), 0700) || rename(p("batch/a"), p("batch/b")) || rmdir(p("batch/b"))) _exit(1);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  char buf[4096];
  ssize_t n = read(in, buf, sizeof buf);
  size_t off = 0;
  unsigned cookie = 0;
  unsigned masks[] = {IN_CREATE, IN_MOVED_FROM, IN_MOVED_TO, IN_DELETE};
  for (int i = 0; i < 4; ++i) {
    if (n <= 0 || off + sizeof(struct inotify_event) > (size_t)n) {
      CHECK(0);
      break;
    }
    struct inotify_event* e = (struct inotify_event*)(buf + off);
    CHECK(e->wd == wd && e->mask == (masks[i] | IN_ISDIR));
    CHECK(e->len && !strcmp(e->name, i < 2 ? "a" : "b"));
    if (i == 1) cookie = e->cookie;
    if (i == 2) CHECK(cookie && e->cookie == cookie);
    off += sizeof(*e) + e->len;
  }
  CHECK(n > 0 && off == (size_t)n);
  CHECK(read(in, buf, sizeof buf) == -1 && errno == EAGAIN);
  close(in);
  CHECK(rmdir(p("batch")) == 0);
}

static void inotify_dir(void) {
  mkdir(p("watch"), 0755);
  int in = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
  CHECK(in >= 0);
  int wd = inotify_add_watch(in, p("watch"), IN_CREATE | IN_DELETE | IN_MODIFY | IN_CLOSE_WRITE);
  CHECK(wd > 0);
  char buf[4096];
  CHECK(read(in, buf, sizeof buf) == -1 && errno == EAGAIN);
  int fd = make("watch/new", "data");
  close(fd);
  struct pollfd pf = {.fd = in, .events = POLLIN};
  CHECK(poll(&pf, 1, 1000) == 1);
  ssize_t n = read(in, buf, sizeof buf);
  CHECK(n > 0);
  struct inotify_event* e = (struct inotify_event*)buf;
  CHECK(e->wd == wd && (e->mask & IN_CREATE) && e->len > 0 && !strcmp(e->name, "new"));
  unlink(p("watch/new"));
  CHECK(poll(&pf, 1, 1000) == 1);
  n = read(in, buf, sizeof buf);
  e = (struct inotify_event*)buf;
  CHECK(n > 0 && (e->mask & IN_DELETE) && !strcmp(e->name, "new"));
  CHECK(inotify_rm_watch(in, wd) == 0);
  n = read(in, buf, sizeof buf);
  e = (struct inotify_event*)buf;
  CHECK(n > 0 && (e->mask & IN_IGNORED));
  CHECK(inotify_rm_watch(in, wd) == -1 && errno == EINVAL);
  close(in);
  rmdir(p("watch"));
}

// A write into a file of a watched directory is IN_MODIFY and
// IN_CLOSE_WRITE for its name, also after the directory itself is done
// changing: the file is created empty, then written (WallpaperManagerService
// waits for IN_CLOSE_WRITE on its wallpaper file this way), and an existing
// file is written again; a file renamed away and created anew as well.
static int next_named(int in, uint32_t mask, const char* name) {
  char buf[4096];
  struct pollfd pf = {.fd = in, .events = POLLIN};
  for (int tries = 0; tries < 8 && poll(&pf, 1, 1000) == 1; tries++) {
    ssize_t n = read(in, buf, sizeof buf);
    for (char* q = buf; n > 0 && q < buf + n;) {
      struct inotify_event* e = (struct inotify_event*)q;
      if ((e->mask & mask) && e->len > 0 && !strcmp(e->name, name)) return 1;
      q += sizeof *e + e->len;
    }
  }
  return 0;
}

static void inotify_write_into_entry(void) {
  mkdir(p("written"), 0755);
  int in = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
  CHECK(in >= 0);
  CHECK(inotify_add_watch(in, p("written"), IN_CLOSE_WRITE | IN_CREATE) > 0);
  int fd = open(p("written/w"), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
  CHECK(fd >= 0);
  CHECK(next_named(in, IN_CREATE, "w"));
  CHECK(write(fd, "data", 4) == 4);
  close(fd);
  CHECK(next_named(in, IN_CLOSE_WRITE, "w"));
  CHECK(open(p("written/w"), O_WRONLY | O_CREAT | O_EXCL | O_TRUNC, 0600) == -1 && errno == EEXIST);
  struct stat before;
  CHECK(stat(p("written/w"), &before) == 0 && before.st_size == 4);
  fd = open(p("written/w"), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
  CHECK(fd >= 0 && fstat(fd, &before) == 0 && before.st_size == 0);
  CHECK(fd >= 0 && write(fd, "again", 5) == 5);
  close(fd);
  CHECK(next_named(in, IN_CLOSE_WRITE, "w"));
  CHECK(rename(p("written/w"), p("written/old")) == 0);
  fd = open(p("written/w"), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
  CHECK(fd >= 0);
  CHECK(next_named(in, IN_CREATE, "w"));
  CHECK(write(fd, "new", 3) == 3);
  close(fd);
  CHECK(next_named(in, IN_CLOSE_WRITE, "w"));
  close(in);
  unlink(p("written/w"));
  unlink(p("written/old"));
  rmdir(p("written"));
}

// A change the watch does not ask for queues nothing, so poll and epoll do
// not report the fd readable (a blocking read would wait for an event).
static void inotify_unwatched_changes(void) {
  mkdir(p("quiet"), 0755);
  int in = inotify_init1(IN_CLOEXEC);
  CHECK(in >= 0);
  CHECK(inotify_add_watch(in, p("quiet"), IN_CREATE) > 0);
  CHECK(chmod(p("quiet"), 0700) == 0);
  struct pollfd pf = {.fd = in, .events = POLLIN};
  CHECK(poll(&pf, 1, 300) == 0);
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event ev = {.events = EPOLLIN, .data.fd = in};
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, in, &ev) == 0);
  CHECK(chmod(p("quiet"), 0755) == 0);
  CHECK(epoll_wait(ep, &ev, 1, 300) == 0);
  int fd = make("quiet/new", "data");
  close(fd);
  CHECK(epoll_wait(ep, &ev, 1, 1000) == 1 && ev.events == EPOLLIN);
  char buf[256];
  CHECK(read(in, buf, sizeof buf) > 0);
  close(ep);
  close(in);
  unlink(p("quiet/new"));
  rmdir(p("quiet"));
}

int main(int argc, char** argv) {
  snprintf(base, sizeof base, "%s/fs-%d", argc > 1 ? argv[1] : "/data/local/tmp", getpid());
  mkdir(base, 0755);
  RUN(pipes_and_dup);
  RUN(largefile_flag);
  RUN(stat_layout);
  RUN(getdents_types);
  RUN(at_calls);
  RUN(openat_link_permissions);
  RUN(owners_across_fork);
  RUN(rename2);
  RUN(truncate_setid);
  RUN(sizes_and_sync);
  RUN(hole_in_blocks);
  RUN(trailing_slashes);
  RUN(read_ahead);
  RUN(copies);
  RUN(splice_through_a_pipe);
  RUN(splice_leaves_the_rest_in_the_pipe);
  RUN(memfd_and_seals);
  RUN(tmpfile_and_linkat);
  RUN(inotify_dir);
  RUN(inotify_transient);
  RUN(inotify_unwatched_changes);
  RUN(inotify_write_into_entry);
  DONE();
}
