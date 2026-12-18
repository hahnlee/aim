// memfds as Chromium's shared memory uses them: reopened through
// /proc/self/fd with another access mode, sealed, and passed to other
// processes by fork and SCM_RIGHTS. Seals belong to the memfd, not to the
// fd or the process.
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/capability.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

#define PAGE 16384

static int reopen(int fd, int flags) {
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
  return open(path, flags | O_CLOEXEC);
}

static int link_is(int fd, const char* want) {
  char path[64], link[128];
  snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
  ssize_t n = readlink(path, link, sizeof link - 1);
  if (n < 0) return 0;
  link[n] = 0;
  return !strcmp(link, want);
}

static int access_mode(int fd) { return fcntl(fd, F_GETFL) & O_ACCMODE; }

static void reopen_proc_self_fd(void) {
  int fd = memfd_create("chromium-ashmem", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0);
  CHECK(ftruncate(fd, PAGE) == 0);
  CHECK(link_is(fd, "/memfd:chromium-ashmem (deleted)"));
  char* w = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(w != MAP_FAILED);
  strcpy(w, "region");
  int ro = reopen(fd, O_RDONLY);
  CHECK(ro >= 0 && ro != fd);
  CHECK(access_mode(ro) == O_RDONLY && access_mode(fd) == O_RDWR);
  CHECK(link_is(ro, "/memfd:chromium-ashmem (deleted)"));
  // The same memory, through a description with its own offset.
  char b[7] = {0};
  CHECK(read(ro, b, 6) == 6 && !strcmp(b, "region"));
  CHECK(lseek(fd, 0, SEEK_CUR) == 0);
  const char* r = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, ro, 0);
  CHECK(r != MAP_FAILED);
  w[0] = 'R';
  CHECK(r[0] == 'R');
  // Read-only is read-only.
  errno = 0;
  CHECK(write(ro, "x", 1) == -1 && errno == EBADF);
  errno = 0;
  CHECK(mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) == MAP_FAILED &&
        errno == EACCES);
  errno = 0;
  CHECK(fcntl(ro, F_ADD_SEALS, F_SEAL_GROW) == -1 && errno == EPERM);
  // Seals added through one description show through the other.
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) == 0);
  CHECK(fcntl(ro, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_GROW));
  int rw = reopen(fd, O_RDWR);
  CHECK(rw >= 0 && access_mode(rw) == O_RDWR);
  CHECK(fcntl(rw, F_ADD_SEALS, F_SEAL_FUTURE_WRITE) == 0);
  CHECK(fcntl(fd, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE));
  errno = 0;
  CHECK(write(fd, "x", 1) == -1 && errno == EPERM);
  errno = 0;
  CHECK(ftruncate(rw, 0) == -1 && errno == EPERM);
  // O_TRUNC would shrink a shrink-sealed memfd.
  errno = 0;
  CHECK(reopen(fd, O_RDWR | O_TRUNC) == -1 && errno == EPERM);
  // /proc/<pid>/fd names the same thing.
  char path[64];
  snprintf(path, sizeof path, "/proc/%d/fd/%d", getpid(), fd);
  int again = open(path, O_RDONLY | O_CLOEXEC);
  CHECK(again >= 0 && fcntl(again, F_GET_SEALS) == fcntl(fd, F_GET_SEALS));
  close(again);
  close(rw);
  munmap((void*)r, PAGE);
  munmap(w, PAGE);
  close(ro);
  // A reopen outlives the fd it was opened through.
  int keep = reopen(fd, O_RDONLY);
  close(fd);
  CHECK(keep >= 0 && pread(keep, b, 6, 0) == 6 && !strcmp(b, "Region"));
  CHECK(fcntl(keep, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE));
  close(keep);
}

static void seal_rules(void) {
  int fd = memfd_create("rules", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, 0x100) == -1 && errno == EINVAL);
  // F_SEAL_WRITE needs every writable shared mapping gone.
  char* m = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(m != MAP_FAILED);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  munmap(m, PAGE);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  errno = 0;
  CHECK(pwrite(fd, "x", 1, 0) == -1 && errno == EPERM);
  errno = 0;
  CHECK(fallocate(fd, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 0, PAGE) == -1 &&
        errno == EPERM);
  CHECK(ftruncate(fd, 2 * PAGE) == 0);  // WRITE alone does not fix the size
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SEAL) == 0);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK) == -1 && errno == EPERM);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, 0) == -1 && errno == EPERM);
  CHECK(fcntl(fd, F_GET_SEALS) == (F_SEAL_WRITE | F_SEAL_SEAL));
  close(fd);
  // Without MFD_ALLOW_SEALING a memfd is born sealed.
  int plain = memfd_create("plain", MFD_CLOEXEC);
  CHECK(plain >= 0 && fcntl(plain, F_GET_SEALS) == F_SEAL_SEAL);
  close(plain);
  // A file that is not a memfd has no seals.
  int other = open("/proc/self/stat", O_RDONLY | O_CLOEXEC);
  errno = 0;
  CHECK(fcntl(other, F_GET_SEALS) == -1 && errno == EINVAL);
  close(other);
}

