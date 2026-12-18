// fork(2)'s inherited open file descriptions retain their kernel handlers.
#include <fcntl.h>
#include <stdlib.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/statfs.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static int slurp(const char* path, char* buf, size_t size) {
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) return -1;
  ssize_t n = read(fd, buf, size - 1);
  close(fd);
  if (n < 0) return -1;
  buf[n] = 0;
  return n;
}

static void publication_limit(void) {
  int control = open("/proc/sys/kernel/panic_on_oops", O_PATH | O_CLOEXEC);
  CHECK(control >= 0);
  struct stat node;
  CHECK(fstat(control, &node) == 0 && S_ISREG(node.st_mode));
  CHECK(fchdir(control) == -1 && errno == ENOTDIR);
  CHECK(close(control) == 0);
  const char* status = "/proc/self/status";
  int fd = open(status, O_RDONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  int slot = dup(fd);
  CHECK(slot >= 0 && close(slot) == 0);
  struct rlimit saved;
  CHECK(getrlimit(RLIMIT_NOFILE, &saved) == 0);
  struct rlimit limit = saved;
  limit.rlim_cur = 0;
  CHECK(setrlimit(RLIMIT_NOFILE, &limit) == 0);
  CHECK(open(status, O_RDONLY) == -1 && errno == EMFILE);
  CHECK(open("/sys/fs/selinux/access", O_RDWR) == -1 && errno == EMFILE);
  CHECK(open("/proc/self/mem", O_RDONLY) == -1 && errno == EMFILE);
  char byte;
  CHECK(read(fd, &byte, 1) == 1);
  CHECK(setrlimit(RLIMIT_NOFILE, &saved) == 0);
  // A failed publication must leave the vacant slot available for reuse.
  CHECK(dup2(fd, slot) == slot);
  CHECK(read(slot, &byte, 1) == 1);
  CHECK(close(slot) == 0);
  CHECK(close(fd) == 0);
}

static const char* program;

static void shared_control(void) {
  const char* path = "/proc/sys/kernel/panic_on_oops";
  int fd = open(path, O_RDWR | O_CLOEXEC);
  int other = open(path, O_RDONLY);
  CHECK(fd >= 0 && other >= 0);
  int alias = dup(fd);
  CHECK(alias >= 0 && fcntl(alias, F_GETFD) == 0 && fcntl(fd, F_GETFD) == FD_CLOEXEC);
  struct statfs stats;
  CHECK(fstatfs(other, &stats) == 0);
  CHECK((fcntl(other, F_GETFL) & O_ACCMODE) == O_RDONLY);
  CHECK(write(other, "1", 1) == -1 && errno == EBADF);
  CHECK(mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0) == MAP_FAILED && errno == ENODEV);
  struct pollfd pollfd = {fd, POLLIN | POLLOUT, 0};
  CHECK(poll(&pollfd, 1, 0) == 1 && pollfd.revents == (POLLIN | POLLOUT));
  CHECK(lseek(fd, 0, SEEK_SET) == 0);
  FORK_OR_SKIP(child);
  if (!child) {
    if (fcntl(alias, F_SETFL, O_NONBLOCK) || lseek(alias, 3, SEEK_SET) != 3) _exit(1);
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(lseek(fd, 0, SEEK_CUR) == 3 && lseek(other, 0, SEEK_CUR) == 0);
  CHECK((fcntl(fd, F_GETFL) & O_NONBLOCK) && !(fcntl(other, F_GETFL) & O_NONBLOCK));
  char link[64];
  snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
  int reopened = open(link, O_RDONLY);
  CHECK(reopened >= 0 && lseek(reopened, 0, SEEK_CUR) == 0);
  CHECK(write(reopened, "1", 1) == -1 && errno == EBADF);
  close(reopened);
  int pair[2];
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, pair) == 0);
  char byte = 'x';
  struct iovec io = { &byte, 1 };
  char buf[CMSG_SPACE(sizeof(int))] = {0};
  struct msghdr msg = {.msg_iov = &io, .msg_iovlen = 1, .msg_control = buf, .msg_controllen = sizeof buf};
  struct cmsghdr* c = CMSG_FIRSTHDR(&msg);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &fd, sizeof fd);
  CHECK(sendmsg(pair[0], &msg, 0) == 1);
  CHECK(recvmsg(pair[1], &msg, 0) == 1 && !(msg.msg_flags & MSG_CTRUNC));
  int received;
  memcpy(&received, CMSG_DATA(CMSG_FIRSTHDR(&msg)), sizeof received);
  CHECK(lseek(received, 1, SEEK_CUR) == 4 && lseek(fd, 0, SEEK_CUR) == 4);
  close(received);
  close(pair[0]);
  close(pair[1]);
  FORK_OR_SKIP(exec_child);
  if (!exec_child) {
    char number[32];
    snprintf(number, sizeof number, "%d", alias);
    execl(program, program, "control", number, (char*)NULL);
    _exit(2);
  }
  CHECK(waitpid(exec_child, &status, 0) == exec_child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(lseek(fd, 0, SEEK_CUR) == 5);
  close(alias);
  close(other);
  close(fd);
}

