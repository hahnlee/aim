// pidfd_getfd: a descriptor of another process opened here.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static int getfd(int pidfd, int fd, unsigned flags) {
  return syscall(SYS_pidfd_getfd, pidfd, fd, flags);
}

// A child that opens files of each kind and tells their numbers.
enum { FILE_, SOCKET, MEMFD, EVENT, PIPE, PATH, PIDFD, KINDS };
static int fds[KINDS], ask[2], pidfd;
static pid_t child;

static void make(void) {
  int tell[2];
  CHECK(pipe(ask) == 0 && pipe(tell) == 0);
  child = fork();
  if (child == 0) {
    char c;
    int pair[2], ends[2];
    close(ask[1]);
    fds[FILE_] = open("/data/local/tmp/getfd", O_RDWR | O_CREAT | O_TRUNC, 0600);
    write(fds[FILE_], "abcdef", 6);
    lseek(fds[FILE_], 2, SEEK_SET);
    socketpair(AF_UNIX, SOCK_SEQPACKET, 0, pair);
    write(pair[1], "message", 7);
    fds[SOCKET] = pair[0];
    fds[MEMFD] = memfd_create("getfd", 0);
    ftruncate(fds[MEMFD], 4096);
    fds[EVENT] = eventfd(5, 0);
    pipe(ends);
    write(ends[1], "pipe", 4);
    fds[PIPE] = ends[0];
    fds[PATH] = open("/data/local/tmp", O_PATH);
    fds[PIDFD] = syscall(SYS_pidfd_open, getpid(), 0);
    write(tell[1], fds, sizeof fds);
    while (read(ask[0], &c, 1) == 1) {
      if (c == 'u') prctl(PR_SET_DUMPABLE, 0);
      if (c == 'd') prctl(PR_SET_DUMPABLE, 1);
      write(tell[1], &c, 1);
    }
    _exit(0);
  }
  close(ask[0]);
  CHECK(read(tell[0], fds, sizeof fds) == sizeof fds);
  ask[0] = tell[0];
  close(tell[1]);
  pidfd = syscall(SYS_pidfd_open, child, 0);
  CHECK(pidfd >= 0);
}

static void tell_child(char c) {
  CHECK(write(ask[1], &c, 1) == 1 && read(ask[0], &c, 1) == 1);
}

static void each_kind(void) {
  char b[16];
  struct stat st;
  for (int kind = 0; kind < KINDS; kind++) {
    int fd = getfd(pidfd, fds[kind], 0);
    // An O_PATH file and a socket's inode pass through the binder host,
    // which this run may lack.
    if (kind == PATH && fd < 0 && errno == ENODEV) continue;
    CHECK(fd >= 0);
    CHECK(fcntl(fd, F_GETFD) == FD_CLOEXEC);
    CHECK(kind == SOCKET || fstat(fd, &st) == 0);
    switch (kind) {
      case FILE_:  // the same open file: its offset moves for both
        CHECK(read(fd, b, 2) == 2 && memcmp(b, "cd", 2) == 0);
        close(fd);
        fd = getfd(pidfd, fds[kind], 0);
        CHECK(lseek(fd, 0, SEEK_CUR) == 4);
        break;
      case SOCKET:
        CHECK(read(fd, b, sizeof b) == 7 && memcmp(b, "message", 7) == 0);
        break;
      case MEMFD:
        CHECK(st.st_size == 4096);
        CHECK(fcntl(fd, F_GET_SEALS) == F_SEAL_SEAL);
        break;
      case EVENT: {
        uint64_t n;
        CHECK(read(fd, &n, 8) == 8 && n == 5);
        break;
      }
      case PIPE:
        CHECK(read(fd, b, sizeof b) == 4 && memcmp(b, "pipe", 4) == 0);
        break;
      case PATH:
        CHECK(S_ISDIR(st.st_mode));
        CHECK(fcntl(fd, F_GETFL) & O_PATH);
        break;
      case PIDFD: {
        struct pollfd p = {.fd = fd, .events = POLLIN};
        CHECK(poll(&p, 1, 0) == 0);
        break;
      }
    }
    close(fd);
  }
}

static void own(void) {
  int self = syscall(SYS_pidfd_open, getpid(), 0);
  int fd = getfd(self, ask[0], 0);
  CHECK(fd >= 0 && fcntl(fd, F_GETFD) == FD_CLOEXEC);
  close(fd);
  CHECK(getfd(self, 999, 0) == -1 && errno == EBADF);
  close(self);
}

static void errors(void) {
  CHECK(getfd(pidfd, fds[0], 1) == -1 && errno == EINVAL);
  CHECK(getfd(-1, fds[0], 0) == -1 && errno == EBADF);
  CHECK(getfd(ask[0], fds[0], 0) == -1 && errno == EBADF);
  CHECK(getfd(pidfd, 999, 0) == -1 && errno == EBADF);
  CHECK(getfd(pidfd, -1, 0) == -1 && errno == EBADF);
  int proc = open("/proc/self", O_RDONLY | O_DIRECTORY);
  CHECK(getfd(proc, 0, 0) == -1 && errno == EBADF);
  close(proc);
}

static void no_free_number(void) {
  struct rlimit old, low;
  int fd = dup(0);
  close(fd);
  CHECK(getrlimit(RLIMIT_NOFILE, &old) == 0);
  low = old;
  low.rlim_cur = fd;
  CHECK(setrlimit(RLIMIT_NOFILE, &low) == 0);
  int r = getfd(pidfd, fds[MEMFD], 0), e = errno;
  CHECK(setrlimit(RLIMIT_NOFILE, &old) == 0);
  CHECK(r == -1 && e == EMFILE);
  fd = getfd(pidfd, fds[MEMFD], 0);
  CHECK(fd >= 0);
  close(fd);
}

// PTRACE_MODE_ATTACH_REALCREDS.
static void permission(void) {
  tell_child('u');
  pid_t other = fork();
  if (other == 0) {
    setresuid(2000, 2000, 2000);
    _exit(getfd(pidfd, fds[MEMFD], 0) == -1 && errno == EPERM ? 0 : 1);
  }
  int status;
  CHECK(waitpid(other, &status, 0) == other && status == 0);
  tell_child('d');
  other = fork();
  if (other == 0) {
    setresuid(2000, 2000, 2000);
    _exit(getfd(pidfd, fds[MEMFD], 0) == -1 && errno == EPERM ? 0 : 1);
  }
  CHECK(waitpid(other, &status, 0) == other && status == 0);
}

static void ended(void) {
  close(ask[1]);
  siginfo_t si;
  CHECK(waitid(P_PID, child, &si, WEXITED | WNOWAIT) == 0);
  CHECK(getfd(pidfd, fds[MEMFD], 0) == -1 && (errno == ESRCH || errno == EPERM));
  CHECK(waitpid(child, NULL, 0) == child);
  CHECK(getfd(pidfd, fds[MEMFD], 0) == -1 && errno == ESRCH);
}

int main(void) {
  make();
  RUN(each_kind);
  RUN(own);
  RUN(errors);
  RUN(no_free_number);
  RUN(permission);
  RUN(ended);
  DONE();
}