static void seals_across_dup(void) {
  int fd = memfd_create("dup", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0);
  int d = dup(fd);
  int d3 = fcntl(fd, F_DUPFD_CLOEXEC, 100);
  CHECK(d >= 0 && d3 >= 100);
  CHECK(fcntl(d, F_ADD_SEALS, F_SEAL_GROW) == 0);
  CHECK(fcntl(fd, F_GET_SEALS) == F_SEAL_GROW && fcntl(d3, F_GET_SEALS) == F_SEAL_GROW);
  close(fd);
  CHECK(fcntl(d3, F_ADD_SEALS, F_SEAL_SEAL) == 0);
  CHECK(fcntl(d, F_GET_SEALS) == (F_SEAL_GROW | F_SEAL_SEAL));
  CHECK(link_is(d3, "/memfd:dup (deleted)"));
  close(d);
  close(d3);
}

// A fork child sees the seals the parent set, and seals it adds are the
// parent's too.
static void seals_across_fork(void) {
  int fd = memfd_create("fork", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    if (fcntl(fd, F_GET_SEALS) != F_SEAL_SHRINK) _exit(2);
    if (ftruncate(fd, 0) == 0 || errno != EPERM) _exit(3);
    if (!link_is(fd, "/memfd:fork (deleted)")) _exit(4);
    int ro = reopen(fd, O_RDONLY);
    if (ro < 0 || access_mode(ro) != O_RDONLY || fcntl(ro, F_GET_SEALS) != F_SEAL_SHRINK) _exit(5);
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE) != 0) _exit(6);
    _exit(0);
  }
  int status = 0;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(fcntl(fd, F_GET_SEALS) == (F_SEAL_SHRINK | F_SEAL_FUTURE_WRITE));
  errno = 0;
  CHECK(write(fd, "x", 1) == -1 && errno == EPERM);
  close(fd);
}

static int send_fd(int sock, int fd) {
  char c = 'f';
  struct iovec iov = {&c, 1};
  char ctl[CMSG_SPACE(sizeof(int))];
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl,
                     .msg_controllen = sizeof ctl};
  struct cmsghdr* h = CMSG_FIRSTHDR(&m);
  h->cmsg_level = SOL_SOCKET;
  h->cmsg_type = SCM_RIGHTS;
  h->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(h), &fd, sizeof fd);
  return sendmsg(sock, &m, 0) == 1 ? 0 : -1;
}

static int recv_fd(int sock) {
  char c;
  struct iovec iov = {&c, 1};
  char ctl[CMSG_SPACE(sizeof(int))];
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl,
                     .msg_controllen = sizeof ctl};
  if (recvmsg(sock, &m, MSG_CMSG_CLOEXEC) != 1) return -1;
  struct cmsghdr* h = CMSG_FIRSTHDR(&m);
  int fd = -1;
  if (h && h->cmsg_type == SCM_RIGHTS) memcpy(&fd, CMSG_DATA(h), sizeof fd);
  return fd;
}

static void fixed_data_across_scm_rights(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(sv[0]);
    int fd = recv_fd(sv[1]);
    if (fd < 0) _exit(1);
    char* all = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    char* tail = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, PAGE);
    if (all == MAP_FAILED || tail == MAP_FAILED || tail[0] != 'P') _exit(2);
    tail[0] = 'C';
    if (all[PAGE] != 'C' || munmap(all, 2 * PAGE)) _exit(3);
    close(fd);
    tail[1] = '!';
    _exit(0);
  }
  close(sv[1]);
  int fd = memfd_create("fixed", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, 2 * PAGE) == 0);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW) == 0);
  CHECK(pwrite(fd, "P", 1, PAGE) == 1);
  CHECK(send_fd(sv[0], fd) == 0);
  close(sv[0]);
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  char data[2];
  CHECK(pread(fd, data, 2, PAGE) == 2 && !memcmp(data, "C!", 2));
  close(fd);
}