static void ipv6_sysctl(void) {
  const char* path = "/proc/sys/net/ipv6/conf/default/hop_limit";
  char original[32];
  CHECK(slurp(path, original, sizeof original) > 0);
  int fd = open(path, O_RDWR | O_CLOEXEC);
  CHECK(fd >= 0);
  int alias = dup(fd);
  CHECK(alias >= 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    close(fd);
    errno = 0;
    if (pwrite(alias, "0", 1, 0) != -1 || errno != EINVAL) _exit(1);
    struct iovec v[] = {{"12", 2}, {"3\n", 2}};
    if (writev(alias, v, 2) != 4) _exit(2);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  char value[32];
  CHECK(lseek(fd, 0, SEEK_END) == 4);
  CHECK(pread(alias, value, sizeof value, 0) == 4 && !memcmp(value, "123\n", 4));
  CHECK(read(fd, value, sizeof value) == 0);
  CHECK(slurp(path, value, sizeof value) > 0 && !strcmp(value, "123\n"));
  CHECK(pwrite(fd, original, strlen(original), 0) == (ssize_t)strlen(original));
  CHECK(read(alias, value, sizeof value) == (ssize_t)strlen(original));
  CHECK(!memcmp(value, original, strlen(original)));
  close(alias);
  close(fd);
}

static void selinux_transaction(void) {
  int fd = open("/sys/fs/selinux/access", O_RDWR | O_CLOEXEC);
  CHECK(fd >= 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    const char* req = "u:r:servicemanager:s0 u:object_r:service_manager:s0 2 2";
    if (write(fd, req, strlen(req)) != (ssize_t)strlen(req)) _exit(1);
    char reply[64] = {0};
    unsigned allowed, decided;
    if (read(fd, reply, sizeof reply - 1) <= 0 ||
        sscanf(reply, "%x %x", &allowed, &decided) != 2 ||
        allowed != ~0u || decided != ~0u) _exit(2);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  // The reply is in the original shared file, with a shared offset too.
  char reply[64] = {0};
  CHECK(pread(fd, reply, sizeof reply - 1, 0) > 0 && !strncmp(reply, "ffffffff ", 9));
  CHECK(read(fd, reply, sizeof reply) == 0);
  close(fd);
}

static void proc_targets(void) {
  int oom = open("/proc/self/oom_score_adj", O_WRONLY | O_CLOEXEC);
  int comm = open("/proc/self/comm", O_WRONLY | O_CLOEXEC);
  int attr = open("/proc/self/attr/current", O_WRONLY | O_CLOEXEC);
  CHECK(oom >= 0 && comm >= 0 && attr >= 0);
  char original[32];
  CHECK(read(comm, original, 1) == -1 && errno == EBADF);
  CHECK(pread(oom, original, 1, 0) == -1 && errno == EBADF);
  int ro = open("/proc/self/comm", O_RDONLY | O_CLOEXEC);
  CHECK(ro >= 0 && write(ro, "x", 1) == -1 && errno == EBADF);
  CHECK(close(ro) == 0);
  CHECK(slurp("/proc/self/oom_score_adj", original, sizeof original) > 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    // The inherited fd still names the parent, not the child's /proc/self.
    errno = 0;
    if (write(oom, "1001", 4) != -1 || errno != EINVAL) _exit(1);
    if (write(oom, "123", 3) != 3) _exit(2);
    // proc_pid_comm requires the target in the writer's thread group.
    errno = 0;
    if (write(comm, "child", 5) != -1 || errno != EINVAL) _exit(3);
    errno = 0;
    if (write(attr, "u:r:child:s0", 12) != -1 || errno != EPERM) _exit(4);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  char value[32];
  CHECK(slurp("/proc/self/oom_score_adj", value, sizeof value) > 0 && atoi(value) == 123);
  CHECK(write(oom, original, strlen(original)) == (ssize_t)strlen(original));
  close(attr);
  close(comm);
  close(oom);
}

static void tracefs_instances(void) {
  const char* instance = "/sys/kernel/tracing/instances/ndk";
  const char* stream = "/sys/kernel/tracing/instances/ndk/trace_pipe";
  CHECK(open(stream, O_RDONLY) == -1 && errno == ENOENT);
  CHECK(mkdir(instance, 0700) == 0);
  CHECK(mkdir(instance, 0700) == -1 && errno == EEXIST);
  int enable = open("/sys/kernel/tracing/instances/ndk/events/error_report/error_report_end/enable", O_WRONLY);
  CHECK(enable >= 0 && write(enable, "1", 1) == 1);
  close(enable);
  int fd = open(stream, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
  CHECK(fd >= 0);
  char byte;
  CHECK(read(fd, &byte, 1) == -1 && errno == EAGAIN);
  struct pollfd p = { .fd = fd, .events = POLLIN };
  CHECK(poll(&p, 1, 0) == 0 && p.revents == 0);
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event e = { .events = EPOLLIN, .data.fd = fd };
  CHECK(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e) == 0);
  CHECK(epoll_wait(ep, &e, 1, 0) == 0);
  CHECK(fcntl(fd, F_SETFL, 0) == 0);
  CHECK((fcntl(fd, F_GETFL) & O_NONBLOCK) == 0);
  CHECK(poll(&p, 1, 0) == 0 && p.revents == 0);
  CHECK(epoll_wait(ep, &e, 1, 0) == 0);
  close(ep);
  CHECK(rmdir(instance) == -1 && errno == EBUSY);
  int alias = dup(fd);
  CHECK(alias >= 0);
  close(fd);
  CHECK(rmdir(instance) == -1 && errno == EBUSY);
  int gate[2];
  CHECK(pipe(gate) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    close(gate[1]);
    _exit(read(gate[0], &byte, 1) == 1 ? 0 : 1);
  }
  close(gate[0]);
  close(alias);
  CHECK(rmdir(instance) == -1 && errno == EBUSY);
  CHECK(write(gate[1], "x", 1) == 1);
  close(gate[1]);
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(rmdir(instance) == 0);
  CHECK(open(stream, O_RDONLY) == -1 && errno == ENOENT);
}

int main(int argc, char** argv) {
  if (argc == 3 && !strcmp(argv[1], "control"))
    return lseek(atoi(argv[2]), 1, SEEK_CUR) == 5 ? 0 : 3;
  program = argv[0];
  RUN(publication_limit);
  RUN(shared_control);
  RUN(tracefs_instances);
  RUN(ipv6_sysctl);
  RUN(selinux_transaction);
  RUN(proc_targets);
  DONE();
}