// The child learns of the memfds only through the socket, after the fork:
// a read-only one sealed against writes, and one it seals itself.
static void seals_across_scm_rights(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(sv[0]);
    int ro = recv_fd(sv[1]);
    int rw = recv_fd(sv[1]);
    if (ro < 0 || rw < 0) _exit(2);
    if (fcntl(ro, F_GET_SEALS) != (F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE)) _exit(3);
    if (access_mode(ro) != O_RDONLY) _exit(4);
    if (!link_is(ro, "/memfd:chromium-ashmem (deleted)")) _exit(5);
    const char* p = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, ro, 0);
    if (p == MAP_FAILED || strcmp(p, "from parent")) _exit(6);
    if (mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) != MAP_FAILED) _exit(7);
    int again = reopen(ro, O_RDWR);
    if (again < 0 || fcntl(again, F_GET_SEALS) != fcntl(ro, F_GET_SEALS)) _exit(8);
    if (write(again, "x", 1) != -1 || errno != EPERM) _exit(9);
    if (fcntl(rw, F_GET_SEALS) != 0) _exit(10);
    if (write(rw, "child", 5) != 5) _exit(11);
    if (fcntl(rw, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_SEAL) != 0) _exit(12);
    if (write(rw, "x", 1) != -1 || errno != EPERM) _exit(13);
    _exit(0);
  }
  close(sv[1]);
  int fd = memfd_create("chromium-ashmem", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* w = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(w != MAP_FAILED);
  strcpy(w, "from parent");
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE) == 0);
  int ro = reopen(fd, O_RDONLY);
  CHECK(ro >= 0);
  int other = memfd_create("other", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(other >= 0);
  CHECK(send_fd(sv[0], ro) == 0 && send_fd(sv[0], other) == 0);
  int status = 0;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status));
  CHECK(WEXITSTATUS(status) == 0);
  CHECK(fcntl(other, F_GET_SEALS) == (F_SEAL_WRITE | F_SEAL_SEAL));
  char b[6] = {0};
  CHECK(pread(other, b, 5, 0) == 5 && !strcmp(b, "child"));
  errno = 0;
  CHECK(pwrite(other, "x", 1, 0) == -1 && errno == EPERM);
  munmap(w, PAGE);
  close(fd);
  close(ro);
  close(other);
  close(sv[0]);
}

static sigjmp_buf fault_return;
static volatile sig_atomic_t fault_code;
static void catch_fault(int sig, siginfo_t* info, void* context) {
  fault_code = info->si_code;
  siglongjmp(fault_return, sig);
}

static int read_fault(volatile char* p) {
  struct sigaction sa = {.sa_sigaction = catch_fault, .sa_flags = SA_SIGINFO};
  struct sigaction old_bus, old_segv;
  sigaction(SIGBUS, &sa, &old_bus);
  sigaction(SIGSEGV, &sa, &old_segv);
  int sig = sigsetjmp(fault_return, 1);
  if (!sig) (void)*p;
  sigaction(SIGBUS, &old_bus, NULL);
  sigaction(SIGSEGV, &old_segv, NULL);
  return sig;
}

static void executable_eof(void) {
  int fd = memfd_create("eof", MFD_CLOEXEC);
  CHECK(fd >= 0 && ftruncate(fd, PAGE + 1) == 0);
  char* x = mmap(NULL, 3 * PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  CHECK(x != MAP_FAILED);
  CHECK(x[PAGE] == 0 && read_fault(x + 2 * PAGE) == SIGBUS && fault_code == BUS_ADRERR);
  CHECK(ftruncate(fd, PAGE) == 0);
  CHECK(read_fault(x + PAGE) == SIGBUS && fault_code == BUS_ADRERR);
  CHECK(mprotect(x + PAGE, PAGE, PROT_NONE) == 0);
  CHECK(read_fault(x + PAGE) == SIGSEGV && fault_code == SEGV_ACCERR);
  CHECK(mprotect(x + PAGE, PAGE, PROT_READ) == 0 && read_fault(x + PAGE) == SIGBUS);
  CHECK(pwrite(fd, "x", 1, PAGE) == 1 && x[PAGE] == 'x');
  CHECK(read_fault(x + 2 * PAGE) == SIGBUS);
  CHECK(ftruncate(fd, 3 * PAGE) == 0 && x[2 * PAGE] == 0);
  CHECK(ftruncate(fd, 0) == 0 && read_fault(x) == SIGBUS);
  CHECK(munmap(x, 3 * PAGE) == 0);
  close(fd);
}

// The recipient already exists when the sender creates the executable
// object. It extends the object beyond a broker extent, then exits.
static void executable_transfer(void) {
  const off_t tail = 3 * 1024 * 1024;
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(sv[0]);
    int ro = recv_fd(sv[1]);
    char c;
    if (ro < 0 || pread(ro, &c, 1, 0) != 1 || c != 'A') _exit(4);
    char* r = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, ro, 0);
    if (r == MAP_FAILED || mprotect(r, PAGE, PROT_READ | PROT_WRITE) == 0) _exit(5);
    int fd = recv_fd(sv[1]);
    if (fd < 0 || pread(fd, &c, 1, 0) != 1 || c != 'A') _exit(1);
    if (pwrite(fd, "Z", 1, tail) != 1) _exit(2);
    char* w = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (w == MAP_FAILED || w[0] != 'A') _exit(3);
    w[0] = 'B';
    if (r[0] != 'B') _exit(6);
    _exit(0);
  }
  close(sv[1]);
  int fd = memfd_create("transfer", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* x = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  CHECK(x != MAP_FAILED && pwrite(fd, "A", 1, 0) == 1);
  int ro = reopen(fd, O_RDONLY);
  CHECK(ro >= 0 && send_fd(sv[0], ro) == 0);
  close(ro);
  CHECK(send_fd(sv[0], fd) == 0);
  close(sv[0]);
  int status;
  CHECK(waitpid(pid, &status, 0) == pid);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(x[0] == 'B');
  char c;
  CHECK(pread(fd, &c, 1, tail) == 1 && c == 'Z');
  FORK_OR_SKIP(shrinker);
  if (shrinker == 0) {
    if (ftruncate(fd, 0)) _exit(7);
    _exit(0);
  }
  CHECK(waitpid(shrinker, &status, 0) == shrinker && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(read_fault(x) == SIGBUS && fault_code == BUS_ADRERR);
  CHECK(ftruncate(fd, tail + PAGE) == 0);
  CHECK(x[0] == 0 && pread(fd, &c, 1, tail) == 1 && c == 0);
  CHECK(munmap(x, PAGE) == 0);
  close(fd);
}

// Here the child inherits an already converted source, then the parent
// extends it into an entry which did not exist at fork.
static void executable_growth_after_fork(void) {
  int fd = memfd_create("late", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* first = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  CHECK(first != MAP_FAILED);
  int go[2];
  CHECK(pipe(go) == 0);
  const off_t pos = 4 * 1024 * 1024;
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    char c;
    close(go[1]);
    if (read(go[0], &c, 1) != 1) _exit(1);
    if (pread(fd, &c, 1, pos) != 1 || c != 'G') _exit(2);
    if (pwrite(fd, "C", 1, pos + 1) != 1) _exit(3);
    _exit(0);
  }
  close(go[0]);
  CHECK(pwrite(fd, "G", 1, pos) == 1);
  CHECK(write(go[1], "!", 1) == 1);
  close(go[1]);
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  char b[2];
  CHECK(pread(fd, b, 2, pos) == 2 && !memcmp(b, "GC", 2));
  CHECK(munmap(first, PAGE) == 0);
  close(fd);
}

static void executable_growth(void) {
  int fd = memfd_create("grow", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* first = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  CHECK(first != MAP_FAILED);
  CHECK(pwrite(fd, "A", 1, 0) == 1);
  CHECK(pwrite(fd, "Z", 1, 2 * PAGE) == 1);
  CHECK(ftruncate(fd, 4 * PAGE) == 0);
  char* all = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(all != MAP_FAILED);
  CHECK(all[0] == 'A' && all[PAGE] == 0 && all[2 * PAGE] == 'Z' && all[3 * PAGE] == 0);
  all[0] = 'B';
  CHECK(first[0] == 'B');
  int ro = reopen(fd, O_RDONLY);
  CHECK(ro >= 0);
  char* read_view = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, ro, 0);
  CHECK(read_view != MAP_FAILED && read_view[0] == 'B');
  CHECK(mprotect(read_view, PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
  CHECK(mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0) == MAP_FAILED &&
        errno == EACCES);
  munmap(read_view, PAGE);
  close(ro);
  FORK_OR_SKIP(child);
  if (child == 0) {
    if (pwrite(fd, "T", 1, 3 * PAGE) != 1 || first[0] != 'B') _exit(1);
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(all[3 * PAGE] == 'T');
  all[1] = 'C';
  CHECK(ftruncate(fd, 1) == 0 && ftruncate(fd, 4 * PAGE) == 0);
  CHECK(first[0] == 'B' && first[1] == 0 && all[2 * PAGE] == 0);
  int reset = reopen(fd, O_RDWR | O_TRUNC);
  CHECK(reset >= 0 && ftruncate(reset, 4 * PAGE) == 0 && first[0] == 0);
  close(reset);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_GROW) == 0);
  errno = 0;
  CHECK(pwrite(fd, "X", 1, 4 * PAGE) == -1 && errno == EPERM);
  char* tail = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 3 * PAGE);
  CHECK(tail != MAP_FAILED);
  munmap(first, PAGE);
  munmap(all, 4 * PAGE);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  munmap(tail, PAGE);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  close(fd);
}

// Executable conversion must preserve the entire object, including holes
// between views and data outside the mapped range.
static void partial_exec_conversion(void) {
  int fd = memfd_create("partial", MFD_CLOEXEC);
  CHECK(fd >= 0 && ftruncate(fd, 3 * PAGE) == 0);
  CHECK(pwrite(fd, "A", 1, 0) == 1);
  CHECK(pwrite(fd, "Z", 1, 2 * PAGE) == 1);
  char* mid = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, PAGE);
  CHECK(mid != MAP_FAILED);
  if (mid == MAP_FAILED) {
    close(fd);
    return;
  }
  mid[0] = 'M';
  CHECK(mprotect(mid, PAGE, PROT_READ | PROT_EXEC) == 0);
  char c;
  CHECK(pread(fd, &c, 1, 0) == 1 && c == 'A');
  CHECK(pread(fd, &c, 1, 2 * PAGE) == 1 && c == 'Z');
  CHECK(mid[0] == 'M');
  CHECK(pwrite(fd, "X", 1, PAGE) == 1 && mid[0] == 'X');
  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    if (mid[0] != 'X' || pwrite(fd, "Y", 1, PAGE) != 1) _exit(1);
    _exit(0);
  }
  if (child > 0) {
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(mid[0] == 'Y');
    CHECK(pread(fd, &c, 1, PAGE) == 1 && c == 'Y');
  }
  munmap(mid, PAGE);
  close(fd);
}

// What a write seal does to mappings (mm/memfd.c, mm/mmap.c): a read-only
// shared view of a sealed memfd can never be made writable, and any shared
// view of a writable fd, even read-only, may be written, so it keeps
// F_SEAL_WRITE out (EBUSY).
static void seals_and_views(void) {
  int fd = memfd_create("views", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* ro = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
  CHECK(ro != MAP_FAILED);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  // A private view never writes the file.
  munmap(ro, PAGE);
  char* priv = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
  CHECK(priv != MAP_FAILED);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  munmap(priv, PAGE);
  ro = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
  CHECK(ro != MAP_FAILED);
  errno = 0;
  CHECK(mprotect(ro, PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
  CHECK(mprotect(ro, PAGE, PROT_NONE) == 0);
  CHECK(mprotect(ro, PAGE, PROT_READ) == 0);
  errno = 0;
  CHECK(mprotect(ro, PAGE, PROT_READ | PROT_WRITE | PROT_EXEC) == -1 && errno == EACCES);
  // A writable first region must not hide a sealed second region.
  char* pair = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(pair != MAP_FAILED);
  CHECK(mmap(pair + PAGE, PAGE, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0) == pair + PAGE);
  errno = 0;
  CHECK(mprotect(pair, 2 * PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
  CHECK(munmap(pair, 2 * PAGE) == 0);
  // Conversion to executable-capable memory keeps the write denial.
  CHECK(mprotect(ro, PAGE, PROT_READ | PROT_EXEC) == 0);
  errno = 0;
  CHECK(mprotect(ro, PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
  munmap(ro, PAGE);
  close(fd);
  // F_SEAL_FUTURE_WRITE alike, and a view mapped before the seal stays
  // writable.
  fd = memfd_create("future", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* before = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
  CHECK(before != MAP_FAILED);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_FUTURE_WRITE) == 0);
  ro = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
  CHECK(ro != MAP_FAILED);
  errno = 0;
  CHECK(mprotect(ro, PAGE, PROT_READ | PROT_WRITE) == -1 && errno == EACCES);
  CHECK(mprotect(before, PAGE, PROT_READ | PROT_WRITE) == 0);
  before[0] = 'b';
  CHECK(ro[0] == 'b');
  munmap(ro, PAGE);
  munmap(before, PAGE);
  close(fd);
}

// A view that may be written keeps F_SEAL_WRITE out in whichever process
// it is (i_mmap_writable belongs to the file): one a fork child maps
// itself, one it inherited, until it goes or the child exits.
static void views_in_other_processes(void) {
  int fd = memfd_create("elsewhere", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  int up[2], down[2];
  CHECK(pipe(up) == 0 && pipe(down) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    char c;
    char* v = mmap(NULL, PAGE, PROT_READ, MAP_SHARED, fd, 0);
    if (v == MAP_FAILED || write(up[1], "m", 1) != 1) _exit(2);
    if (read(down[0], &c, 1) != 1 || munmap(v, PAGE) != 0) _exit(3);
    if (write(up[1], "u", 1) != 1) _exit(4);
    _exit(0);
  }
  char c;
  CHECK(read(up[0], &c, 1) == 1);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  CHECK(write(down[1], "g", 1) == 1 && read(up[0], &c, 1) == 1);
  int status = 0;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  // The child's view went before it exited.
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  close(fd);
  // A view the child inherits keeps the seal out after the parent's goes.
  fd = memfd_create("inherited", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* v = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(v != MAP_FAILED);
  FORK_OR_SKIP(child);
  if (child == 0) {
    if (write(up[1], "f", 1) != 1 || read(down[0], &c, 1) != 1) _exit(2);
    v[0] = 'c';
    _exit(0);
  }
  CHECK(read(up[0], &c, 1) == 1 && munmap(v, PAGE) == 0);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  CHECK(write(down[1], "g", 1) == 1);
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(pread(fd, &c, 1, 0) == 1 && c == 'c');
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  close(fd);
  // An executable view is backed by shared anonymous memory on Darwin.
  // It still belongs to this memfd for i_mmap_writable.
  fd = memfd_create("executable-view", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  FORK_OR_SKIP(executable);
  if (executable == 0) {
    char* rx = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
    if (rx == MAP_FAILED || write(up[1], "x", 1) != 1) _exit(2);
    close(fd);
    if (read(down[0], &c, 1) != 1) _exit(3);
    _exit(0);
  }
  CHECK(read(up[0], &c, 1) == 1);
  errno = 0;
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == -1 && errno == EBUSY);
  CHECK(write(down[1], "g", 1) == 1);
  CHECK(waitpid(executable, &status, 0) == executable && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) == 0);
  close(fd);
  close(up[0]);
  close(up[1]);
  close(down[0]);
  close(down[1]);
}

static void seal_races_mmap(void) {
  for (int i = 0; i < 24; ++i) {
    int fd = memfd_create("race", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    int sv[2];
    CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
    CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0);
    FORK_OR_SKIP(pid);
    if (pid == 0) {
      char c;
      close(sv[0]);
      if (read(sv[1], &c, 1) != 1) _exit(2);
      char* v = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
      c = v != MAP_FAILED ? 'm' : errno == EPERM ? 's' : 'e';
      if (write(sv[1], &c, 1) != 1 || read(sv[1], &c, 1) != 1) _exit(3);
      _exit(0);
    }
    close(sv[1]);
    CHECK(write(sv[0], "g", 1) == 1);
    int sealed = fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE);
    int error = errno;
    char c;
    CHECK(read(sv[0], &c, 1) == 1);
    CHECK((sealed == 0 && c == 's') || (sealed == -1 && error == EBUSY && c == 'm'));
    CHECK(write(sv[0], "g", 1) == 1);
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    close(sv[0]);
    close(fd);
  }
}

// F_SEAL_EXEC: the exec bits cannot change (shmem_setattr); the rest can.
static void exec_seal_chmod(void) {
  int fd = memfd_create("exec", MFD_CLOEXEC | MFD_ALLOW_SEALING);
  CHECK(fd >= 0);
  struct stat st;
  CHECK(fstat(fd, &st) == 0);
  CHECK(fcntl(fd, F_ADD_SEALS, F_SEAL_EXEC) == 0);
  errno = 0;
  CHECK(fchmod(fd, st.st_mode & 0666) == -1 && errno == EPERM);
  CHECK(fchmod(fd, (st.st_mode & 07777) & ~0060) == 0);
  // A separate description and a procfs chmod see the inode's seal too.
  int again = reopen(fd, O_RDONLY);
  CHECK(again >= 0);
  errno = 0;
  CHECK(fchmod(again, 0600) == -1 && errno == EPERM);
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", again);
  errno = 0;
  CHECK(chmod(path, 0600) == -1 && errno == EPERM);
  CHECK(ftruncate(fd, PAGE) == -1 && errno == EPERM);
  close(again);
  close(fd);
  int noexec = memfd_create("noexec", MFD_CLOEXEC | MFD_NOEXEC_SEAL);
  CHECK(noexec >= 0);
  errno = 0;
  CHECK(fchmod(noexec, 0755) == -1 && errno == EPERM);
  CHECK(fchmod(noexec, 0600) == 0);
  CHECK(fstat(noexec, &st) == 0 && (st.st_mode & 0777) == 0600);
  // F_SEAL_EXEC protects mode bits; it does not deny executable mmap.
  CHECK(ftruncate(noexec, PAGE) == 0);
  void* rx = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, noexec, 0);
  CHECK(rx != MAP_FAILED);
  munmap(rx, PAGE);
  close(noexec);
}

static int scope;

// The exec bits of a memfd made with `flags`, and its seals; -1 if
// memfd_create failed (errno kept).
static int make(unsigned flags, int* seals) {
  int fd = memfd_create("noexec", flags);
  if (fd < 0) return -1;
  struct stat st;
  int exec = fstat(fd, &st) == 0 ? (int)(st.st_mode & 0111) : -2;
  *seals = fcntl(fd, F_GET_SEALS);
  close(fd);
  return exec;
}

static void noexec_sysctl_read(void) {
  char value[8] = {0};
  int fd = open("/proc/sys/vm/memfd_noexec", O_RDONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  CHECK(read(fd, value, sizeof value - 1) > 0 && atoi(value) == scope);
  close(fd);
}

static void noexec_defaults(void) {
  int seals = 0;
  switch (scope) {
    case 0:
      // MFD_EXEC: executable, unsealable without MFD_ALLOW_SEALING.
      CHECK(make(MFD_CLOEXEC, &seals) == 0111 && seals == F_SEAL_SEAL);
      CHECK(make(MFD_ALLOW_SEALING, &seals) == 0111 && seals == 0);
      break;
    case 1:
      // MFD_NOEXEC_SEAL: no exec bits, F_SEAL_EXEC, sealable.
      CHECK(make(MFD_CLOEXEC, &seals) == 0 && seals == F_SEAL_EXEC);
      CHECK(make(MFD_EXEC, &seals) == 0111 && seals == F_SEAL_SEAL);
      break;
    default:
      // Enforced: MFD_EXEC is refused, MFD_NOEXEC_SEAL is the default.
      CHECK(make(MFD_CLOEXEC, &seals) == 0 && seals == F_SEAL_EXEC);
      errno = 0;
      CHECK(make(MFD_EXEC, &seals) == -1 && errno == EACCES);
      CHECK(make(MFD_NOEXEC_SEAL, &seals) == 0 && seals == F_SEAL_EXEC);
      break;
  }
  // Both at once is EINVAL at any scope.
  errno = 0;
  CHECK(make(MFD_EXEC | MFD_NOEXEC_SEAL, &seals) == -1 && errno == EINVAL);
}

static void noexec_sysctl_permissions(void) {
  int fd = open("/proc/sys/vm/memfd_noexec", O_WRONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    struct __user_cap_header_struct h = {.version = _LINUX_CAPABILITY_VERSION_3};
    struct __user_cap_data_struct d[2] = {{0}};
    if (syscall(SYS_capget, &h, d) != 0) _exit(2);
    d[CAP_SYS_ADMIN / 32].effective &= ~(1U << (CAP_SYS_ADMIN % 32));
    if (syscall(SYS_capset, &h, d) != 0) _exit(3);
    // The inherited fd uses the writer's capabilities, before parsing.
    errno = 0;
    if (pwrite(fd, "0", 1, 0) != -1 || errno != EPERM) _exit(4);
    errno = 0;
    if (pwrite(fd, "junk", 4, 0) != -1 || errno != EPERM) _exit(5);
    // UID 0 can still open the 0644 file without CAP_SYS_ADMIN.
    int again = open("/proc/sys/vm/memfd_noexec", O_WRONLY | O_CLOEXEC);
    if (again < 0) _exit(6);
    errno = 0;
    if (write(again, "0", 1) != -1 || errno != EPERM) _exit(7);
    if (setresuid(10001, 10001, 10001) != 0) _exit(8);
    errno = 0;
    if (open("/proc/sys/vm/memfd_noexec", O_WRONLY | O_CLOEXEC) != -1 || errno != EACCES)
      _exit(9);
    _exit(0);
  }
  int status = 0;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  close(fd);
  noexec_sysctl_read();
}

// fork(2): dup aliases keep their file operations through nested forks.
static void noexec_sysctl_fork(void) {
  int fd = open("/proc/sys/vm/memfd_noexec", O_WRONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  int alias = dup(fd);
  CHECK(alias >= 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    errno = 0;
    if (pwrite(fd, "junk", 4, 0) != -1 || errno != EINVAL) _exit(1);
    if (pwrite(alias, "1", 1, 0) != 1) _exit(2);
    pid_t grandchild = fork();
    if (grandchild < 0) _exit(3);
    if (grandchild == 0) {
      struct iovec parts[] = {{"2", 1}, {"\n", 1}};
      if (writev(fd, parts, 2) != 2) _exit(4);
      _exit(0);
    }
    int status;
    if (waitpid(grandchild, &status, 0) != grandchild || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 0) _exit(5);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  int original = scope;
  scope = 2;
  noexec_sysctl_read();
  noexec_defaults();
  char value = '0' + original;
  CHECK(pwrite(alias, &value, 1, 0) == 1);
  scope = original;
  noexec_sysctl_read();
  close(alias);
  close(fd);
}

static void noexec_sysctl_write(void) {
  int fd = open("/proc/sys/vm/memfd_noexec", O_WRONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  for (int n = 0; n <= 2; ++n) {
    char value = '0' + n;
    CHECK(pwrite(fd, &value, 1, 0) == 1);
    scope = n;
    noexec_sysctl_read();
    noexec_defaults();
  }
  for (const char** bad = (const char*[]){"-1", "3", "junk", "4294967296", NULL}; *bad; ++bad) {
    errno = 0;
    CHECK(pwrite(fd, *bad, strlen(*bad), 0) == -1 && errno == EINVAL);
  }
  scope = 2;
  noexec_sysctl_read();
  // The root pid namespace's parent scope is 0, so root can lower it.
  CHECK(pwrite(fd, "0", 1, 0) == 1);
  close(fd);
  scope = 0;
  noexec_sysctl_read();
}

// A failed exec leaves both aliases usable. A successful exec discards
// them, even when the last descriptor was closed before exec.
static void exec_views(const char* program, int keep_fd) {
  int fd = memfd_create("exec-views", MFD_CLOEXEC);
  CHECK(fd >= 0 && ftruncate(fd, PAGE) == 0);
  char* rw = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(rw != MAP_FAILED);
  const char* rx = mmap(NULL, PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
  CHECK(rx != MAP_FAILED);
  if (!keep_fd) CHECK(close(fd) == 0);
  rw[0] = 'a';
  CHECK(execl("/data/local/tmp/no-such-exec", "missing", (char*)NULL) == -1 && errno == ENOENT);
  CHECK(rx[0] == 'a');
  rw[0] = 'b';
  CHECK(rx[0] == 'b');
  if (keep_fd) {
    CHECK(fcntl(fd, F_SETFD, 0) == 0);
    CHECK(lseek(fd, 3, SEEK_SET) == 3);
    char number[32];
    snprintf(number, sizeof number, "%d", fd);
    execl(program, program, "--inherited", number, (char*)NULL);
    CHECK(0);
  }
  execl(program, program, "--replaced", (char*)NULL);
  CHECK(0);
}

static void daemon_description(void) {
  int fd = memfd_create("description", MFD_ALLOW_SEALING);
  CHECK(fd >= 0 && write(fd, "abcd", 4) == 4);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size == 4 && st.st_nlink == 0);
  int alias = dup(fd), other = reopen(fd, O_RDONLY), pair[2];
  CHECK(alias >= 0 && other >= 0 && socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
  CHECK(lseek(alias, 1, SEEK_SET) == 1 && lseek(fd, 0, SEEK_CUR) == 1);
  CHECK(send_fd(pair[0], fd) == 0);
  close(fd);
  close(alias);
  int received = recv_fd(pair[1]);
  char c;
  CHECK(received >= 0 && read(received, &c, 1) == 1 && c == 'b');
  CHECK(read(other, &c, 1) == 1 && c == 'a');
  char* p = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE, received, 0);
  CHECK(p != MAP_FAILED && p[0] == 'a');
  p[0] = 'X';
  CHECK(pread(received, &c, 1, 0) == 1 && c == 'a');
  CHECK(munmap(p, PAGE) == 0);
  CHECK(fallocate(received, 0, 0, PAGE) == 0);
  CHECK(fstat(other, &st) == 0 && st.st_size == PAGE);
  CHECK(fallocate(received, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, 1, 2) == 0);
  char b[4];
  CHECK(pread(other, b, 4, 0) == 4 && !memcmp(b, "a\0\0d", 4));
  close(received);
  close(other);
  close(pair[0]);
  close(pair[1]);
}

static void inherited(int fd) {
  char c;
  CHECK(lseek(fd, 0, SEEK_CUR) == 3);
  CHECK(pread(fd, &c, 1, 0) == 1 && c == 'b');
  CHECK(close(fd) == 0);
}

int main(int argc, char** argv) {
  if (argc == 2 && !strcmp(argv[1], "--transfer")) {
    RUN(daemon_description);
    RUN(executable_transfer);
    RUN(executable_growth_after_fork);
  }
  if (argc == 3 && !strcmp(argv[1], "--inherited")) {
    inherited(atoi(argv[2]));
    DONE();
  }
  if (argc == 2 && !strcmp(argv[1], "--replaced")) {
    DONE();
  }
  if (argc == 2 && (!strcmp(argv[1], "--closed") || !strcmp(argv[1], "--open"))) {
    exec_views(argv[0], !strcmp(argv[1], "--open"));
    return 1;
  }
  if (argc > 1 && !strcmp(argv[1], "--noexec")) {
    scope = argc > 2 ? atoi(argv[2]) : 0;
    RUN(noexec_sysctl_read);
    RUN(noexec_defaults);
    RUN(noexec_sysctl_permissions);
    RUN(noexec_sysctl_fork);
    RUN(noexec_sysctl_write);
    DONE();
  }
  RUN(reopen_proc_self_fd);
  RUN(seal_rules);
  RUN(seals_across_dup);
  RUN(seals_across_fork);
  RUN(seals_across_scm_rights);
  RUN(fixed_data_across_scm_rights);
  RUN(executable_eof);
  RUN(executable_growth);
  RUN(partial_exec_conversion);
  RUN(seals_and_views);
  RUN(views_in_other_processes);
  RUN(seal_races_mmap);
  RUN(exec_seal_chmod);
  DONE();
}
