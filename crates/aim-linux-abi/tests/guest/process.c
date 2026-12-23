// Process lifecycle checks run as a guest under linux-run (tests/process.rs).
// Built with the NDK for aarch64-linux-android; every check prints one
// "ok <name>" line or fails with a message and exit status 1.
//
// usage: process CHECK
//        process argv ARGS...   (prints its argv and AT_EXECFN; used as a
//                                script interpreter and exec target)

#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <linux/android/binder.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/capability.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/select.h>
#include <sys/inotify.h>
#include <sys/ioctl.h>
#include <sys/timerfd.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sched.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <linux/futex.h>
#include <linux/rtnetlink.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/uio.h>
#include <sys/utsname.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>

#ifndef PIDFD_NONBLOCK
#define PIDFD_NONBLOCK O_NONBLOCK
#endif

#define CHECK(c, ...)                                   \
  do {                                                  \
    if (!(c)) {                                         \
      fprintf(stderr, "FAIL %s:%d: %s: ", __func__, __LINE__, #c); \
      fprintf(stderr, __VA_ARGS__);                     \
      fprintf(stderr, " (errno %d)\n", errno);          \
      exit(1);                                          \
    }                                                   \
  } while (0)

static const char* self_path;

static int pidfd_open(pid_t pid, unsigned flags) { return syscall(SYS_pidfd_open, pid, flags); }
static int pidfd_send_signal(int fd, int sig) { return syscall(SYS_pidfd_send_signal, fd, sig, NULL, 0); }

// Code that becomes executable in a forked child is rewritten there, and
// its syscall stubs may go into a trampoline island the parent made before
// the fork: the child must run what it wrote.
static void fork_new_code(void) {
  // getpid(): mov x8, #172; svc #0; ret
  static const unsigned code[] = {0xd2801588, 0xd4000001, 0xd65f03c0};
  // Rewriting in the parent first creates the island the child reuses.
  void* first = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(first != MAP_FAILED, "mmap");
  memcpy(first, code, sizeof(code));
  CHECK(mprotect(first, 16384, PROT_READ | PROT_EXEC) == 0, "mprotect");
  CHECK(((pid_t(*)(void))first)() == getpid(), "parent code");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    void* p = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) _exit(2);
    memcpy(p, code, sizeof(code));
    if (mprotect(p, 16384, PROT_READ | PROT_EXEC) != 0) _exit(3);
    _exit(((pid_t(*)(void))p)() == getpid() ? 0 : 4);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "child status %#x", st);
  printf("ok fork_new_code\n");
}

static int mounted(const char* target) {
  char buf[8192] = {0};
  int fd = open("/proc/self/mounts", O_RDONLY);
  if (fd < 0) return -1;
  read(fd, buf, sizeof(buf) - 1);
  close(fd);
  return strstr(buf, target) != NULL;
}

// zygote's storage and app data views: a private mount namespace with bind
// and tmpfs mounts, inherited by a forked child and undone by umount.
static void mount_ns(void) {
  const char* src = "/data/local/tmp/ns-src";
  const char* dst = "/data/local/tmp/ns-dst";
  mkdir(src, 0755);
  mkdir(dst, 0755);
  int fd = open("/data/local/tmp/ns-src/f", O_CREAT | O_WRONLY | O_TRUNC, 0644);
  CHECK(fd >= 0, "create");
  close(fd);
  CHECK(unshare(CLONE_NEWNS) == 0, "unshare");
  CHECK(mount("rootfs", "/", NULL, MS_SLAVE | MS_REC, NULL) == 0, "propagation");
  CHECK(mount(src, dst, NULL, MS_BIND | MS_REC, NULL) == 0, "bind");
  CHECK(access("/data/local/tmp/ns-dst/f", F_OK) == 0, "bound file");
  CHECK(mounted(" /data/local/tmp/ns-dst ") == 1, "listed");
  CHECK(mount("tmpfs", src, "tmpfs", MS_NOSUID, "mode=0751") == 0, "tmpfs");
  CHECK(access("/data/local/tmp/ns-src/f", F_OK) != 0, "tmpfs hides the directory");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) _exit(access("/data/local/tmp/ns-dst/f", F_OK) == 0 ? 0 : 1);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child view");
  CHECK(umount2(src, MNT_DETACH) == 0 && umount2(dst, 0) == 0, "umount");
  CHECK(umount2(dst, 0) == -1 && errno == EINVAL, "not a mount");
  CHECK(access("/data/local/tmp/ns-dst/f", F_OK) != 0, "unbound");
  CHECK(mount("none", dst, "sdcardfs", 0, NULL) == -1 && errno == ENODEV, "unknown fs");
  CHECK(unshare(CLONE_NEWNET) == -1 && errno == EINVAL, "no network namespaces");
  printf("ok mount_ns\n");
}

// installd's restorecon: every file has a SELinux label (unlabeled until
// set), and guest attributes round-trip without the host's showing.
static void xattrs(void) {
  const char* p = "/data/local/tmp/xattr-f";
  int fd = open(p, O_CREAT | O_WRONLY | O_TRUNC, 0644);
  CHECK(fd >= 0, "create");
  char buf[128];
  ssize_t n = lgetxattr(p, "security.selinux", buf, sizeof(buf));
  CHECK(n > 0 && strcmp(buf, "u:object_r:unlabeled:s0") == 0, "unlabeled");
  const char* label = "u:object_r:app_data_file:s0";
  CHECK(lsetxattr(p, "security.selinux", label, strlen(label) + 1, 0) == 0, "set label");
  n = getxattr(p, "security.selinux", buf, sizeof(buf));
  CHECK(n == (ssize_t)strlen(label) + 1 && strcmp(buf, label) == 0, "label");
  CHECK(getxattr(p, "security.selinux", buf, 4) == -1 && errno == ERANGE, "too small");
  CHECK(fsetxattr(fd, "user.k", "v", 1, XATTR_CREATE) == 0, "fset");
  CHECK(fsetxattr(fd, "user.k", "w", 1, XATTR_CREATE) == -1 && errno == EEXIST, "create twice");
  CHECK(fgetxattr(fd, "user.k", buf, sizeof(buf)) == 1 && buf[0] == 'v', "fget");
  n = listxattr(p, buf, sizeof(buf));
  CHECK(n == (ssize_t)sizeof("security.selinux\0user.k"), "list");
  CHECK(removexattr(p, "user.k") == 0, "remove");
  CHECK(getxattr(p, "user.k", buf, sizeof(buf)) == -1 && errno == ENODATA, "removed");
  CHECK(getxattr("/data/local/tmp/absent", "security.selinux", buf, sizeof(buf)) == -1 &&
            errno == ENOENT,
        "absent file");
  close(fd);
  unlink(p);
  printf("ok xattrs\n");
}

// libbase's SendFileDescriptors with no fds sends a bare SCM_RIGHTS
// header; Linux delivers the data without a control message.
static void empty_rights(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, sv) == 0, "socketpair");
  char cbuf[CMSG_SPACE(sizeof(int))] = {0};
  char byte = 'x';
  struct iovec iov = {&byte, 1};
  struct msghdr m = {0};
  m.msg_iov = &iov;
  m.msg_iovlen = 1;
  m.msg_control = cbuf;
  m.msg_controllen = CMSG_SPACE(0);
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(0);
  CHECK(sendmsg(sv[0], &m, 0) == 1, "send");
  memset(cbuf, 0, sizeof(cbuf));
  byte = 0;
  m.msg_controllen = sizeof(cbuf);
  CHECK(recvmsg(sv[1], &m, 0) == 1 && byte == 'x', "recv");
  CHECK(m.msg_controllen == 0 && CMSG_FIRSTHDR(&m) == NULL, "no control message");
  close(sv[0]);
  close(sv[1]);
  printf("ok empty_rights\n");
}

// bionic's debuggerd handler: a "pseudothread" with its own file table
// (CLONE_THREAD without CLONE_FILES) closes every fd, opens /dev/null as
// fd 0; the spawner waits on the tid word and keeps its own fds.
static volatile pid_t pseudo_tid = -1;
struct pseudo_arg {
  pid_t group;
  int report;
};
static int pseudo_fn(void* arg) {
  // A thread: getpid(2) is its thread group's, gettid its own.
  struct pseudo_arg* a = arg;
  char ok = syscall(__NR_getpid) == a->group && syscall(__NR_gettid) != a->group ? 'g' : 'b';
  if (write(a->report, &ok, 1) != 1) _exit(2);
  for (int i = 0; i < 1024; i++) syscall(__NR_close, i);
  int fd = open("/dev/null", O_RDWR);
  _exit(fd == 0 ? 0 : 1);
}
static void private_table_clone(void) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  static char stack[64 * 1024];
  static struct pseudo_arg arg;
  arg = (struct pseudo_arg){getpid(), p[1]};
  pid_t tid = clone(pseudo_fn, stack + sizeof(stack),
                    CLONE_THREAD | CLONE_SIGHAND | CLONE_VM | CLONE_CHILD_SETTID |
                        CLONE_CHILD_CLEARTID,
                    &arg, NULL, NULL, (pid_t*)&pseudo_tid);
  CHECK(tid > 0, "clone");
  while (pseudo_tid == -1) syscall(__NR_futex, &pseudo_tid, FUTEX_WAIT, -1, NULL, NULL, 0);
  while (pseudo_tid != 0) syscall(__NR_futex, &pseudo_tid, FUTEX_WAIT, pseudo_tid, NULL, NULL, 0);
  char c;
  CHECK(read(p[0], &c, 1) == 1 && c == 'g', "the pseudothread's getpid is its group's");
  CHECK(write(p[1], "x", 1) == 1, "the spawner's fds stay open");
  CHECK(read(p[0], &c, 1) == 1 && c == 'x', "read back");
  close(p[0]);
  close(p[1]);
}

static void own_files_thread(void) {
  private_table_clone();
  printf("ok own_files_thread\n");
}

// libbpf_android's synchronizeKernelRCU: a PF_KEY socket opens and closes.
static void pf_key(void) {
  int fd = socket(15 /* AF_KEY */, SOCK_RAW | SOCK_CLOEXEC, 2 /* PF_KEY_V2 */);
  CHECK(fd >= 0, "socket");
  CHECK(close(fd) == 0, "close");
  CHECK(socket(15, SOCK_DGRAM, 2) == -1 && errno == EAFNOSUPPORT, "only raw v2");
  printf("ok pf_key\n");
}

// A process's oom_score_adj (proc(5), Linux's proc_oom_score_adj_write):
// its own value, read back by itself and by others, inherited by a fork
// child and written from another process (lmkd for ActivityManager);
// kstrtoint of the stripped text, EINVAL outside [-1000, 1000]; without
// CAP_SYS_RESOURCE it cannot go below the floor a privileged write set.
static int read_adj(pid_t pid) {
  char path[64], buf[32] = {0};
  snprintf(path, sizeof path, "/proc/%d/oom_score_adj", pid);
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) return -10000;
  ssize_t n = read(fd, buf, sizeof buf - 1);
  close(fd);
  return n > 0 ? atoi(buf) : -10001;
}

static int write_adj(pid_t pid, const char* text) {
  char path[64];
  snprintf(path, sizeof path, "/proc/%d/oom_score_adj", pid);
  int fd = open(path, O_WRONLY | O_CLOEXEC);
  if (fd < 0) return -errno;
  int r = write(fd, text, strlen(text)) < 0 ? -errno : 0;
  close(fd);
  return r;
}

static void oom_score_adj(void) {
  pid_t me = getpid();
  CHECK(read_adj(me) == 0, "initial value %d", read_adj(me));
  CHECK(write_adj(me, "500") == 0 && read_adj(me) == 500, "own write");
  CHECK(write_adj(me, "abc") == -EINVAL, "not a number");
  CHECK(write_adj(me, "1001") == -EINVAL, "above the range");
  CHECK(write_adj(me, " 0x10\n") == 0 && read_adj(me) == 16, "hex, stripped");
  int go[2], done[2];
  CHECK(pipe(go) == 0 && pipe(done) == 0, "pipes");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    int ok = read_adj(getpid()) == 16;
    char c;
    write(done[1], "r", 1);
    read(go[0], &c, 1);
    ok = ok && read_adj(getpid()) == -17;
    // A privileged write set the floor; without CAP_SYS_RESOURCE the value
    // cannot go below it.
    ok = ok && write_adj(getpid(), "300") == 0;
    struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct d[2];
    ok = ok && syscall(SYS_capget, &h, d) == 0;
    d[0].effective &= ~(1u << CAP_SYS_RESOURCE);
    ok = ok && syscall(SYS_capset, &h, d) == 0;
    ok = ok && write_adj(getpid(), "200") == -EACCES && read_adj(getpid()) == 300;
    ok = ok && write_adj(getpid(), "400") == 0 && read_adj(getpid()) == 400;
    _exit(ok ? 0 : 1);
  }
  char c;
  CHECK(read(done[0], &c, 1) == 1, "child ready");
  CHECK(read_adj(child) == 16, "the child's value, read from outside");
  CHECK(write_adj(child, "-17") == 0 && read_adj(child) == -17, "write from outside");
  CHECK(read_adj(me) == 16, "the writer's own value unchanged");
  write(go[1], "g", 1);
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st) && WEXITSTATUS(st) == 0,
        "the child saw it, and its floor");
  printf("ok oom_score_adj\n");
}

// random(4): any process may write /dev/random and /dev/urandom (mode
// 0666); the bytes are mixed in without entropy credit and every write
// returns its length, through dup and fork too. Reads stay random.
static void random_writes(void) {
  const char* paths[] = {"/dev/urandom", "/dev/random"};
  char buf[64];
  memset(buf, 0x5a, sizeof(buf));
  for (int i = 0; i < 2; i++) {
    int fd = open(paths[i], O_WRONLY | O_CLOEXEC);
    CHECK(fd >= 0, "open %s", paths[i]);
    CHECK(write(fd, buf, sizeof(buf)) == sizeof(buf), "write %s", paths[i]);
    CHECK(write(fd, buf, 0) == 0, "empty write");
    struct iovec iov[2] = {{buf, 10}, {buf, 20}};
    CHECK(writev(fd, iov, 2) == 30, "writev");
    CHECK(pwrite(fd, buf, 7, 0) == 7, "pwrite");
    int d = dup(fd);
    CHECK(d >= 0 && write(d, buf, 5) == 5, "write through dup");
    close(d);
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) _exit(write(fd, buf, 3) == 3 ? 0 : 1);
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "write in a fork child");
    close(fd);
  }
  int fd = open("/dev/urandom", O_RDWR | O_CLOEXEC);
  CHECK(fd >= 0 && write(fd, buf, 8) == 8, "read-write open");
  char a[16] = {0}, b[16] = {0};
  CHECK(read(fd, a, sizeof(a)) == sizeof(a) && read(fd, b, sizeof(b)) == sizeof(b), "read");
  CHECK(memcmp(a, b, sizeof(a)) != 0, "two reads the same");
  close(fd);
  printf("ok random_writes\n");
}

// Darwin kqueues are local to one process. Linux shares the interest
// list, disabled one-shot state and unread events with the whole table.
static void clone_watch_round(int inherited) {
  const char* path = "/data/local/tmp/shared-watch";
  int file = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
  int p[2], q[2], ids[3];
  CHECK(file >= 0 && !pipe(p) && !pipe(q), "watch setup");
  int counter = eventfd(1, EFD_NONBLOCK);
  CHECK(counter >= 0, "counter");
  if (inherited) {
    ids[0] = epoll_create1(EPOLL_CLOEXEC);
    ids[1] = inotify_init1(IN_CLOEXEC | IN_NONBLOCK);
    CHECK(ids[0] >= 0 && ids[1] >= 0, "parent queues");
    CHECK(inotify_add_watch(ids[1], path, IN_ATTRIB) > 0, "parent watch");
  }
  pid_t child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
  CHECK(child >= 0, "clone watches");
  struct epoll_event e = {.events = EPOLLIN | EPOLLONESHOT, .data.u64 = 0x1234567800000001ULL};
  struct inotify_event event;
  struct pollfd ready = {.fd = child ? q[0] : p[0], .events = POLLIN};
  char c;
  if (!child) {
    if (!inherited) {
      ids[0] = epoll_create1(EPOLL_CLOEXEC);
      ids[1] = inotify_init1(IN_CLOEXEC | IN_NONBLOCK);
    }
    CHECK(ids[0] >= 0 && !epoll_ctl(ids[0], EPOLL_CTL_ADD, counter, &e), "add");
    ids[2] = inotify_add_watch(ids[1], path, IN_MODIFY);
    CHECK(ids[1] >= 0 && ids[2] > 0, "watch");
    CHECK(write(q[1], ids, sizeof(ids)) == sizeof(ids), "ready");
    CHECK(poll(&ready, 1, 3000) == 1 && read(p[0], &c, 1) == 1, "consumed");
    CHECK(!epoll_wait(ids[0], &e, 1, 0), "duplicate one-shot");
    CHECK(fcntl(ids[0], F_GETFL) & O_NONBLOCK, "shared status flags");
    CHECK(read(ids[1], &event, sizeof(event)) < 0 && errno == EAGAIN, "duplicate event");
    CHECK(write(q[1], "r", 1) == 1, "rearm");
    CHECK(poll(&ready, 1, 3000) == 1 && read(p[0], &c, 1) == 1, "modified");
    CHECK(epoll_wait(ids[0], &e, 1, 500) == 1 && e.data.u64 == 42, "changed interest");
    CHECK(!epoll_ctl(ids[0], EPOLL_CTL_DEL, counter, NULL), "delete");
    CHECK(read(ids[1], &event, sizeof(event)) == sizeof(event) &&
          event.wd == ids[2] && event.mask == IN_IGNORED, "removed watch");
    _exit(0);
  }
  CHECK(poll(&ready, 1, 3000) == 1 && read(q[0], ids, sizeof(ids)) == sizeof(ids), "ready");
  CHECK(fcntl(ids[0], F_GETFD) == FD_CLOEXEC && fcntl(ids[1], F_GETFD) == FD_CLOEXEC, "watch slots");
  CHECK(epoll_wait(ids[0], &e, 1, 500) == 1 && e.data.u64 == 0x1234567800000001ULL, "interest");
  CHECK(!fcntl(ids[0], F_SETFL, O_NONBLOCK), "change shared status");
  CHECK(inotify_add_watch(ids[1], path, IN_MASK_ADD | IN_ATTRIB) == ids[2], "update mask");
  CHECK(write(file, "x", 1) == 1, "modify");
  struct pollfd notify = {.fd = ids[1], .events = POLLIN};
  CHECK(poll(&notify, 1, 1000) == 1 && read(ids[1], &event, sizeof(event)) == sizeof(event)
        && event.wd == ids[2] && event.mask == IN_MODIFY, "notification");
  CHECK(write(p[1], "c", 1) == 1 && poll(&ready, 1, 3000) == 1 && read(q[0], &c, 1) == 1, "drained");
  e.events = EPOLLIN | EPOLLONESHOT;
  e.data.u64 = 42;
  CHECK(!epoll_ctl(ids[0], EPOLL_CTL_MOD, counter, &e), "rearm");
  CHECK(!inotify_rm_watch(ids[1], ids[2]), "remove");
  CHECK(write(p[1], "m", 1) == 1, "modified");
  int st;
  CHECK(waitpid(child, &st, 0) == child && st == 0, "watch child %#x", st);
  CHECK(epoll_ctl(ids[0], EPOLL_CTL_DEL, counter, NULL) < 0 && errno == ENOENT, "deleted");
  CHECK(read(ids[1], &event, sizeof(event)) < 0 && errno == EAGAIN, "duplicate ignored");
  CHECK(!unlink(path), "unlink");
  CHECK(!close(ids[0]) && !close(ids[1]) && !close(file) && !close(counter), "close watches");
  CHECK(!close(p[0]) && !close(p[1]) && !close(q[0]) && !close(q[1]), "close pipes");
}

static void* write_edge(void* arg) {
  usleep(30000);
  return write(*(int*)arg, "w", 1) == 1 ? NULL : arg;
}

// Each writer leaves the pipe readable until both copies of the kqueue
// have been checked. An edge belongs to the epoll instance, not the waiter.
static void shared_edges(int private_table, int untraced) {
  int a[2], b[2], p[2], q[2];
  CHECK(!pipe(a) && !pipe(b) && !pipe(p) && !pipe(q), "pipes");
  int ep = epoll_create1(0);
  CHECK(ep >= 0, "epoll");
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 1};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "first");
  e.data.u64 = 2;
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, b[0], &e), "second");
  // Rebuilding the child's kqueue must not replay the first edge or
  // suppress the second, still pending at clone.
  CHECK(write(a[1], "a", 1) == 1 && epoll_wait(ep, &e, 1, 500) == 1 &&
        e.data.u64 == 1 && write(b[1], "b", 1) == 1, "before clone");
  e.events = EPOLLIN | EPOLLET;
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e) == -1 && errno == EEXIST, "duplicate add");
  int alias = dup(ep);
  CHECK(alias >= 0, "edge alias");
  int flags = (private_table ? 0 : CLONE_FILES) | (untraced ? CLONE_UNTRACED : 0);
  pid_t child = flags ? syscall(__NR_clone, flags | SIGCHLD, 0, 0, 0, 0) : fork();
  CHECK(child >= 0, "clone");
  struct pollfd peer = {.fd = child ? q[0] : p[0], .events = POLLIN};
  char c;
  if (!child) {
    if (private_table) {
      CHECK(close(ep) == 0 && dup2(p[0], ep) == ep, "reuse child epoll slot");
      ep = alias;
    }
    struct epoll_event before[2];
    int count = epoll_wait(ep, before, 2, 500);
    CHECK(count == 1 && before[0].data.u64 == 2, "inherited edges %d", count);
    CHECK(write(q[1], "r", 1) == 1, "inherited");
    for (int i = 0; i < 5; i++) {
      CHECK(poll(&peer, 1, 3000) == 1 && read(p[0], &c, 1) == 1, "parent %d", i);
      int n = epoll_wait(ep, &e, 1, i >= 3 ? 150 : 0);
      CHECK(n >= 0, "child wait");
      c = n ? e.data.u64 : 0;
      CHECK(write(q[1], &c, 1) == 1, "reply");
    }
    _exit(0);
  }
  if (private_table) CHECK(!close(alias), "drop parent alias");
  CHECK(poll(&peer, 1, 3000) == 1 && read(q[0], &c, 1) == 1, "inherited");
  CHECK(!epoll_wait(ep, &e, 1, 0), "consumed pending edge");
  CHECK(read(a[0], &c, 1) == 1 && read(b[0], &c, 1) == 1, "drain");
  CHECK(write(a[1], "a", 1) == 1, "first write");
  CHECK(epoll_wait(ep, &e, 1, 1000) == 1 && e.data.u64 == 1, "first edge");
  e.events = EPOLLIN | EPOLLET;
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e) == -1 && errno == EEXIST, "duplicate add");
  CHECK(write(p[1], "r", 1) == 1 && poll(&peer, 1, 3000) == 1 &&
        read(q[0], &c, 1) == 1 && !c, "duplicate edge %d", c);
  CHECK(read(a[0], &c, 1) == 1 && write(a[1], "b", 1) == 1, "next edge");
  CHECK(write(b[1], "c", 1) == 1 && write(p[1], "r", 1) == 1, "two ready");
  CHECK(poll(&peer, 1, 3000) == 1 && read(q[0], &c, 1) == 1 && (c == 1 || c == 2), "first of two");
  CHECK(epoll_wait(ep, &e, 1, 500) == 1 && e.data.u64 == 3-c, "other edge %llu vs %d",
        (unsigned long long)e.data.u64, c);
  CHECK(!epoll_wait(ep, &e, 1, 0), "parent drained");
  CHECK(write(p[1], "r", 1) == 1 && poll(&peer, 1, 3000) == 1 &&
        read(q[0], &c, 1) == 1 && !c, "child drained");
  e.events = EPOLLIN | EPOLLET;
  e.data.u64 = 3;
  CHECK(!epoll_ctl(ep, EPOLL_CTL_MOD, a[0], &e), "rearm");
  CHECK(write(p[1], "r", 1) == 1, "race");
  int n = epoll_wait(ep, &e, 1, 80);
  CHECK(poll(&peer, 1, 3000) == 1 && read(q[0], &c, 1) == 1, "race result");
  CHECK((n == 1 && e.data.u64 == 3 && !c) || (!n && c == 3), "winners %d %d", n, c);
  CHECK(read(a[0], &c, 1) == 1, "drain before sleep");
  pthread_t writer;
  CHECK(!pthread_create(&writer, NULL, write_edge, &a[1]), "delayed writer");
  CHECK(write(p[1], "r", 1) == 1, "sleeping waiters");
  n = epoll_wait(ep, &e, 1, 150);
  void* result;
  CHECK(!pthread_join(writer, &result) && !result, "join writer");
  CHECK(poll(&peer, 1, 3000) == 1 && read(q[0], &c, 1) == 1, "wake result");
  CHECK((n == 1 && e.data.u64 == 3 && !c) || (!n && c == 3), "wake winners %d %d", n, c);
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "child status");
  CHECK(!epoll_wait(ep, &e, 1, 0), "duplicate after exit");
  CHECK(dup3(b[0], a[0], 0) == a[0], "reuse slot");
  e.events = EPOLLIN | EPOLLET;
  e.data.u64 = 4;
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "add replacement");
  CHECK(epoll_wait(ep, &e, 1, 500) == 1 && e.data.u64 == 4, "replacement edge");
}

static void fork_epoll_last_alias(void) {
  int a[2], b[2], sync[2];
  CHECK(!pipe(a) && !pipe(b) && !pipe(sync), "pipes");
  int ep = epoll_create1(0), alias = dup(a[0]);
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 83};
  CHECK(alias >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "inherited add");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  char byte;
  if (!child) {
    close(sync[0]);
    CHECK(dup2(b[0], a[0]) == a[0] && !close(alias), "drop last local alias");
    CHECK(write(b[1], "x", 1) == 1 && !epoll_wait(ep, &e, 1, 0), "unrelated pipe");
    CHECK(read(b[0], &byte, 1) == 1 && read(b[0], &byte, 1) == 1, "writer private");
    CHECK(write(a[1], "a", 1) == 1, "inherited write");
    CHECK(epoll_wait(ep, &e, 1, 1000) == 1 && e.data.u64 == 83, "inherited edge");
    e = (struct epoll_event){.events = EPOLLOUT | EPOLLONESHOT, .data.u64 = 84};
    CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, a[1], &e), "watch private writer");
    CHECK(write(sync[1], "r", 1) == 1, "writer ready");
    CHECK(read(b[0], &byte, 1) == 1, "exit");
    _exit(0);
  }
  close(sync[1]);
  CHECK(!close(alias) && !close(a[1]), "drop writer");
  CHECK(write(b[1], "s", 1) == 1, "writer private");
  CHECK(read(sync[0], &byte, 1) == 1, "registered writer");
  CHECK(epoll_wait(ep, &e, 1, 0) == 1 && e.data.u64 == 84, "remote writer");
  CHECK(read(a[0], &byte, 1) == 1, "drain");
  CHECK(write(b[1], "g", 1) == 1, "signal");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "last alias child");
  struct pollfd reader = {.fd = a[0], .events = POLLIN};
  CHECK(poll(&reader, 1, 1000) == 1 && (reader.revents & POLLHUP) &&
        !read(a[0], &byte, 1), "EOF after writer exit");
  puts("ok fork_epoll_last_alias");
}

static void fork_epoll_remote(void) {
  int go[2], ack[2], a[2];
  CHECK(!pipe(go) && !pipe(ack), "sync");
  int ep = epoll_create1(0);
  CHECK(ep >= 0, "queue");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  char byte;
  struct epoll_event e;
  if (!child) {
    close(go[1]);
    close(ack[0]);
    CHECK(read(go[0], &byte, 1) == 1, "start");
    CHECK(write(ack[1], "r", 1) == 1, "waiting");
    CHECK(epoll_wait(ep, &e, 1, 1000) == 1 && e.data.u64 == 81 &&
          (e.events & EPOLLIN), "remote edge");
    CHECK(!epoll_wait(ep, &e, 1, 0), "remote edge replay");
    CHECK(write(ack[1], "r", 1) == 1 && read(go[0], &byte, 1) == 1, "modified");
    CHECK(epoll_wait(ep, &e, 1, 0) == 1 && e.data.u64 == 82, "remote one shot");
    CHECK(write(ack[1], "r", 1) == 1 && read(go[0], &byte, 1) == 1, "closed");
    CHECK(!epoll_wait(ep, &e, 1, 20), "stale registration");
    _exit(0);
  }
  close(go[0]);
  close(ack[1]);
  CHECK(!pipe(a), "private pipe");
  e = (struct epoll_event){.events = EPOLLIN | EPOLLET, .data.u64 = 81};
  CHECK(write(go[1], "g", 1) == 1 && read(ack[0], &byte, 1) == 1, "waiter");
  usleep(30000);
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "add");
  usleep(30000);
  CHECK(write(a[1], "x", 1) == 1 && read(ack[0], &byte, 1) == 1, "delivery");
  CHECK(!epoll_wait(ep, &e, 1, 0), "local edge replay");
  e = (struct epoll_event){.events = EPOLLIN | EPOLLONESHOT, .data.u64 = 82};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_MOD, a[0], &e), "modify");
  CHECK(write(go[1], "g", 1) == 1 && read(ack[0], &byte, 1) == 1, "one shot");
  CHECK(!epoll_wait(ep, &e, 1, 0), "local one-shot replay");
  CHECK(!epoll_ctl(ep, EPOLL_CTL_MOD, a[0], &e) && !close(a[0]), "last close");
  struct pollfd writer = {.fd = a[1], .events = POLLOUT};
  CHECK(poll(&writer, 1, 0) == 1 && (writer.revents & POLLERR), "reader retained");
  CHECK(write(go[1], "g", 1) == 1, "finish");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "remote child");
  puts("ok fork_epoll_remote");
}

// Reuse the watched number for a different pipe in the child. Both
// processes still hold the first pipe, but at different numbers.
static void fork_epoll_control(void) {
  int a[2], b[2], go[2], ack[2];
  CHECK(!pipe(a) && !pipe(b) && !pipe(go) && !pipe(ack), "pipes");
  int ep = epoll_create1(0), alias = dup(a[0]);
  CHECK(ep >= 0 && alias >= 0, "queue and alias");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  char byte;
  struct epoll_event e;
  if (!child) {
    close(go[1]);
    close(ack[0]);
    CHECK(dup2(b[0], a[0]) == a[0], "replace watched number");
    CHECK(write(ack[1], "r", 1) == 1, "ready");
    CHECK(read(go[0], &byte, 1) == 1, "registered");
    CHECK(!epoll_wait(ep, &e, 1, 0), "unrelated replacement reported");
    CHECK(write(a[1], "a", 1) == 1, "write target");
    CHECK(epoll_wait(ep, &e, 1, 1000) == 1 && e.data.u64 == 12, "one shot");
    CHECK(write(ack[1], "r", 1) == 1 && read(go[0], &byte, 1) == 1, "deleted");
    CHECK(!epoll_wait(ep, &e, 1, 0), "deleted registration");
    _exit(0);
  }
  close(go[0]);
  close(ack[1]);
  CHECK(!close(alias) && read(ack[0], &byte, 1) == 1, "child ready");
  e = (struct epoll_event){.events = EPOLLIN | EPOLLONESHOT, .data.u64 = 12};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "add");
  CHECK(write(b[1], "b", 1) == 1 && write(go[1], "g", 1) == 1, "unrelated write");
  CHECK(read(ack[0], &byte, 1) == 1, "delivered");
  CHECK(!epoll_wait(ep, &e, 1, 0), "one-shot replay");
  e = (struct epoll_event){.events = EPOLLIN, .data.u64 = 13};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_MOD, a[0], &e), "rearm");
  CHECK(!epoll_ctl(ep, EPOLL_CTL_DEL, a[0], NULL), "delete");
  CHECK(write(go[1], "g", 1) == 1, "finish");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "control child");
  puts("ok fork_epoll_control");
}

static void fork_edges(void) {
  shared_edges(1, 0);
  puts("ok fork_edges");
}

static void untraced_edges(void) {
  shared_edges(1, 1);
  puts("ok untraced_edges");
}

static void clone_edges(void) {
  shared_edges(0, 0);
  puts("ok clone_edges");
}

static void clone_watches(void) {
  clone_watch_round(0);
  clone_watch_round(1);
  puts("ok clone_watches");
}

// A shared signal mask selects each reader's own pending signals.
// A shared pidfd always names the same process, even after exit.
static void clone_poll_files(void) {
  int p[2], q[2], pidfd = -1;
  CHECK(!pipe(p) && !pipe(q), "pipes");
  uint64_t first = 1ULL << (SIGUSR1 - 1), second = 1ULL << (SIGUSR2 - 1);
  uint64_t both = first | second;
  CHECK(!syscall(__NR_rt_sigprocmask, SIG_BLOCK, &both, NULL, 8), "block");
  pid_t child = syscall(__NR_clone, CLONE_FILES | CLONE_PIDFD | SIGCHLD, 0, &pidfd, 0, 0);
  CHECK(child >= 0, "clone pidfd");
  struct pollfd wake = {.fd = child ? q[0] : p[0], .events = POLLIN};
  int fds[2];
  uint32_t info[32];
  if (!child) {
    CHECK(poll(&wake, 1, 3000) == 1 && read(p[0], &pidfd, sizeof(pidfd)) == sizeof(pidfd), "pidfd slot");
    CHECK(fcntl(pidfd, F_GETFD) == FD_CLOEXEC && !pidfd_send_signal(pidfd, 0), "clone pidfd shared");
    fds[0] = pidfd_open(getppid(), PIDFD_NONBLOCK);
    fds[1] = syscall(__NR_signalfd4, -1, &first, 8, O_NONBLOCK | O_CLOEXEC);
    CHECK(fds[0] >= 0 && fds[1] >= 0, "create");
    // Raw clone bypasses bionic's cached PID reset.
    CHECK(!kill(syscall(__NR_getpid), SIGUSR2), "queue child signal");
    CHECK(write(q[1], fds, sizeof(fds)) == sizeof(fds), "slots");
    struct pollfd signal = {.fd = fds[1], .events = POLLIN};
    CHECK(poll(&signal, 1, 2000) == 1 && (signal.revents & POLLIN), "mask wake");
    CHECK(poll(&wake, 1, 3000) == 1 && read(p[0], info, 1) == 1, "ack");
    CHECK(!(fcntl(fds[0], F_GETFL) & O_NONBLOCK) && !(fcntl(fds[1], F_GETFL) & O_NONBLOCK), "status");
    CHECK(read(fds[1], info, sizeof(info)) == sizeof(info) && info[0] == SIGUSR2, "child signal");
    _exit(0);
  }
  CHECK(pidfd >= 0 && write(p[1], &pidfd, sizeof(pidfd)) == sizeof(pidfd), "send pidfd");
  CHECK(poll(&wake, 1, 3000) == 1 && read(q[0], fds, sizeof(fds)) == sizeof(fds), "receive slots");
  for (int i = 0; i < 2; i++) {
    CHECK(fcntl(fds[i], F_GETFD) == FD_CLOEXEC && (fcntl(fds[i], F_GETFL) & O_NONBLOCK), "flags %d", i);
    CHECK(!fcntl(fds[i], F_SETFL, 0), "set status");
  }
  CHECK(!pidfd_send_signal(fds[0], SIGUSR1), "parent signal");
  struct pollfd signal = {.fd = fds[1], .events = POLLIN};
  CHECK(poll(&signal, 1, 1000) == 1 && read(fds[1], info, sizeof(info)) == sizeof(info) &&
        info[0] == SIGUSR1, "parent signal");
  usleep(20000);
  CHECK(syscall(__NR_signalfd4, fds[1], &second, 8, 0) == fds[1], "new mask");
  int pending = poll(&signal, 1, 0);
  CHECK(!pending, "child signal leaked %d revents=%x", pending, signal.revents);
  CHECK(write(p[1], "x", 1) == 1, "ack");
  struct pollfd exited = {.fd = pidfd, .events = POLLIN};
  CHECK(poll(&exited, 1, 3000) == 1 && (exited.revents & POLLIN), "child exit");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "child status %#x", status);
  CHECK(pidfd_send_signal(pidfd, 0) == -1 && errno == ESRCH, "reaped");
  puts("ok clone_poll_files");
}

// The caller's limit applies even when another member of the same file
// table lowered its own limit below the destination.
static void clone_replace(void) {
  int p[2], q[2];
  CHECK(!pipe(p) && !pipe(q), "pipes");
  int old = open("/data/local/tmp/process", O_RDONLY);
  int src = open("/data/local/tmp/process", O_RDONLY);
  CHECK(old >= 0 && src >= 0, "open");
  CHECK(lseek(old, 7, SEEK_SET) == 7 && lseek(src, 19, SEEK_SET) == 19, "offsets");
  int dst = fcntl(old, F_DUPFD_CLOEXEC, 321);
  CHECK(dst >= 321 && fcntl(dst+1, F_GETFD) == -1, "target slots");
  struct rlimit limits;
  CHECK(!getrlimit(RLIMIT_NOFILE, &limits), "limits");
  pid_t child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
  CHECK(child >= 0, "clone");
  char c;
  if (!child) {
    struct rlimit low = limits;
    low.rlim_cur = 256;
    CHECK(!setrlimit(RLIMIT_NOFILE, &low), "lower limit");
    CHECK(dup3(src, dst, 0) == -1 && errno == EBADF, "over-limit replacement");
    CHECK(dup3(src, dst+1, 0) == -1 && errno == EBADF, "over-limit vacant slot");
    CHECK(fcntl(src, F_DUPFD, dst) == -1 && errno == EINVAL, "over-limit minimum");
    CHECK(fcntl(dst, F_GETFD) == FD_CLOEXEC && lseek(dst, 0, SEEK_CUR) == 7, "original");
    CHECK(write(q[1], "r", 1) == 1, "ready");
    CHECK(read(p[0], &c, 1) == 1, "parent done");
    CHECK(fcntl(dst, F_GETFD) == 0 && lseek(dst, 0, SEEK_CUR) == 19, "replacement");
    CHECK(fcntl(dst+1, F_GETFD) == FD_CLOEXEC && lseek(dst+1, 0, SEEK_CUR) == 7, "new slot");
    CHECK(!getrlimit(RLIMIT_NOFILE, &low) && low.rlim_cur == 256, "limit changed");
    low.rlim_cur = 0;
    CHECK(!setrlimit(RLIMIT_NOFILE, &low), "zero limit");
    CHECK(dup(src) == -1 && errno == EMFILE, "dup at limit");
    CHECK(eventfd(0, 0) == -1 && errno == EMFILE, "event at limit");
    CHECK(open("/data/local/tmp/process", O_RDONLY) == -1 && errno == EMFILE, "open at limit");
    const char* name = "/data/local/tmp/clone-limit";
    CHECK(open(name, O_CREAT | O_EXCL | O_WRONLY, 0600) == -1 && errno == EMFILE, "create at limit");
    CHECK(access(name, F_OK) == -1 && errno == ENOENT, "failed open created a file");
    pid_t copy = fork();
    CHECK(copy >= 0, "fork at limit");
    if (!copy) {
      CHECK(fcntl(dst, F_GETFD) == 0 && lseek(dst, 0, SEEK_CUR) == 19, "inherited slot");
      CHECK(dup(src) == -1 && errno == EMFILE, "inherited limit");
      _exit(0);
    }
    int status;
    CHECK(waitpid(copy, &status, 0) == copy && status == 0, "private child");
    CHECK(!setrlimit(RLIMIT_NOFILE, &limits), "restore limit");
    _exit(0);
  }
  CHECK(read(q[0], &c, 1) == 1, "child ready");
  CHECK(fcntl(dst, F_GETFD) == FD_CLOEXEC && lseek(dst, 0, SEEK_CUR) == 7, "parent original");
  CHECK(fcntl(dst+1, F_GETFD) == -1 && errno == EBADF, "still vacant");
  int replaced = dup3(src, dst, 0);
  int created = dup3(old, dst+1, O_CLOEXEC);
  CHECK(write(p[1], "r", 1) == 1, "parent done");
  int status;
  CHECK(waitpid(child, &status, 0) == child, "wait");
  CHECK(replaced == dst && created == dst+1 && status == 0, "replace %d create %d status %#x",
        replaced, created, status);
  puts("ok clone_replace");
}

// Both hosts may finish a blocking descriptor creation at the same time.
// Once published, every slot must identify the same file in both processes.
static void clone_file_slots(void) {
  enum { N = 12 };
  int p[2], q[2];
  CHECK(!pipe(p) && !pipe(q), "pipes");
  struct sockaddr_un addr = {.sun_family = AF_UNIX};
  int n = snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1, "clone-slots-%d", getpid());
  socklen_t len = sizeof(addr.sun_family) + 1 + n;
  int server = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
  CHECK(server >= 0 && !bind(server, (struct sockaddr*)&addr, len) && !listen(server, 2*N), "listen");
  for (int i = 0; i < 2*N; i++) {
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(client >= 0 && !connect(client, (struct sockaddr*)&addr, len), "connect %d", i);
    CHECK(write(client, &i, sizeof(i)) == sizeof(i), "send %d", i);
  }
  int channel[2], files[2];
  CHECK(!socketpair(AF_UNIX, SOCK_DGRAM, 0, channel), "rights pair");
  files[0] = open("/data/local/tmp/process", O_RDONLY | O_CLOEXEC);
  files[1] = p[1];
  CHECK(files[0] >= 0, "rights file");
  char payload = 'x';
  struct iovec iov = {&payload, 1};
  char control[CMSG_SPACE(sizeof(files))] = {0};
  struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control,
                       .msg_controllen = sizeof(control)};
  struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
  header->cmsg_level = SOL_SOCKET;
  header->cmsg_type = SCM_RIGHTS;
  header->cmsg_len = CMSG_LEN(sizeof(files));
  memcpy(CMSG_DATA(header), files, sizeof(files));
  for (int i = 0; i < 2; i++) CHECK(sendmsg(channel[0], &msg, 0) == 1, "send rights");
  pid_t child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
  CHECK(child >= 0, "clone");
  int mine[3*N], other[3*N];
  for (int i = 0; i < N; i++) {
    mine[i] = open("/data/local/tmp/process", O_RDONLY | O_CLOEXEC);
    CHECK(mine[i] >= 0, "concurrent open %d", i);
    CHECK(lseek(mine[i], child ? 0 : 1, SEEK_SET) == (child ? 0 : 1), "offset");
    mine[2*N+i] = i % 2 ? dup(mine[i]) : fcntl(mine[i], F_DUPFD_CLOEXEC, 50);
    CHECK(mine[2*N+i] >= (i % 2 ? 0 : 50), "dup %d", i);
    mine[N+i] = accept4(server, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    CHECK(mine[N+i] >= 0, "concurrent accept %d", i);
  }
  CHECK(write(child ? p[1] : q[1], mine, sizeof(mine)) == sizeof(mine), "send slots");
  struct pollfd slots = {.fd = child ? q[0] : p[0], .events = POLLIN};
  CHECK(poll(&slots, 1, 3000) == 1 && read(slots.fd, other, sizeof(other)) == sizeof(other), "receive slots");
  for (int i = 0; i < 3*N; i++) {
    for (int j = 0; j < 3*N; j++) CHECK(mine[j] != other[i], "slot reused");
    if (i >= 2*N) {
      CHECK(fcntl(other[i], F_GETFD) == (i % 2 ? 0 : FD_CLOEXEC), "alias flags");
      CHECK(lseek(other[i], 0, SEEK_CUR) == (child ? 2 : 1), "alias offset");
      continue;
    }
    CHECK(fcntl(other[i], F_GETFD) == FD_CLOEXEC, "peer flags");
    if (i < N) {
      char c;
      CHECK(read(other[i], &c, 1) == 1 && c == (child ? 'E' : 0x7f), "peer offset");
    } else {
      int value;
      CHECK((fcntl(other[i], F_GETFL) & O_NONBLOCK) &&
            recv(other[i], &value, sizeof(value), 0) == sizeof(value) &&
            value >= 0 && value < 2*N, "peer socket");
    }
  }
  // The connecting socket must be allocatable while accept sleeps.
  char c;
  int accepted;
  if (!child) {
    CHECK(poll(&slots, 1, 3000) == 1 && read(p[0], &c, 1) == 1, "start");
    struct timeval timeout = {.tv_sec = 3};
    CHECK(!setsockopt(server, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)), "timeout");
    CHECK(!fcntl(server, F_SETFL, 0) && write(q[1], "r", 1) == 1, "ready");
    accepted = accept(server, NULL, NULL);
    CHECK(accepted >= 0 && write(q[1], &accepted, sizeof(accepted)) == sizeof(accepted), "blocking accept");
    int rights[3];
    CHECK(recvmsg(channel[1], &msg, MSG_CMSG_CLOEXEC) == 1 && !(msg.msg_flags & MSG_CTRUNC) &&
          header->cmsg_len == CMSG_LEN(sizeof(files)), "receive rights");
    memcpy(rights, CMSG_DATA(header), sizeof(files));
    CHECK(write(q[1], rights, sizeof(files)) == sizeof(files), "share rights");
    msg.msg_controllen = CMSG_LEN(sizeof(int));
    CHECK(recvmsg(channel[1], &msg, 0) == 1 && (msg.msg_flags & MSG_CTRUNC) &&
          msg.msg_controllen == CMSG_LEN(sizeof(int)) && header->cmsg_len == CMSG_LEN(sizeof(int)),
          "partial rights");
    memcpy(&rights[2], CMSG_DATA(header), sizeof(int));
    CHECK(write(q[1], &rights[2], sizeof(int)) == sizeof(int), "share partial rights");
    _exit(0);
  }
  CHECK(write(p[1], "g", 1) == 1 && poll(&slots, 1, 3000) == 1 && read(q[0], &c, 1) == 1, "ready");
  usleep(20000);
  int client = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
  CHECK(client >= 0 && !connect(client, (struct sockaddr*)&addr, len) && write(client, "z", 1) == 1, "client");
  CHECK(poll(&slots, 1, 3000) == 1 && read(q[0], &accepted, sizeof(accepted)) == sizeof(accepted), "accepted");
  CHECK(!fcntl(accepted, F_GETFD) && read(accepted, &c, 1) == 1 && c == 'z', "blocking data");
  int rights[3];
  CHECK(poll(&slots, 1, 3000) == 1 && read(q[0], rights, sizeof(files)) == sizeof(files), "peer rights");
  CHECK(fcntl(rights[0], F_GETFD) == FD_CLOEXEC && fcntl(rights[1], F_GETFD) == FD_CLOEXEC,
        "peer rights flags");
  CHECK(read(rights[0], &c, 1) == 1 && c == 0x7f && lseek(files[0], 0, SEEK_CUR) == 1, "rights offset");
  CHECK(write(rights[1], "w", 1) == 1 && read(p[0], &c, 1) == 1 && c == 'w', "rights pipe");
  CHECK(poll(&slots, 1, 3000) == 1 && read(q[0], &rights[2], sizeof(int)) == sizeof(int), "partial fd");
  CHECK(!fcntl(rights[2], F_GETFD) && read(rights[2], &c, 1) == 1 && c == 'E', "partial offset");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "slot child %#x", status);
  for (int i = 0; i < N; i++)
    CHECK(lseek(mine[i], 0, SEEK_CUR) == 1, "peer read not visible");
  puts("ok clone_file_slots");
}

// Each process has its own memory but shares the descriptor table.
static void clone_files(void) {
  int p[2], q[2];
  CHECK(!pipe(p) && !pipe(q), "pipes");
  int shared = fcntl(p[1], F_DUPFD, 120);
  CHECK(shared >= 0, "dup");
  pid_t child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
  CHECK(child >= 0, "clone files");
  if (!child) {
    CHECK(!close(shared), "child close");
    CHECK(!fcntl(p[0], F_SETFD, FD_CLOEXEC), "child cloexec");
    int created[4];
    CHECK(!pipe2(created, O_CLOEXEC), "shared pipe");
    created[2] = open("/data/local/tmp/process", O_RDONLY);
    CHECK(created[2] >= 0, "shared open");
    created[3] = open("/proc/self/status", O_RDONLY | O_CLOEXEC);
    CHECK(created[3] >= 0, "shared proc open");
    CHECK(write(q[1], created, sizeof(created)) == sizeof(created), "ready");
    char c;
    CHECK(read(p[0], &c, 1) == 1 && c == 'b', "parent write");
    CHECK(read(created[0], &c, 1) == 1 && c == 'p', "shared pipe data");
    CHECK(read(created[2], &c, 1) == 1 && c == 'E', "shared ELF offset");
    CHECK(read(created[3], &c, 1) == 1 && c == 'a', "shared proc offset");
    CHECK(!close(created[3]), "close shared proc file");
    CHECK(fcntl(created[2], F_GETFD) == FD_CLOEXEC, "range flags");
    CHECK(!syscall(436, created[2], created[2], 0), "range close");
    CHECK(fcntl(shared, F_GETFD) == FD_CLOEXEC, "parent dup3");
    CHECK(write(shared, "c", 1) == 1, "write duplicate");
    pid_t nested = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
    CHECK(nested >= 0, "nested clone");
    if (!nested) {
      CHECK(!close(shared), "grandchild close");
      _exit(0);
    }
    int st;
    CHECK(waitpid(nested, &st, 0) == nested && st == 0, "nested status");
    CHECK(fcntl(shared, F_GETFD) == -1 && errno == EBADF, "grandchild close invisible");
    pid_t copy = fork();
    CHECK(copy >= 0, "private fork");
    if (!copy) _exit(close(q[0]) != 0);
    CHECK(waitpid(copy, &st, 0) == copy && st == 0, "private fork status");
    CHECK(!unshare(CLONE_FILES) && !close(q[0]), "detach");
    _exit(0);
  }
  char c;
  int created[4];
  struct pollfd ready = {.fd = q[0], .events = POLLIN};
  CHECK(poll(&ready, 1, 5000) == 1, "child timeout");
  CHECK(read(q[0], created, sizeof(created)) == sizeof(created), "child ready");
  CHECK(fcntl(created[0], F_GETFD) == FD_CLOEXEC, "shared pipe flags");
  CHECK(fcntl(created[3], F_GETFD) == FD_CLOEXEC, "shared proc flags");
  CHECK(read(created[3], &c, 1) == 1 && c == 'N', "shared proc content");
  CHECK(write(created[1], "p", 1) == 1, "parent pipe write");
  CHECK(read(created[2], &c, 1) == 1 && c == 0x7f, "shared ELF");
  CHECK(!syscall(436, created[2], created[2], 4), "range cloexec");
  CHECK(fcntl(shared, F_GETFD) == -1 && errno == EBADF, "child close invisible");
  CHECK(fcntl(p[0], F_GETFD) == FD_CLOEXEC, "child cloexec invisible");
  CHECK(dup3(q[1], shared, O_CLOEXEC) == shared, "parent dup3");
  CHECK(write(p[1], "b", 1) == 1, "wake");
  int st;
  CHECK(waitpid(child, &st, 0) == child && st == 0, "child status %#x", st);
  CHECK(fcntl(shared, F_GETFD) == -1 && errno == EBADF, "nested close invisible");
  CHECK(fcntl(created[2], F_GETFD) == -1 && errno == EBADF, "range close invisible");
  CHECK(read(q[0], &c, 1) == 1 && c == 'c', "unshare isolation");
  for (int exec_child = 0; exec_child <= 2; exec_child++) {
    child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
    CHECK(child >= 0, "clone detach");
    if (!child) {
      if (!exec_child) _exit(syscall(436, q[0], q[0], 2) != 0 || fcntl(q[0], F_GETFD) >= 0);
      if (exec_child == 2) {
        // A live POSIX timer forces a host exec instead of an in-place reset.
        struct sigevent ev = {.sigev_notify = SIGEV_NONE};
        timer_t timer;
        CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "exec timer");
      }
      char plain[16], cloexec[16];
      snprintf(plain, sizeof(plain), "%d", q[0]);
      snprintf(cloexec, sizeof(cloexec), "%d", p[0]);
      execl(self_path, "files-exec", plain, cloexec, NULL);
      _exit(1);
    }
    CHECK(waitpid(child, &st, 0) == child && st == 0, "detach status %#x", st);
    CHECK(fcntl(p[0], F_GETFD) == FD_CLOEXEC && !fcntl(q[0], F_GETFD), "parent detached");
  }
  child = syscall(__NR_clone, CLONE_FILES | SIGCHLD, 0, 0, 0, 0);
  CHECK(child >= 0, "clone typed files");
  // Race allocations in both processes, with no ordering between creators.
  int mine[16], other[16];
  uint64_t value;
  for (int i = 0; i < 16; i++) {
    mine[i] = eventfd((child ? 100 : 200) + i, EFD_NONBLOCK);
    CHECK(mine[i] >= 0, "concurrent allocation %d", i);
  }
  CHECK(write(child ? p[1] : q[1], mine, sizeof(mine)) == sizeof(mine), "exchange slots");
  struct pollfd slots = {.fd = child ? q[0] : p[0], .events = POLLIN};
  CHECK(poll(&slots, 1, 5000) == 1 && read(slots.fd, other, sizeof(other)) == sizeof(other), "receive slots");
  for (int i = 0; i < 16; i++) {
    CHECK(other[i] != mine[i], "duplicate slot");
    CHECK(!eventfd_read(other[i], &value) && value == (child ? 200U : 100U) + i, "peer counter");
    CHECK(!close(other[i]), "close peer slot");
  }
  int typed[4], reply[4];
  if (!child) {
    CHECK(!socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, typed), "socketpair");
    typed[2] = eventfd(2, EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC);
    typed[3] = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    CHECK(typed[2] >= 0 && typed[3] >= 0, "event descriptors");
    CHECK(write(q[1], typed, sizeof(typed)) == sizeof(typed), "typed ready");
    ready.fd = p[0];
    CHECK(poll(&ready, 1, 5000) == 1 && read(p[0], reply, sizeof(reply)) == sizeof(reply), "reply");
    CHECK(recv(typed[1], &c, 1, 0) == 1 && c == 's', "paired data");
    CHECK(!eventfd_read(typed[2], &value) && value == 1, "remaining semaphore");
    CHECK(eventfd_read(typed[2], &value) < 0 && errno == EAGAIN, "empty semaphore");
    CHECK(!eventfd_write(reply[0], 7), "increment parent counter");
    CHECK(write(reply[2], "m", 1) == 1, "write shared memfd");
    int type;
    socklen_t size = sizeof(type);
    CHECK(!getsockopt(reply[1], SOL_SOCKET, SO_TYPE, &type, &size) && type == SOCK_DGRAM, "parent socket");
    int accepted = accept4(reply[3], NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
    CHECK(accepted >= 0 && write(q[1], &accepted, sizeof(accepted)) == sizeof(accepted), "shared accept");
    struct itimerspec spec = {.it_value.tv_nsec = 20000000};
    CHECK(!timerfd_settime(typed[3], 0, &spec, NULL), "arm shared timer");
    _exit(0);
  }
  CHECK(poll(&ready, 1, 5000) == 1 && read(q[0], typed, sizeof(typed)) == sizeof(typed), "typed ready");
  CHECK(fcntl(typed[0], F_GETFD) == FD_CLOEXEC, "socket flags");
  CHECK(send(typed[0], "s", 1, 0) == 1, "paired write");
  CHECK(!eventfd_read(typed[2], &value) && value == 1, "shared semaphore");
  reply[0] = eventfd(5, EFD_NONBLOCK);
  reply[1] = socket(AF_UNIX, SOCK_DGRAM, 0);
  reply[2] = memfd_create("shared-slot", MFD_CLOEXEC);
  CHECK(reply[0] >= 0 && reply[1] >= 0 && reply[2] >= 0, "reply descriptors");
  struct sockaddr_un addr = {.sun_family = AF_UNIX};
  int n = snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1, "clone-files-%d", getpid());
  socklen_t len = sizeof(addr.sun_family) + 1 + n;
  reply[3] = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(reply[3] >= 0 && !bind(reply[3], (struct sockaddr*)&addr, len) && !listen(reply[3], 1), "listen");
  int client = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(client >= 0 && !connect(client, (struct sockaddr*)&addr, len), "connect");
  CHECK(send(client, "a", 1, 0) == 1, "client send");
  CHECK(write(p[1], reply, sizeof(reply)) == sizeof(reply), "typed reply");
  CHECK(waitpid(child, &st, 0) == child && st == 0, "typed child status %#x", st);
  int accepted;
  CHECK(read(q[0], &accepted, sizeof(accepted)) == sizeof(accepted), "accepted number");
  CHECK(fcntl(accepted, F_GETFD) == FD_CLOEXEC && recv(accepted, &c, 1, 0) == 1 && c == 'a', "accepted data");
  CHECK(!eventfd_read(reply[0], &value) && value == 12, "shared sum");
  CHECK(pread(reply[2], &c, 1, 0) == 1 && c == 'm', "read shared memfd");
  ready.fd = typed[3];
  CHECK(poll(&ready, 1, 3000) == 1 && read(typed[3], &value, 8) == 8 && value == 1, "shared timer");
  puts("ok clone_files");
}

// clone3 gives the pidfd and parent TID separate output words. Read the
// child's TLS before returning to bionic with its original thread pointer.
static void clone_process_options(void) {
  int fd = -1, parent_tid = -1, child_tid = -1;
  uintptr_t original, observed;
  uint64_t tls[16] = {0};
  __asm__ volatile("mrs %0, tpidr_el0" : "=r"(original));
  uint64_t args[8] = {
      CLONE_PIDFD | CLONE_PARENT_SETTID | CLONE_CHILD_SETTID | CLONE_SETTLS,
      (uintptr_t)&fd, (uintptr_t)&child_tid, (uintptr_t)&parent_tid, SIGCHLD, 0, 0,
      (uintptr_t)tls};
  pid_t child = syscall(SYS_clone3, args, sizeof(args));
  __asm__ volatile("mrs %0, tpidr_el0\nmsr tpidr_el0, %1" : "=&r"(observed) : "r"(original) : "memory");
  CHECK(child >= 0, "clone3");
  if (!child) {
    CHECK(observed == (uintptr_t)tls, "child TLS");
    CHECK(child_tid == syscall(SYS_gettid) && parent_tid == -1 && fd == -1, "child outputs");
    _exit(0);
  }
  CHECK(observed == original && child_tid == -1 && parent_tid == child, "parent outputs");
  CHECK(fd >= 0 && fcntl(fd, F_GETFD) == FD_CLOEXEC, "pidfd");
  siginfo_t info = {0};
  CHECK(waitid(P_PIDFD, fd, &info, WEXITED) == 0 && info.si_pid == child &&
        info.si_code == CLD_EXITED && info.si_status == 0, "pidfd wait");
  close(fd);
  puts("ok clone_process_options");
}

static long namespace_root_mount_id(void) {
  FILE* f = fopen("/proc/self/mountinfo", "r");
  CHECK(f != NULL, "open actual mountinfo");
  char line[8192], target[4096]; long id, parent;
  while (fgets(line, sizeof(line), f)) {
    if (sscanf(line, "%ld %ld %*s %*s %4095s", &id, &parent, target) == 3 && !strcmp(target, "/")) {
      fclose(f); return id;
    }
  }
  fclose(f); CHECK(0, "actual root mount missing"); return -1;
}
struct namespace_clone_case { long parent; char source[256], target[256]; };
static int namespace_clone_child(void* arg) {
  struct namespace_clone_case* c = arg;
  if (namespace_root_mount_id() == c->parent) return 2;
  if (mount(c->source, c->target, "none", MS_BIND, NULL) != 0) return 3;
  char path[300]; snprintf(path, sizeof(path), "%s/marker", c->target);
  int fd = open(path, O_RDONLY); if (fd < 0) return 4;
  char value[16] = {0}; int n = read(fd, value, sizeof(value)); close(fd);
  return n == 7 && !memcmp(value, "private", 7) ? 0 : 5;
}
static void clone_new_mount_namespace(void) {
  struct namespace_clone_case c = {.parent = namespace_root_mount_id()};
  snprintf(c.source, sizeof(c.source), "/data/local/tmp/ns-source-%d", getpid());
  snprintf(c.target, sizeof(c.target), "/data/local/tmp/ns-target-%d", getpid());
  CHECK(mkdir(c.source, 0700) == 0 && mkdir(c.target, 0700) == 0, "namespace fixture dirs");
  char marker[300]; snprintf(marker, sizeof(marker), "%s/marker", c.source);
  int fd = open(marker, O_CREAT | O_WRONLY, 0600); CHECK(fd >= 0, "source marker"); CHECK(write(fd, "private", 7) == 7, "marker write"); close(fd);
  void* stack = mmap(NULL, 65536, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0); CHECK(stack != MAP_FAILED, "clone stack");
  errno = 0; CHECK(clone(namespace_clone_child, (char*)stack + 65536, CLONE_NEWNS | CLONE_FS | SIGCHLD, &c) == -1 && errno == EINVAL, "NEWNS/FS conflict");
  pid_t child = clone(namespace_clone_child, (char*)stack + 65536, CLONE_NEWNS | SIGCHLD, &c); CHECK(child > 0, "actual NEWNS clone %s", strerror(errno));
  int st; CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st) && WEXITSTATUS(st) == 0, "NEWNS child status %#x", st);
  CHECK(namespace_root_mount_id() == c.parent, "parent namespace unchanged");
  snprintf(marker, sizeof(marker), "%s/marker", c.target); errno = 0; CHECK(open(marker, O_RDONLY) == -1 && errno == ENOENT, "child bind polluted parent");
  snprintf(marker, sizeof(marker), "%s/marker", c.source); unlink(marker); rmdir(c.source); rmdir(c.target); munmap(stack, 65536);
  printf("ok clone_new_mount_namespace\n");
}

// A snapshot opened after fork must not reuse the other process's backing file.
static void fork_proc_pool(void) {
  int fd = open("/proc/self/comm", O_RDONLY);
  CHECK(fd >= 0 && close(fd) == 0, "warm proc pool");
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  char buf[32] = {0};
  if (pid == 0) {
    close(ready[1]);
    CHECK(read(ready[0], buf, 1) == 1, "parent ready");
    int other = open("/proc/self/status", O_RDONLY);
    CHECK(other >= 0 && read(other, buf, sizeof(buf)) > 0, "child status");
    _exit(0);
  }
  close(ready[0]);
  fd = open("/proc/self/comm", O_RDONLY);
  CHECK(fd >= 0 && write(ready[1], "x", 1) == 1, "parent comm");
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && st == 0, "wait child");
  CHECK(read(fd, buf, sizeof(buf)) == 8 && !memcmp(buf, "process\n", 8), "proc snapshot changed");
  close(ready[1]);
  close(fd);
  printf("ok fork_proc_pool\n");
}

// Exercise guest thread registration against /proc task readers in a
// Darwin child. A contended dispatch semaphore can trap there.
static void* task_reader(void* start) {
  pthread_barrier_wait(start);
  for (int i = 0; i < 48; ++i) {
    DIR* tasks = opendir("/proc/self/task");
    if (!tasks) return start;
    int seen = 0;
    while (readdir(tasks)) ++seen;
    if (closedir(tasks) || !seen) return start;
  }
  return NULL;
}

static void* short_peer(void* arg) { return arg; }

static void fork_contention(void) {
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (!pid) {
    pthread_barrier_t start;
    CHECK(!pthread_barrier_init(&start, NULL, 5), "barrier");
    pthread_t readers[4];
    for (int i = 0; i < 4; ++i)
      CHECK(!pthread_create(&readers[i], NULL, task_reader, &start), "reader");
    pthread_barrier_wait(&start);
    for (int i = 0; i < 32; ++i) {
      pthread_t peer;
      CHECK(!pthread_create(&peer, NULL, short_peer, NULL), "thread creation");
      CHECK(!pthread_join(peer, NULL), "thread exit");
    }
    for (int i = 0; i < 4; ++i) {
      void* result;
      CHECK(!pthread_join(readers[i], &result) && !result, "reader join");
    }
    pthread_barrier_destroy(&start);
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && status == 0, "child status %#x", status);
  puts("ok fork_contention");
}

static int reader_started;

static void* wait_for_join(void* arg) {
  __atomic_store_n(&reader_started, 1, __ATOMIC_RELEASE);
  while (__atomic_load_n(&reader_started, __ATOMIC_ACQUIRE) == 1) {}
  while (__atomic_load_n(&reader_started, __ATOMIC_ACQUIRE) == 2) sched_yield();
  char byte;
  return read(*(int*)arg, &byte, 1) == 1 ? NULL : arg;
}

// Group death must stop both a guest loop and a peer crossing the syscall
// trampoline. The surviving parent must be able to fork again.
static void fork_group_exit(void) {
  for (int term = 0; term < 2; term++) {
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (!pid) {
      pthread_t peer;
      CHECK(!pthread_create(&peer, NULL, wait_for_join, NULL), "peer");
      while (!__atomic_load_n(&reader_started, __ATOMIC_ACQUIRE)) sched_yield();
      if (!term) _exit(37);
      __atomic_store_n(&reader_started, 2, __ATOMIC_RELEASE);
      CHECK(!kill(getpid(), SIGTERM), "SIGTERM");
      for (;;) pause();
    }
    int status;
    CHECK(waitpid(pid, &status, 0) == pid, "wait child");
    if (term)
      CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGTERM, "signal status %#x", status);
    else
      CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 37, "exit status %#x", status);
  }
  puts("ok fork_group_exit");
}

static int peer_word, peer_ready;

static void change_mapping(void) {
  size_t size = getpagesize();
  char* p = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED, "mmap");
  *p = 'a';
  CHECK(!mprotect(p, size, PROT_READ) && *p == 'a', "mprotect");
  CHECK(!madvise(p, size, MADV_DONTNEED), "madvise");
  CHECK(!munmap(p, size), "munmap");

  int fd = open("/proc/self/exe", O_RDONLY | O_CLOEXEC);
  CHECK(fd >= 0, "open executable");
  p = mmap(NULL, size, PROT_READ, MAP_PRIVATE, fd, 0);
  CHECK(!close(fd) && p != MAP_FAILED && *p == 0x7f, "file mapping");
  CHECK(!munmap(p, size), "unmap file");
}

static void* mapping_peer(void* unused) {
  CHECK(!setpriority(PRIO_PROCESS, 0, 19), "background mapper");
  change_mapping();
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  while (!__atomic_load_n(&peer_word, __ATOMIC_ACQUIRE)) change_mapping();
  return NULL;
}

static void fork_during_mapping(void) {
  pthread_t peers[4];
  for (int i = 0; i < 4; i++)
    CHECK(!pthread_create(&peers[i], NULL, mapping_peer, NULL), "mapping thread");
  while (__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE) != 4) sched_yield();
  private_table_clone();
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (!pid) {
    change_mapping();
    _exit(0);
  }
  __atomic_store_n(&peer_word, 1, __ATOMIC_RELEASE);
  for (int i = 0; i < 4; i++) CHECK(!pthread_join(peers[i], NULL), "mapping join");
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && !status, "mapping child");
  puts("ok fork_during_mapping");
}

static void* fork_waiter(void* unused) {
  CHECK(!setpriority(PRIO_PROCESS, 0, 19), "background waiter");
  struct timespec limit = {.tv_sec = 10};
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  while (!__atomic_load_n(&peer_word, __ATOMIC_ACQUIRE)) {
    int rc = syscall(__NR_futex, &peer_word, FUTEX_WAIT_PRIVATE, 0, &limit, NULL, 0);
    if (rc && errno != EAGAIN && errno != EINTR) return &peer_word;
  }
  return getpriority(PRIO_PROCESS, 0) == 19 ? NULL : &peer_word;
}

static void* poll_readable(void* arg) {
  struct pollfd p = {.fd = *(int*)arg, .events = POLLIN};
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  int rc = poll(&p, 1, 3000);
  return rc == 1 && p.revents == POLLIN ? NULL : arg;
}

static void* select_readable(void* arg) {
  int fd = *(int*)arg;
  CHECK(fd < FD_SETSIZE, "select fd");
  fd_set set;
  FD_ZERO(&set);
  FD_SET(fd, &set);
  struct timeval timeout = {.tv_sec = 3};
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  int rc = select(fd + 1, &set, NULL, NULL, &timeout);
  return rc == 1 && FD_ISSET(fd, &set) ? NULL : arg;
}

// The child releases the vanished poller's pin, keeping both guest
// endpoints and the parent's poll intact.
static void* socket_read(void* arg) {
  char byte;
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  return read(*(int*)arg, &byte, 1) == 1 && byte == 'r' ? NULL : arg;
}

static void fork_poll_pair(int sv[2], void* (*waiter)(void*)) {
  __atomic_store_n(&peer_ready, 0, __ATOMIC_RELEASE);
  pthread_t peer;
  CHECK(!pthread_create(&peer, NULL, waiter, &sv[0]), "poll thread");
  while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
  usleep(20000);
  pid_t child = fork();
  CHECK(child >= 0, "fork poll");
  if (!child) {
    close(sv[0]);
    if (waiter == socket_read) _exit(write(sv[1], "rs", 2) == 2 ? 0 : 1);
    _exit(write(sv[1], "s", 1) == 1 ? 0 : 1);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0, "child status %#x", status);
  void* result;
  CHECK(!pthread_join(peer, &result) && !result, "parent poll");
  char c;
  CHECK(read(sv[0], &c, 1) == 1 && c == 's', "parent read");
  close(sv[0]);
  close(sv[1]);
}

static void fork_socket_poll(void) {
  int sv[2];
  CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, sv), "socketpair");
  fork_poll_pair(sv, poll_readable);
  CHECK(!socketpair(AF_UNIX, SOCK_STREAM, 0, sv), "socketpair read");
  fork_poll_pair(sv, socket_read);
  puts("ok fork_socket_poll");
}

static volatile sig_atomic_t masked_handler;
static void poll_signal(int sig) {
  sigset_t set;
  int saved = errno;
  if (!sigprocmask(SIG_SETMASK, NULL, &set) && sigismember(&set, SIGUSR2))
    masked_handler = sig;
  errno = saved;
}

static void* masked_wait(void* arg) {
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGUSR1);
  CHECK(!pthread_sigmask(SIG_SETMASK, &mask, NULL), "block before wait");
  sigemptyset(&mask);
  sigaddset(&mask, SIGUSR2);
  struct timespec timeout = {.tv_sec = 3};
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  int rc = *(int*)arg ? pselect(0, NULL, NULL, NULL, &timeout, &mask)
                      : ppoll(NULL, 0, &timeout, &mask);
  CHECK(rc == -1 && errno == EINTR && masked_handler == SIGUSR1, "masked interrupt");
  CHECK(!pthread_sigmask(SIG_SETMASK, NULL, &mask) && sigismember(&mask, SIGUSR1) &&
            !sigismember(&mask, SIGUSR2), "mask restored");
  return NULL;
}

static void fork_masked_poll(void) {
  struct sigaction action = {.sa_handler = poll_signal};
  CHECK(!sigaction(SIGUSR1, &action, NULL), "poll signal");
  for (int select_wait = 0; select_wait < 2; select_wait++) {
    masked_handler = 0;
    __atomic_store_n(&peer_ready, 0, __ATOMIC_RELEASE);
    pthread_t peer;
    CHECK(!pthread_create(&peer, NULL, masked_wait, &select_wait), "masked waiter");
    while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
    usleep(20000);
    pid_t child = fork();
    CHECK(child >= 0, "fork masked");
    if (!child) _exit(0);
    int status;
    CHECK(waitpid(child, &status, 0) == child && !status, "masked child");
    CHECK(!pthread_kill(peer, SIGUSR1), "signal waiter");
    CHECK(!pthread_join(peer, NULL), "masked join");
  }
  puts("ok fork_masked_poll");
}

static void fork_queue_poll(void) {
  int pipefd[2];
  int ep = epoll_create1(EPOLL_CLOEXEC);
  CHECK(ep >= 0 && !pipe(pipefd), "queue setup");
  struct epoll_event event = {.events = EPOLLIN | EPOLLET, .data.fd = pipefd[0]};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, pipefd[0], &event), "queue interest");
  pthread_t peer;
  CHECK(!pthread_create(&peer, NULL, poll_readable, &ep), "queue poller");
  while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
  usleep(20000);
  private_table_clone();
  pid_t child = fork();
  CHECK(child >= 0, "fork queue");
  if (!child) {
    CHECK(!close(ep) && write(pipefd[1], "q", 1) == 1, "wake queue");
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "queue child");
  void* result;
  CHECK(!pthread_join(peer, &result) && !result, "queue poll");
  CHECK(epoll_wait(ep, &event, 1, 0) == 1 && event.data.fd == pipefd[0] &&
            event.events == EPOLLIN, "parent edge");
  CHECK(!epoll_wait(ep, &event, 1, 0), "edge consumed once");
  close(ep);
  close(pipefd[0]);
  close(pipefd[1]);
  puts("ok fork_queue_poll");
}

static void* reap_target(void* arg) {
  pid_t pid = *(pid_t*)arg;
  int status;
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 42,
        "waitpid after fork");
  return NULL;
}

static void* peek_target(void* arg) {
  pid_t pid = *(pid_t*)arg;
  siginfo_t info = {0};
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  CHECK(!waitid(P_PID, pid, &info, WEXITED | WNOWAIT) && info.si_pid == pid &&
            info.si_code == CLD_EXITED && info.si_status == 42, "waitid after fork");
  return NULL;
}

// Only the second child can release the first, so the wait spans fork.
static void fork_child_wait(void) {
  for (int peek = 0; peek < 2; ++peek) {
    int go[2];
    CHECK(!pipe(go), "wait barrier");
    pid_t target = fork();
    CHECK(target >= 0, "fork wait target");
    if (!target) {
      char c;
      close(go[1]);
      _exit(read(go[0], &c, 1) == 1 ? 42 : 1);
    }
    close(go[0]);
    pthread_t peer;
    __atomic_store_n(&peer_ready, 0, __ATOMIC_RELEASE);
    CHECK(!pthread_create(&peer, NULL, peek ? peek_target : reap_target, &target),
          "child waiter");
    while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
    usleep(20000);
    pid_t child = fork();
    CHECK(child >= 0, "fork while waiting");
    if (!child) _exit(write(go[1], "w", 1) == 1 ? 0 : 1);
    close(go[1]);
    int status;
    CHECK(waitpid(child, &status, 0) == child && !status, "wait writer");
    CHECK(!pthread_join(peer, NULL), "join child waiter");
    if (peek) {
      CHECK(waitpid(target, &status, 0) == target && WIFEXITED(status) &&
                WEXITSTATUS(status) == 42, "reap after peek");
    }
    CHECK(waitpid(target, &status, WNOHANG) == -1 && errno == ECHILD, "already reaped");
  }
  puts("ok fork_child_wait");
}

// A peer waits for exit while the new child inherits both the pidfd and
// an epoll interest that must wake only after the parent reaps the target.
static void fork_pidfd_poll(void) {
  int go[2];
  CHECK(!pipe(go), "pidfd barrier");
  pid_t target = fork();
  CHECK(target >= 0, "fork target");
  if (!target) {
    char c;
    close(go[1]);
    _exit(read(go[0], &c, 1) == 1 ? 0 : 1);
  }
  close(go[0]);
  int fd = pidfd_open(target, 0), ep = epoll_create1(0);
  struct epoll_event ev = {.events = 0, .data.fd = fd};
  CHECK(fd >= 0 && ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev), "watch reap");
  pthread_t peer;
  CHECK(!pthread_create(&peer, NULL, poll_readable, &fd), "pidfd poller");
  while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
  usleep(20000);
  pid_t child = fork();
  CHECK(child >= 0, "fork observer");
  if (!child) {
    struct pollfd p = {.fd = fd};
    CHECK(!poll(&p, 1, 0) && !epoll_wait(ep, &ev, 1, 0), "early reap");
    CHECK(write(go[1], "x", 1) == 1, "release target");
    CHECK(poll(&p, 1, 5000) == 1 && p.revents == POLLHUP, "child reap %#x", p.revents);
    CHECK(epoll_wait(ep, &ev, 1, 5000) == 1 && ev.data.fd == fd &&
          ev.events == EPOLLHUP, "child epoll reap %#x", ev.events);
    _exit(0);
  }
  close(go[1]);
  void* result;
  CHECK(!pthread_join(peer, &result) && !result, "pidfd exit");
  int status;
  CHECK(waitpid(target, &status, 0) == target && !status, "reap target");
  CHECK(waitpid(child, &status, 0) == child && !status, "reap observer");
  close(fd);
  close(ep);
  puts("ok fork_pidfd_poll");
}

static void fork_pipe_poll(void) {
  int fds[2];
  CHECK(!pipe(fds), "pipe");
  fork_poll_pair(fds, poll_readable);
  CHECK(!pipe(fds), "pipe");
  fork_poll_pair(fds, select_readable);
  puts("ok fork_pipe_poll");
}

static void* read_watch(void* arg) {
  int* fds = arg;
  struct inotify_event event;
  __atomic_store_n(&peer_ready, 1, __ATOMIC_RELEASE);
  ssize_t n = read(fds[0], &event, sizeof(event));
  return n == sizeof(event) && event.wd == fds[1] && event.mask == IN_MODIFY ? NULL : arg;
}

static void fork_watch(void* (*waiter)(void*)) {
  __atomic_store_n(&peer_ready, 0, __ATOMIC_RELEASE);
  const char* path = "/data/local/tmp/fork-watch";
  int file = open(path, O_CREAT | O_TRUNC | O_WRONLY, 0600);
  int fds[2] = {inotify_init1(IN_CLOEXEC)};
  CHECK(file >= 0 && fds[0] >= 0, "setup");
  fds[1] = inotify_add_watch(fds[0], path, IN_MODIFY);
  CHECK(fds[1] > 0, "watch");
  pthread_t peer;
  CHECK(!pthread_create(&peer, NULL, waiter, fds), "reader");
  while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
  usleep(20000);
  // Exercise the private-table crash helper and an ordinary fork
  // without letting either one consume the parent's notification.
  private_table_clone();
  pid_t child = fork();
  CHECK(child >= 0, "fork watch");
  if (!child) {
    CHECK(fcntl(fds[0], F_GETFD) == FD_CLOEXEC, "watch flags");
    CHECK(inotify_add_watch(fds[0], path, IN_MODIFY) == fds[1], "child watch");
    CHECK(!close(fds[0]) && write(file, "x", 1) == 1, "notify parent");
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "watch child");
  void* result;
  CHECK(!pthread_join(peer, &result) && !result, "parent event");
  if (waiter == select_readable) CHECK(!read_watch(fds), "selected event");
  CHECK(!inotify_rm_watch(fds[0], fds[1]), "parent watch");
  close(file);
  close(fds[0]);
  unlink(path);
}

static void fork_inotify_read(void) {
  fork_watch(read_watch);
  puts("ok fork_inotify_read");
}

static void fork_inotify_select(void) {
  fork_watch(select_readable);
  puts("ok fork_inotify_select");
}

static void* shared_futex_reader(void* arg) {
  struct timespec timeout = {.tv_sec = 5};
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  int rc = syscall(__NR_futex, arg, FUTEX_WAIT, 0, &timeout, NULL, 0);
  return !rc && __atomic_load_n((int*)arg, __ATOMIC_ACQUIRE) == 1 ? NULL : arg;
}

static void* counter_reader(void* arg) {
  uint64_t value;
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  return read(*(int*)arg, &value, 8) == 8 && value == 1 ? NULL : arg;
}

static void* accept_peer(void* arg) {
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  int fd = accept4(*(int*)arg, NULL, NULL, SOCK_CLOEXEC);
  if (fd < 0) return arg;
  char c;
  int ok = fcntl(fd, F_GETFD) == FD_CLOEXEC && read(fd, &c, 1) == 1 && c == 'a';
  close(fd);
  return ok ? NULL : arg;
}

static void fork_service_waits(void) {
  int* word = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_ANONYMOUS | MAP_SHARED, -1, 0);
  CHECK(word != MAP_FAILED, "shared word");
  __atomic_store_n(word, 0, __ATOMIC_RELEASE);
  int timer = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
  int event = eventfd(0, EFD_CLOEXEC);
  struct sockaddr_un addr = {.sun_family = AF_UNIX};
  int n = snprintf(addr.sun_path + 1, sizeof(addr.sun_path) - 1, "fork-waits-%d", getpid());
  socklen_t len = sizeof(addr.sun_family) + 1 + n;
  int server = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(timer >= 0 && event >= 0 && server >= 0, "setup");
  CHECK(!bind(server, (struct sockaddr*)&addr, len) && !listen(server, 1), "listen");
  pthread_t workers[4];
  CHECK(!pthread_create(workers, NULL, shared_futex_reader, word), "shared futex");
  CHECK(!pthread_create(workers + 1, NULL, counter_reader, &timer), "timer");
  CHECK(!pthread_create(workers + 2, NULL, counter_reader, &event), "event");
  CHECK(!pthread_create(workers + 3, NULL, accept_peer, &server), "accept");
  while (__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE) != 4) sched_yield();
  usleep(20000);
  private_table_clone();
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (!child) {
    struct itimerspec soon = {.it_value = {.tv_nsec = 10000000}};
    CHECK(!timerfd_settime(timer, 0, &soon, NULL), "arm");
    uint64_t value = 1;
    CHECK(write(event, &value, 8) == 8, "wake event");
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(client >= 0 && !connect(client, (struct sockaddr*)&addr, len), "connect");
    CHECK(write(client, "a", 1) == 1, "send");
    __atomic_store_n(word, 1, __ATOMIC_RELEASE);
    CHECK(syscall(__NR_futex, word, FUTEX_WAKE, 1, NULL, NULL, 0) >= 0, "wake futex");
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "service child %#x", status);
  for (int i = 0; i < 4; i++) {
    void* result;
    CHECK(!pthread_join(workers[i], &result) && !result, "waiter %d", i);
  }
  close(server);
  close(timer);
  close(event);
  munmap(word, 4096);
  puts("ok fork_service_waits");
}

// A process can advance the deadline and exit before the timer fires.
// The parent's existing poll must wake, and only one alias may consume it.
static void fork_timer(void) {
  int fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC | TFD_NONBLOCK);
  CHECK(fd >= 0, "create timer");
  struct itimerspec long_wait = {.it_value = {.tv_sec = 60}};
  CHECK(!timerfd_settime(fd, 0, &long_wait, NULL), "arm");
  pthread_t peer;
  CHECK(!pthread_create(&peer, NULL, poll_readable, &fd), "poll thread");
  while (!__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE)) sched_yield();
  usleep(20000);
  pid_t child = fork();
  CHECK(child >= 0, "fork poll");
  if (!child) {
    struct itimerspec soon = {.it_value = {.tv_nsec = 150000000}};
    CHECK(!timerfd_settime(fd, 0, &soon, NULL), "child rearm");
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0, "child status %#x", status);
  void* result;
  CHECK(!pthread_join(peer, &result) && !result, "parent poll");
  child = fork();
  CHECK(child >= 0, "fork consume");
  uint64_t ticks;
  if (!child) {
    CHECK(read(fd, &ticks, 8) == 8 && ticks == 1, "child read");
    _exit(0);
  }
  CHECK(waitpid(child, &status, 0) == child && status == 0, "consume status %#x", status);
  CHECK(read(fd, &ticks, 8) == -1 && errno == EAGAIN, "duplicate expiry");
  struct itimerspec value;
  CHECK(!timerfd_gettime(fd, &value) && !value.it_value.tv_sec && !value.it_value.tv_nsec,
        "parent sees disarm");
  close(fd);
  puts("ok fork_timer");
}

static void fork_handler(int sig) { (void)sig; }

static void fork_signal_state(void) {
  static unsigned char stack[65536];
  stack_t alt = {.ss_sp = stack, .ss_size = sizeof(stack)};
  struct sigaction act = {.sa_handler = fork_handler, .sa_flags = SA_ONSTACK};
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  CHECK(sigaltstack(&alt, NULL) == 0, "altstack");
  CHECK(sigaction(SIGUSR1, &act, NULL) == 0, "handler");
  CHECK(signal(SIGUSR2, SIG_IGN) != SIG_ERR, "ignore");
  CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0 && raise(SIGUSR1) == 0, "queue");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (!pid) {
    struct sigaction got;
    stack_t ss;
    CHECK(sigpending(&set) == 0 && !sigismember(&set, SIGUSR1), "pending inherited");
    CHECK(sigprocmask(SIG_BLOCK, NULL, &set) == 0 && sigismember(&set, SIGUSR1) == 1, "mask");
    CHECK(sigaction(SIGUSR1, NULL, &got) == 0 && got.sa_handler == fork_handler &&
          (got.sa_flags & SA_ONSTACK), "handler lost");
    CHECK(sigaltstack(NULL, &ss) == 0 && ss.ss_sp == stack && ss.ss_size == sizeof(stack) &&
          !ss.ss_flags, "altstack lost");
    CHECK(signal(SIGUSR2, SIG_DFL) == SIG_IGN, "ignore lost");
    _exit(0);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && st == 0, "child");
  CHECK(signal(SIGUSR2, SIG_DFL) == SIG_IGN, "parent disposition changed");
  CHECK(sigpending(&set) == 0 && sigismember(&set, SIGUSR1) == 1, "parent pending lost");
  puts("ok fork_signal_state");
}

// A blocked periodic signal and its overruns belong to the parent.
// Reuse the signal in the child to check the replacement timer queue.
static void fork_posix_timer(void) {
  int sig = SIGRTMIN + 1;
  sigset_t set, pending;
  sigemptyset(&set);
  sigaddset(&set, sig);
  CHECK(!sigprocmask(SIG_BLOCK, &set, NULL), "block timer");
  struct sigevent ev = {.sigev_notify = SIGEV_SIGNAL, .sigev_signo = sig,
                        .sigev_value.sival_int = 71};
  timer_t timer;
  CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "create");
  struct itimerspec period = {.it_interval = {.tv_nsec = 5000000}, .it_value = {.tv_nsec = 1}};
  CHECK(!timer_settime(timer, 0, &period, NULL), "arm");
  struct timespec limit = {.tv_sec = 2};
  siginfo_t info;
  for (int i = 0; i < 4; ++i) {
    usleep(30000);
    CHECK(!sigpending(&pending) && sigismember(&pending, sig), "missing pending signal");
    pid_t child = fork();
    CHECK(child >= 0, "fork");
    if (!child) {
      CHECK(!sigpending(&pending) && !sigismember(&pending, sig), "inherited pending signal");
      struct itimerspec value;
      CHECK(timer_gettime(timer, &value) == -1 && errno == EINVAL, "inherited timer");
      ev.sigev_value.sival_int = 72;
      CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "child create");
      struct itimerspec once = {.it_value = {.tv_nsec = 1000000}};
      CHECK(!timer_settime(timer, 0, &once, NULL), "child arm");
      CHECK(sigtimedwait(&set, &info, &limit) == sig && info.si_code == SI_TIMER &&
            info.si_value.sival_int == 72, "child timer signal");
      CHECK(!timer_delete(timer), "child delete");
      _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && status == 0, "child status %#x", status);
    CHECK(sigtimedwait(&set, &info, &limit) == sig && info.si_code == SI_TIMER &&
          info.si_value.sival_int == 71, "parent timer signal");
    CHECK(timer_getoverrun(timer) > 0, "lost overruns");
  }
  CHECK(!timer_delete(timer), "delete");
  puts("ok fork_posix_timer");
}

static void wake_sleeper(int sig) { (void)sig; }

static void* sleeping_peer(void* arg) {
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGUSR1);
  if (pthread_sigmask(SIG_UNBLOCK, &mask, NULL)) return &peer_word;
  sigemptyset(&mask);
  __atomic_add_fetch(&peer_ready, 1, __ATOMIC_RELEASE);
  if (arg) return sigsuspend(&mask) == -1 && errno == EINTR ? NULL : &peer_word;
  struct timespec req = {.tv_sec = 10}, rem = {};
  return nanosleep(&req, &rem) == -1 && errno == EINTR && rem.tv_sec > 0 ? NULL : &peer_word;
}

static void fork_waiters(void) {
  struct sigaction action = {.sa_handler = wake_sleeper};
  CHECK(!sigaction(SIGUSR1, &action, NULL), "sleep handler");
  pthread_t sleepers[2];
  CHECK(!pthread_create(&sleepers[0], NULL, sleeping_peer, NULL), "nanosleep");
  CHECK(!pthread_create(&sleepers[1], NULL, sleeping_peer, &peer_word), "sigsuspend");
  pthread_t peers[5];
  for (int i = 0; i < 5; ++i)
    CHECK(!pthread_create(&peers[i], NULL, fork_waiter, NULL), "create waiter");
  while (__atomic_load_n(&peer_ready, __ATOMIC_ACQUIRE) < 7) sched_yield();
  private_table_clone();
  for (int i = 0; i < 8; ++i) {
    usleep(5000);
    pid_t pid = fork();
    CHECK(pid >= 0, "fork with peers");
    if (!pid) {
      CHECK(syscall(__NR_futex, &peer_word, FUTEX_WAKE_PRIVATE, 5, NULL, NULL, 0) == 0,
            "child inherited waiters");
      pthread_t fresh;
      CHECK(!pthread_create(&fresh, NULL, short_peer, NULL), "new child thread");
      CHECK(!pthread_join(fresh, NULL), "join child thread");
      _exit(0);
    }
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && status == 0, "child status %#x", status);
  }
  // A disarmed timer still has a process-local ID.
  timer_t timer;
  struct sigevent ev = {.sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGRTMIN + 1};
  CHECK(timer_create(CLOCK_MONOTONIC, &ev, &timer) == 0, "timer_create");
  pid_t child = fork();
  CHECK(child >= 0, "fork with timer");
  if (!child) {
    struct itimerspec value;
    CHECK(timer_gettime(timer, &value) == -1 && errno == EINVAL, "inherited timer");
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0, "timer fork status");
  CHECK(!timer_delete(timer), "timer_delete");
  __atomic_store_n(&peer_word, 1, __ATOMIC_RELEASE);
  CHECK(syscall(__NR_futex, &peer_word, FUTEX_WAKE_PRIVATE, 5, NULL, NULL, 0) == 5,
        "parent lost waiters");
  for (int i = 0; i < 5; ++i) {
    void* result;
    CHECK(!pthread_join(peers[i], &result) && !result, "join waiter");
  }
  for (int i = 0; i < 2; i++) {
    void* result;
    CHECK(!pthread_kill(sleepers[i], SIGUSR1), "interrupt sleep");
    CHECK(!pthread_join(sleepers[i], &result) && !result, "sleep interrupted too early");
  }
  puts("ok fork_waiters");
}

// Fork from a nonleader while the leader is waiting for Binder work.
static void* binder_forker(void* arg) {
  int fd = *(int*)arg;
  usleep(20000);
  pid_t pid = fork();
  CHECK(pid >= 0, "fork from worker");
  if (!pid) {
    struct binder_version version = {0};
    CHECK(ioctl(fd, BINDER_VERSION, &version) == 0, "child binder");
    CHECK(getpid() == gettid(), "child leader");
    _exit(0);
  }
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && status == 0, "worker wait %#x", status);
  CHECK(close(fd) == 0, "flush parent read");
  return NULL;
}

// Exercise the namespace clock relay and link watcher across nested forks.
static void fork_watchers(void) {
  int route = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
  struct sockaddr_nl addr = {.nl_family = AF_NETLINK, .nl_groups = RTMGRP_LINK};
  CHECK(route >= 0 && !bind(route, (struct sockaddr*)&addr, sizeof(addr)), "link watcher");
  int timer = timerfd_create(CLOCK_REALTIME, TFD_CLOEXEC);
  struct itimerspec when = {0};
  CHECK(timer >= 0 && !clock_gettime(CLOCK_REALTIME, &when.it_value), "realtime");
  when.it_value.tv_sec += 3600;
  CHECK(!timerfd_settime(timer, TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET, &when, NULL), "arm");
  for (int i = 0; i < 2; ++i) {
    usleep(20000);
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (!pid) continue;
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && !status, "child status %#x", status);
    CHECK(!timerfd_gettime(timer, &when) && when.it_value.tv_sec > 0, "timer");
    if (i == 0) {
      puts("ok fork_watchers");
      return;
    }
    _exit(0);
  }
  _exit(timerfd_gettime(timer, &when) || !when.it_value.tv_sec);
}

static void fork_binder_pty(void) {
  int binder = open("/dev/binder", O_RDWR | O_CLOEXEC);
  int master = open("/dev/ptmx", O_RDWR | O_NOCTTY);
  CHECK(binder >= 0 && master >= 0, "open %d %d", binder, master);
  int b = dup(binder), m = dup(master);
  CHECK(b >= 0 && m >= 0, "dup");
  unsigned int index;
  CHECK(ioctl(master, TIOCGPTN, &index) == 0, "pty index");
  for (int i = 0; i < 2; ++i) {
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (!pid) {
      char byte;
      CHECK(read(STDIN_FILENO, &byte, 1) == 1 && byte == 'a' + i, "inherited proxy");
      CHECK(close(binder) == 0 && close(master) == 0, "close originals");
      struct binder_version version = {0};
      CHECK(ioctl(b, BINDER_VERSION, &version) == 0 &&
            version.protocol_version == BINDER_CURRENT_PROTOCOL_VERSION, "binder");
      unsigned int child_index;
      CHECK(ioctl(m, TIOCGPTN, &child_index) == 0 && child_index == index, "pty");
      _exit(0);
    }
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && status == 0, "wait");
    CHECK(lseek(STDIN_FILENO, 0, SEEK_CUR) == i + 1, "shared proxy offset");
    struct binder_version version = {0};
    CHECK(ioctl(binder, BINDER_VERSION, &version) == 0, "parent binder");
    CHECK(ioctl(master, TIOCGPTN, &index) == 0, "parent pty");
  }
  uint32_t reply[128];
  struct binder_write_read io = {.read_buffer = (uintptr_t)reply, .read_size = sizeof(reply)};
  pthread_t worker;
  CHECK(!pthread_create(&worker, NULL, binder_forker, &b), "binder worker");
  io.read_consumed = 0;
  CHECK(ioctl(binder, BINDER_WRITE_READ, &io) == 0 && io.read_consumed > 0,
        "binder read resumes after fork");
  CHECK(!pthread_join(worker, NULL), "join binder worker");
  close(m);
  close(binder);
  close(master);
  puts("ok fork_binder_pty");
}

static void* epoll_peer(void* arg) {
  struct epoll_event e;
  int n = epoll_wait(*(int*)arg, &e, 1, 5000);
  return n == 1 && e.data.u64 == 42 && (e.events & EPOLLIN) ? NULL : arg;
}

static void* signal_peer(void* arg) {
  struct timespec timeout = {.tv_sec = 5};
  return sigtimedwait(arg, NULL, &timeout) == SIGUSR1 ? NULL : arg;
}

static void fork_join(void) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  CHECK(!pthread_sigmask(SIG_BLOCK, &set, NULL), "block");
  int ep = epoll_create1(EPOLL_CLOEXEC);
  int event = eventfd(0, EFD_CLOEXEC);
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 42};
  CHECK(ep >= 0 && event >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, event, &e), "epoll setup");
  pthread_t waiter, receiver;
  CHECK(!pthread_create(&waiter, NULL, epoll_peer, &ep), "epoll waiter");
  CHECK(!pthread_create(&receiver, NULL, signal_peer, &set), "signal waiter");
  int pipefd[2];
  CHECK(pipe(pipefd) == 0, "pipe");
  pthread_t peer;
  CHECK(pthread_create(&peer, NULL, wait_for_join, pipefd) == 0, "peer");
  while (!__atomic_load_n(&reader_started, __ATOMIC_ACQUIRE)) sched_yield();
  // Fork across a pure guest loop, a syscall loop, a blocking read
  // and finally after all three threads have joined.
  for (int i = 0; i < 4; ++i) {
    if (i == 1 || i == 2) {
      __atomic_store_n(&reader_started, i + 1, __ATOMIC_RELEASE);
      usleep(20000);
    }
    if (i == 3) {
      void* result;
      uint64_t count = 1;
      CHECK(write(event, &count, 8) == 8, "event");
      CHECK(!pthread_kill(receiver, SIGUSR1), "signal");
      CHECK(!pthread_join(waiter, &result) && !result, "epoll resume");
      CHECK(!pthread_join(receiver, &result) && !result, "signal resume");
      CHECK(write(pipefd[1], "x", 1) == 1, "wake");
      CHECK(pthread_join(peer, &result) == 0 && !result, "join");
    }
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (!pid) _exit(0);
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && status == 0, "wait");
  }
  close(pipefd[0]);
  close(pipefd[1]);
  close(event);
  close(ep);
  puts("ok fork_join");
}

static void fork_wait(void) {
  // Leave an idle timer worker, then exercise timed waits on both sides.
  CHECK(usleep(1000) == 0, "sleep before fork");
  pid_t parent = getpid();
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  CHECK(usleep(1000) == 0, "sleep after fork");
  if (pid == 0) {
    close(p[0]);
    pid_t me[3] = {getpid(), getppid(), gettid()};
    write(p[1], me, sizeof(me));
    _exit(7);
  }
  close(p[1]);
  pid_t me[3];
  CHECK(read(p[0], me, sizeof(me)) == sizeof(me), "child ids");
  CHECK(me[0] == pid && me[1] == parent && me[2] == pid, "child %d/%d/%d, fork %d, parent %d",
        me[0], me[1], me[2], pid, parent);
  CHECK(getpid() == parent, "parent pid changed");
  int st;
  struct rusage ru;
  CHECK(wait4(pid, &st, 0, &ru) == pid, "wait4");
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 7, "status %#x", st);
  CHECK(wait4(-1, &st, WNOHANG, NULL) == -1 && errno == ECHILD, "no children left");
  printf("ok fork_wait\n");
}

static void pipe_echo(void) {
  int down[2], up[2];
  CHECK(pipe(down) == 0 && pipe(up) == 0, "pipes");
  pid_t pid = fork();
  if (pid == 0) {
    close(down[1]);
    close(up[0]);
    char buf[64];
    ssize_t n;
    while ((n = read(down[0], buf, sizeof(buf))) > 0) {
      for (ssize_t i = 0; i < n; i++) buf[i] ^= 0x20;
      write(up[1], buf, n);
    }
    _exit(n == 0 ? 0 : 2);
  }
  close(down[0]);
  close(up[1]);
  CHECK(write(down[1], "hello", 5) == 5, "write");
  close(down[1]);
  char buf[16] = {0};
  CHECK(read(up[0], buf, sizeof(buf)) == 5 && strcmp(buf, "HELLO") == 0, "echo '%s'", buf);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "status %#x", st);
  printf("ok pipe_echo\n");
}

// Run argv with stdout into a pipe; returns what it printed and its status.
static int run_capture(int use_vfork, const char* path, char* const argv[], char* out, size_t len) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = use_vfork ? vfork() : fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    dup2(p[1], 1);
    close(p[0]);
    close(p[1]);
    char* envp[] = {"CHECK_ENV=yes", NULL};
    execve(path, argv, envp);
    _exit(127);
  }
  close(p[1]);
  size_t got = 0;
  ssize_t n;
  while (got + 1 < len && (n = read(p[0], out + got, len - 1 - got)) > 0) got += n;
  out[got] = 0;
  close(p[0]);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
  return st;
}

// A successful in-place exec releases the parent before the new image
// exits. A failed exec must leave it waiting for the child.
static void vfork_wait(void) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  char fd[24];
  snprintf(fd, sizeof(fd), "%d", p[0]);
  for (int exec = 0; exec <= 1; ++exec) {
    pid_t pid = vfork();
    CHECK(pid >= 0, "vfork");
    if (!pid) {
      char* args[] = {"vfork-reader", fd, NULL};
      execve("/no-such-vfork-program", args, NULL);
      struct pollfd f = {p[0], POLLIN, 0};
      if (poll(&f, 1, 20) != 0) _exit(2);
      if (!exec) _exit(0);
      execve(self_path, args, NULL);
      _exit(3);
    }
    CHECK(write(p[1], "x", 1) == 1, "wake child");
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && status == 0, "vfork status %#x", status);
    char byte;
    CHECK(read(p[0], &byte, 1) == 1, "drain");
  }
  close(p[0]);
  close(p[1]);
  puts("ok vfork_wait");
}

// Rebuild a shared epoll on host exec while the parent is still a member.
static void exec_edges(void) {
  int p[2];
  CHECK(!pipe(p), "exec edge pipe");
  int ep = epoll_create1(0);
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 73};
  CHECK(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &e), "exec edge add");
  CHECK(write(p[1], "x", 1) == 1, "exec edge write");
  pid_t child = fork();
  CHECK(child >= 0, "exec edge fork");
  if (!child) {
    struct sigevent ev = {.sigev_notify = SIGEV_NONE};
    timer_t timer;
    CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "exec edge timer");
    char number[32];
    snprintf(number, sizeof(number), "%d", ep);
    execl(self_path, "edge-restored", number, NULL);
    _exit(3);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "exec edge child %#x", status);
  CHECK(!epoll_wait(ep, &e, 1, 0), "duplicate after exec");
  puts("ok exec_edges");
}

static void queue_survivors(void) {
  struct sigevent ev = {.sigev_notify = SIGEV_NONE};
  timer_t timer;
  CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "exec timer");
  int p[2];
  CHECK(!pipe(p) && dup2(p[0], 510) == 510 && dup2(p[1], 511) == 511, "exec pipe");
  close(p[0]);
  close(p[1]);
  int ep = epoll_create1(EPOLL_CLOEXEC), ino = inotify_init1(IN_CLOEXEC | IN_NONBLOCK);
  pid_t child = fork();
  CHECK(child >= 0, "queue child");
  if (!child) _exit(37);
  int pid = pidfd_open(child, 0);
  int queues[] = {ep, ino, pid};
  for (int i = 0; i < 3; i++) {
    CHECK(dup2(queues[i], 520 + i) == 520 + i && dup2(queues[i], 530 + i) == 530 + i,
          "survivors %d", i);
  }
  CHECK(dup2(ep, 0) == 0, "queue on stdin");
  struct epoll_event event = {.events = EPOLLIN | EPOLLET, .data.u64 = 77};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, 510, &event) && write(511, "a", 1) == 1, "edge");
  CHECK(epoll_wait(ep, &event, 1, 1000) == 1 && event.data.u64 == 77, "consume edge");
  event = (struct epoll_event){.events = EPOLLIN | EPOLLET, .data.u64 = 88};
  CHECK(!epoll_ctl(ep, EPOLL_CTL_ADD, 522, &event), "watch pidfd");
  siginfo_t info = {0};
  CHECK(!waitid(P_PID, child, &info, WEXITED | WNOWAIT) && info.si_status == 37, "zombie");
  int file = open("/data/local/tmp/queue-file", O_CREAT | O_TRUNC | O_RDWR, 0600);
  CHECK(file >= 0 && dup2(file, 512) == 512, "watch file");
  close(file);
  CHECK(inotify_add_watch(ino, "/data/local/tmp/queue-file", IN_MODIFY) > 0, "watch");
  CHECK(write(512, "b", 1) == 1, "modify");
  struct pollfd ready = {.fd = ino, .events = POLLIN};
  CHECK(poll(&ready, 1, 1000) == 1, "pending modification");
  execl(self_path, "queue-restored", NULL);
  CHECK(0, "exec survivors");
}

static void queue_restored(void) {
  for (int i = 0; i < 3; i++) {
    CHECK(fcntl(520 + i, F_GETFD) == 0 && fcntl(530 + i, F_GETFD) == 0, "open %d", i);
  }
  struct epoll_event event;
  CHECK(epoll_wait(530, &event, 1, 1000) == 1 && event.data.u64 == 88 &&
            (event.events & EPOLLIN), "pending pidfd edge");
  CHECK(!epoll_wait(0, &event, 1, 0), "consumed edge replayed");
  char byte;
  CHECK(read(510, &byte, 1) == 1 && write(511, "c", 1) == 1, "new edge");
  CHECK(epoll_wait(530, &event, 1, 1000) == 1 && event.data.u64 == 77, "missing edge");
  CHECK(!epoll_wait(520, &event, 1, 0), "duplicate edge");
  struct inotify_event note;
  CHECK((fcntl(521, F_GETFL) & O_NONBLOCK) && read(521, &note, sizeof(note)) == sizeof(note)
            && note.mask == IN_MODIFY, "pending note");
  CHECK(read(531, &note, sizeof(note)) == -1 && errno == EAGAIN, "duplicate note");
  CHECK(write(512, "d", 1) == 1, "modify after exec");
  struct pollfd ready = {.fd = 531, .events = POLLIN};
  CHECK(poll(&ready, 1, 1000) == 1 && read(531, &note, sizeof(note)) == sizeof(note)
            && note.mask == IN_MODIFY, "new note");
  siginfo_t info = {0};
  CHECK(!waitid(P_PIDFD, 532, &info, WEXITED) && info.si_status == 37, "reap via alias");
  ready = (struct pollfd){.fd = 522};
  CHECK(poll(&ready, 1, 1000) == 1 && ready.revents == POLLHUP, "pidfd reap");
  CHECK(epoll_wait(520, &event, 1, 1000) == 1 && event.data.u64 == 88 &&
            (event.events & EPOLLHUP), "epoll reap");
  unlink("/data/local/tmp/queue-file");
  puts("ok queue_survivors");
}

static void kqueue_host_exec(void) {
  // A live POSIX timer requires a host exec. Darwin drops every
  // kqueue even if the runtime clears its descriptor flags.
  struct sigevent ev = {.sigev_notify = SIGEV_NONE};
  timer_t timer;
  CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "exec timer");
  int queues[] = {epoll_create1(EPOLL_CLOEXEC), inotify_init1(IN_CLOEXEC), pidfd_open(getpid(), 0)};
  for (int i = 0; i < 3; i++) {
    CHECK(queues[i] >= 0 && dup3(queues[i], 512 + i, O_CLOEXEC) == 512 + i, "queue %d", i);
  }
  CHECK(execl("/data/local/tmp/missing", "missing", NULL) == -1 && errno == ENOENT, "failed exec");
  for (int i = 0; i < 3; i++) CHECK(fcntl(512 + i, F_GETFD) == FD_CLOEXEC, "still open");
  execl(self_path, "queue-exec", NULL);
  CHECK(0, "exec");
}

static void exec_image(void) {
  char out[4096];
  char* argv[] = {"linker64-renamed", NULL};
  int st = run_capture(1, "/system/bin/linker64", argv, out, sizeof(out));
  CHECK(WIFEXITED(st) && strstr(out, "Usage: linker64-renamed") != NULL, "status %#x, output '%s'",
        st, out);
  printf("ok exec_image\n");
}

static void exec_argv(void) {
  char out[4096];
  char* argv[] = {"zeroth", "one", "two words", NULL};
  int st = run_capture(0, self_path, argv, out, sizeof(out));
  char want[512];
  snprintf(want, sizeof(want), "argv zeroth|one|two words|\nexecfn %s\nenv CHECK_ENV=yes\n", self_path);
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0 && strcmp(out, want) == 0, "got '%s'", out);

  // Empty argv: Linux supplies an empty argv[0].
  char* none[] = {NULL};
  st = run_capture(0, self_path, none, out, sizeof(out));
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 3, "empty argv: status %#x '%s'", st, out);

  CHECK(execve("/data/local/tmp/missing", argv, NULL) == -1 && errno == ENOENT, "missing");
  CHECK(execve("/data/local/tmp", argv, NULL) == -1 && errno == EACCES, "directory");
  printf("ok exec_argv\n");
}

static void exec_script(void) {
  const char* script = "/data/local/tmp/script.sh";
  int fd = open(script, O_WRONLY | O_CREAT | O_TRUNC, 0755);
  CHECK(fd >= 0, "create script");
  char line[256];
  int n = snprintf(line, sizeof(line), "#! %s  argv  opt arg \nexit 1\n", self_path);
  CHECK(write(fd, line, n) == n, "write script");
  close(fd);
  char out[4096];
  char* argv[] = {"ignored", "extra", NULL};
  int st = run_capture(0, script, argv, out, sizeof(out));
  char want[512];
  snprintf(want, sizeof(want), "argv %s|argv  opt arg|%s|extra|\nexecfn %s\nenv CHECK_ENV=yes\n",
           self_path, script, script);
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0 && strcmp(out, want) == 0, "got '%s'", out);

  fd = open(script, O_WRONLY | O_TRUNC);
  write(fd, "plain text\n", 11);
  close(fd);
  CHECK(execve(script, argv, NULL) == -1 && errno == ENOEXEC, "not executable format");
  unlink(script);
  printf("ok exec_script\n");
}

static void on_usr1(int sig) { (void)sig; }

// What execve resets and what it keeps (execve(2)): caught handlers go to
// SIG_DFL, ignored ones stay ignored; the mask and pending signals stay;
// close-on-exec fds close, others stay; the name is the new program's;
// other processes read the new command line.
static int exec_state_child(char** argv) {
  int plain = atoi(argv[1]), cloexec = atoi(argv[2]);
  int bad = 0;
  struct sigaction sa;
  sigaction(SIGUSR1, NULL, &sa);
  bad |= (sa.sa_handler != SIG_DFL || sa.sa_flags != 0) << 0;
  sigaction(SIGUSR2, NULL, &sa);
  bad |= (sa.sa_handler != SIG_IGN) << 1;
  sigset_t set;
  sigprocmask(SIG_BLOCK, NULL, &set);
  bad |= !sigismember(&set, SIGTERM) << 2;
  sigpending(&set);
  bad |= !sigismember(&set, SIGTERM) << 3;
  bad |= !(fcntl(cloexec, F_GETFD) == -1 && errno == EBADF) << 4;
  bad |= (fcntl(plain, F_GETFD) != 0) << 5;
  char comm[32] = {0};
  int fd = open("/proc/self/comm", O_RDONLY);
  read(fd, comm, sizeof(comm) - 1);
  close(fd);
  bad |= (strcmp(comm, "process\n") != 0) << 6;
  char b = bad ? 'x' : 'k';
  write(plain, &b, 1);
  for (;;) sleep(1);
}

static void exec_state(void) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    signal(SIGUSR1, on_usr1);
    signal(SIGUSR2, SIG_IGN);
    sigset_t term;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigprocmask(SIG_BLOCK, &term, NULL);
    kill(getpid(), SIGTERM);
    prctl(PR_SET_NAME, "renamed");
    int cloexec = open(self_path, O_RDONLY | O_CLOEXEC);
    char a1[16], a2[16];
    snprintf(a1, sizeof(a1), "%d", p[1]);
    snprintf(a2, sizeof(a2), "%d", cloexec);
    execve(self_path, (char*[]){"execstate", a1, a2, NULL}, NULL);
    _exit(127);
  }
  close(p[1]);
  char b = 0;
  CHECK(read(p[0], &b, 1) == 1 && b == 'k', "the exec'd child's checks: '%c'", b);
  char path[64], cmd[256] = {0}, want[64];
  snprintf(path, sizeof(path), "/proc/%d/cmdline", pid);
  int fd = open(path, O_RDONLY);
  int n = read(fd, cmd, sizeof(cmd));
  close(fd);
  int wn = snprintf(want, sizeof(want), "execstate%c%d%c", 0, p[1], 0);
  CHECK(n > wn && memcmp(cmd, want, wn) == 0, "cmdline '%.*s'", n, cmd);
  kill(pid, SIGKILL);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFSIGNALED(st), "status %#x", st);
  close(p[0]);
  printf("ok exec_state\n");
}

static void waitid_variants(void) {
  pid_t pid = fork();
  if (pid == 0) {
    for (;;) sleep(100);
  }
  siginfo_t si;
  memset(&si, 0xff, sizeof(si));
  CHECK(waitid(P_PID, pid, &si, WEXITED | WNOHANG) == 0 && si.si_pid == 0, "running: pid %d",
        si.si_pid);
  int fd = pidfd_open(pid, 0);
  CHECK(fd >= 0, "pidfd_open");

  CHECK(pidfd_send_signal(fd, SIGSTOP) == 0, "SIGSTOP");
  CHECK(waitid(P_PID, pid, &si, WSTOPPED) == 0, "stopped");
  CHECK(si.si_signo == SIGCHLD && si.si_code == CLD_STOPPED && si.si_status == SIGSTOP &&
            si.si_pid == pid,
        "stop: signo %d code %d status %d", si.si_signo, si.si_code, si.si_status);
  CHECK(pidfd_send_signal(fd, SIGCONT) == 0, "SIGCONT");
  CHECK(waitid(P_ALL, 0, &si, WCONTINUED) == 0 && si.si_code == CLD_CONTINUED, "continued: code %d",
        si.si_code);

  CHECK(pidfd_send_signal(fd, SIGTERM) == 0, "SIGTERM");
  CHECK(waitid(P_PIDFD, fd, &si, WEXITED | WNOWAIT) == 0, "nowait");
  CHECK(si.si_code == CLD_KILLED && si.si_status == SIGTERM, "killed: code %d status %d",
        si.si_code, si.si_status);
  struct rusage ru;
  memset(&ru, 0xff, sizeof(ru));
  CHECK(syscall(SYS_waitid, P_PGID, 0, &si, WEXITED, &ru) == 0 && si.si_pid == pid, "reap");
  CHECK(ru.ru_utime.tv_usec < 1000000 && ru.ru_maxrss >= 0, "rusage");
  CHECK(waitid(P_ALL, 0, &si, WEXITED) == -1 && errno == ECHILD, "no more children");
  CHECK(waitid(P_ALL, 0, &si, WNOHANG) == -1 && errno == EINVAL, "no event type");
  close(fd);
  printf("ok waitid_variants\n");
}

static void pidfd_poll(void) {
  int go[2];
  CHECK(pipe(go) == 0, "pipe");
  pid_t pid = fork();
  if (pid == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(5);
  }
  close(go[0]);
  int fd = pidfd_open(pid, PIDFD_NONBLOCK);
  CHECK(fd >= 0, "pidfd_open");
  CHECK((fcntl(fd, F_GETFD) & FD_CLOEXEC) != 0, "pidfds close on exec");
  struct pollfd pfd = {fd, POLLIN, 0};
  CHECK(poll(&pfd, 1, 0) == 0, "readable before exit");
  // A forked process inherits the pidfd.
  pid_t other = fork();
  if (other == 0) _exit(fcntl(fd, F_GETFD) >= 0 && pidfd_send_signal(fd, 0) == 0 ? 0 : 1);
  int st;
  CHECK(waitpid(other, &st, 0) == other && WIFEXITED(st) && WEXITSTATUS(st) == 0, "inherited");
  siginfo_t si;
  CHECK(waitid(P_PIDFD, fd, &si, WEXITED) == -1 && errno == EAGAIN, "nonblocking pidfd");
  write(go[1], "x", 1);
  CHECK(poll(&pfd, 1, 5000) == 1 && (pfd.revents & POLLIN), "readable after exit");
  CHECK(waitid(P_PIDFD, fd, &si, WEXITED) == 0 && si.si_status == 5, "status %d", si.si_status);
  CHECK(pidfd_send_signal(fd, 0) == -1 && errno == ESRCH, "reaped");
  close(fd);
  CHECK(pidfd_send_signal(fd, 0) == -1 && errno == EBADF, "closed pidfd");
  CHECK(pidfd_open(getpid(), 0x1234) == -1 && errno == EINVAL, "flags");
  printf("ok pidfd_poll\n");
}

// A dup of a pidfd (dup, dup3, F_DUPFD, F_DUPFD_CLOEXEC) is the same open
// file, so the same pidfd: it signals, waits and polls, and outlives the
// original's close; a forked child's copies of the dups are pidfds too.
static void pidfd_dup(void) {
  int go[2];
  CHECK(pipe(go) == 0, "pipe");
  pid_t pid = fork();
  if (pid == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(7);
  }
  close(go[0]);
  int fd = pidfd_open(pid, 0);
  CHECK(fd >= 0, "pidfd_open");
  int d[4] = {dup(fd), fcntl(fd, F_DUPFD, 100), fcntl(fd, F_DUPFD_CLOEXEC, 0), 200};
  CHECK(dup3(fd, d[3], O_CLOEXEC) == d[3], "dup3");
  for (int i = 0; i < 4; i++) CHECK(d[i] >= 0 && pidfd_send_signal(d[i], 0) == 0, "dup %d", i);
  close(fd);
  pid_t other = fork();
  if (other == 0) {
    int again = dup(d[1]);
    _exit(pidfd_send_signal(d[0], 0) == 0 && pidfd_send_signal(again, 0) == 0 ? 0 : 1);
  }
  int st;
  CHECK(waitpid(other, &st, 0) == other && WIFEXITED(st) && WEXITSTATUS(st) == 0, "inherited");
  int readable = epoll_create1(0), reaped = epoll_create1(0);
  struct epoll_event in = {.events = EPOLLIN, .data.fd = d[1]};
  struct epoll_event none = {.events = 0, .data.fd = d[0]};
  CHECK(epoll_ctl(readable, EPOLL_CTL_ADD, d[1], &in) == 0, "epoll IN");
  CHECK(epoll_ctl(reaped, EPOLL_CTL_ADD, d[0], &none) == 0, "epoll none");
  struct pollfd pfd = {d[2], POLLIN, 0};
  CHECK(poll(&pfd, 1, 0) == 0, "readable before exit");
  write(go[1], "x", 1);
  CHECK(poll(&pfd, 1, 5000) == 1 && pfd.revents == POLLIN, "exit: %#x", pfd.revents);
  struct epoll_event got;
  CHECK(epoll_wait(readable, &got, 1, 5000) == 1 && got.data.fd == d[1] && got.events == EPOLLIN,
        "epoll exit: %#x", got.events);
  CHECK(epoll_wait(reaped, &got, 1, 0) == 0, "hung up before reap");
  siginfo_t si;
  CHECK(waitid(P_PIDFD, d[3], &si, WEXITED) == 0 && si.si_pid == pid && si.si_status == 7,
        "waitid: pid %d status %d", si.si_pid, si.si_status);
  CHECK(epoll_wait(reaped, &got, 1, 5000) == 1 && got.data.fd == d[0] && got.events == EPOLLHUP,
        "epoll reap: %#x", got.events);
  pfd.events = 0;
  CHECK(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLHUP, "reap: %#x", pfd.revents);
  CHECK(pidfd_send_signal(d[1], 0) == -1 && errno == ESRCH, "reaped");
  for (int i = 0; i < 4; i++) close(d[i]);
  close(readable);
  close(reaped);
  close(go[1]);
  printf("ok pidfd_dup\n");
}

// A pidfd's O_NONBLOCK is its open file's status flag: F_SETFL sets and
// clears it, F_GETFL reports it, and waitid(P_PIDFD) reads it when it runs.
static void pidfd_setfl(void) {
  int go[2];
  CHECK(pipe(go) == 0, "pipe");
  pid_t pid = fork();
  if (pid == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(3);
  }
  close(go[0]);
  int fd = pidfd_open(pid, 0), d = dup(fd);
  CHECK(fd >= 0 && d >= 0, "pidfd_open");
  CHECK((fcntl(fd, F_GETFL) & O_NONBLOCK) == 0, "blocking at open");
  CHECK(fcntl(fd, F_SETFL, O_NONBLOCK) == 0, "F_SETFL");
  CHECK(fcntl(d, F_GETFL) & PIDFD_NONBLOCK, "dup's F_GETFL");
  siginfo_t si;
  CHECK(waitid(P_PIDFD, d, &si, WEXITED) == -1 && errno == EAGAIN, "nonblocking after F_SETFL");
  int nb = pidfd_open(pid, PIDFD_NONBLOCK);
  CHECK(nb >= 0 && fcntl(nb, F_GETFL) & O_NONBLOCK, "PIDFD_NONBLOCK in F_GETFL");
  pid_t child = fork();
  if (child == 0) _exit(fcntl(nb, F_GETFL) & O_NONBLOCK && fcntl(fd, F_GETFL) & O_NONBLOCK ? 0 : 1);
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st) && WEXITSTATUS(st) == 0, "forked");
  CHECK(fcntl(fd, F_SETFL, 0) == 0 && (fcntl(d, F_GETFL) & O_NONBLOCK) == 0, "cleared");
  write(go[1], "x", 1);
  CHECK(waitid(P_PIDFD, fd, &si, WEXITED) == 0 && si.si_status == 3, "status %d", si.si_status);
  close(fd);
  close(d);
  close(nb);
  close(go[1]);
  printf("ok pidfd_setfl\n");
}

// Each fd number keeps its own close-on-exec flag across fork, also when
// it shares its open file (a kqueue the child makes again) with others,
// and the open file keeps its O_NONBLOCK and O_ASYNC.
static void kqueue_fd_cloexec_fork(void) {
  int go[2];
  CHECK(pipe(go) == 0, "pipe");
  pid_t pid = fork();
  if (pid == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(0);
  }
  close(go[0]);
  int objects[3] = {pidfd_open(pid, 0), epoll_create1(EPOLL_CLOEXEC), inotify_init1(0)};
  int fds[6];
  for (int i = 0; i < 3; i++) {
    CHECK(objects[i] >= 0, "object %d", i);
    fds[2 * i] = fcntl(objects[i], F_DUPFD, 0);
    fds[2 * i + 1] = fcntl(objects[i], F_DUPFD_CLOEXEC, 0);
    CHECK(fds[2 * i] >= 0 && fds[2 * i + 1] >= 0, "dup %d", i);
  }
  CHECK(fcntl(objects[0], F_SETFL, O_ASYNC) == 0 &&
            fcntl(objects[1], F_SETFL, O_NONBLOCK | O_ASYNC) == 0 &&
            fcntl(objects[2], F_SETFL, O_NONBLOCK) == 0,
        "F_SETFL");
  pid_t child = fork();
  if (child == 0) {
    int bad = 0;
    for (int i = 0; i < 6; i++) bad |= fcntl(fds[i], F_GETFD) != (i % 2 ? FD_CLOEXEC : 0);
    bad |= fcntl(objects[0], F_GETFD) != FD_CLOEXEC || fcntl(objects[1], F_GETFD) != FD_CLOEXEC ||
           fcntl(objects[2], F_GETFD) != 0;
    for (int i = 0; i < 6; i++) bad |= !(fcntl(fds[i], F_GETFL) & O_NONBLOCK) != (i < 2);
    for (int i = 0; i < 6; i++) bad |= !(fcntl(fds[i], F_GETFL) & O_ASYNC) != (i >= 4);
    _exit(bad);
  }
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st) && WEXITSTATUS(st) == 0,
        "child flags %#x", st);
  for (int i = 0; i < 6; i++) close(fds[i]);
  for (int i = 0; i < 3; i++) close(objects[i]);
  write(go[1], "x", 1);
  close(go[1]);
  CHECK(waitpid(pid, &st, 0) == pid, "reap");
  printf("ok kqueue_fd_cloexec_fork\n");
}

// The F_SETSIG signals `sig` naming fd `fd` with POLL_IN that arrive
// within 300 ms of each other.
static int fasync_signals(int sig, int fd) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  int n = 0;
  for (;;) {
    struct timespec t = {0, 300 * 1000 * 1000};
    siginfo_t si;
    if (sigtimedwait(&set, &si, &t) != sig) return n;
    n += si.si_fd == fd && si.si_code == POLL_IN;
  }
}

// Set both ownership and O_ASYNC after fork, through a number that no
// longer exists in the recipient. No F_GETFL or read primes its watcher.
static void inotify_late_async(void) {
  int sig = SIGRTMIN + 2;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  CHECK(!sigprocmask(SIG_BLOCK, &set, NULL), "block");
  const char* dir = "/data/local/tmp/inotify-late";
  const char* path = "/data/local/tmp/inotify-late/event";
  unlink(path);
  mkdir(dir, 0755);
  int ino = inotify_init1(IN_NONBLOCK), go[2], ack[2];
  CHECK(ino >= 0 && inotify_add_watch(ino, dir, IN_CREATE) >= 0, "watch");
  CHECK(!pipe(go) && !pipe(ack), "pipes");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  char byte;
  if (!pid) {
    close(go[1]);
    close(ack[0]);
    int alias = dup(ino);
    CHECK(alias >= 0 && !close(ino), "move");
    CHECK(write(ack[1], "r", 1) == 1 && read(go[0], &byte, 1) == 1, "registered");
    CHECK(!close(open(path, O_CREAT | O_WRONLY, 0644)), "create");
    CHECK(fasync_signals(sig, ino) == 1, "missing or duplicate event signal");
    CHECK(fcntl(alias, F_GETFL) & O_ASYNC, "async status");
    char buf[512];
    CHECK(read(alias, buf, sizeof(buf)) > 0, "event");
    _exit(0);
  }
  close(go[0]);
  close(ack[1]);
  CHECK(read(ack[0], &byte, 1) == 1, "ready");
  CHECK(!fcntl(ino, F_SETOWN, pid) && !fcntl(ino, F_SETSIG, sig), "owner");
  CHECK(!fcntl(ino, F_SETFL, O_ASYNC | O_NONBLOCK) && !close(ino), "enable and close");
  CHECK(write(go[1], "g", 1) == 1, "start");
  int status;
  CHECK(waitpid(pid, &status, 0) == pid && !status, "child %#x", status);
  unlink(path);
  rmdir(dir);
  puts("ok inotify_late_async");
}

// A fork child shares an O_ASYNC socket and inotify with its parent, as
// Linux's one open file: each event signals the owner once, also after
// the parent clears and sets O_ASYNC again; F_SETSIG and O_ASYNC through
// the parent hold for the child's copy; and the child's copy signals once
// the parent closed its own. The owner is not
// the namespace's init, which takes no siginfo from another process.
static void fasync_fork_once_owner(void) {
  int sig = SIGRTMIN + 2, sig2 = SIGRTMIN + 4;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  sigaddset(&set, sig2);
  CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0, "block");
  char dir[] = "/data/local/tmp/fasync-fork-XXXXXX";
  CHECK(mkdtemp(dir), "mkdtemp");
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
  int ino = inotify_init1(IN_NONBLOCK);
  CHECK(ino >= 0 && inotify_add_watch(ino, dir, IN_CREATE) >= 0, "inotify");
  int fds[2] = {sv[0], ino};
  for (int i = 0; i < 2; i++)
    CHECK(fcntl(fds[i], F_SETOWN, getpid()) == 0 && fcntl(fds[i], F_SETSIG, sig) == 0 &&
              fcntl(fds[i], F_SETFL, fcntl(fds[i], F_GETFL) | O_ASYNC) == 0,
          "fasync %d", i);
  int go[2];
  CHECK(pipe(go) == 0, "pipe");
  pid_t child = fork();
  if (child == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(0);
  }
  close(go[0]);
  usleep(200 * 1000);
  CHECK(write(sv[1], "x", 1) == 1, "write");
  int n = fasync_signals(sig, sv[0]);
  CHECK(n == 1, "socket signals %d", n);
  char path[64];
  snprintf(path, sizeof(path), "%s/a", dir);
  close(open(path, O_CREAT | O_WRONLY, 0644));
  n = fasync_signals(sig, ino);
  CHECK(n == 1, "inotify signals %d", n);
  int flags = fcntl(sv[0], F_GETFL);
  CHECK(fcntl(sv[0], F_SETFL, flags & ~O_ASYNC) == 0, "clear O_ASYNC");
  CHECK(write(sv[1], "x", 1) == 1, "write");
  n = fasync_signals(sig, sv[0]);
  CHECK(n == 0, "signals without O_ASYNC %d", n);
  CHECK(fcntl(sv[0], F_SETFL, flags) == 0, "set O_ASYNC");
  CHECK(write(sv[1], "x", 1) == 1, "write");
  n = fasync_signals(sig, sv[0]);
  CHECK(n == 1, "signals after O_ASYNC again %d", n);
  CHECK(fcntl(sv[0], F_SETSIG, sig2) == 0, "F_SETSIG");
  for (int i = 0; i < 3; i++) {
    CHECK(write(sv[1], "x", 1) == 1, "write");
    n = fasync_signals(sig2, sv[0]);
    CHECK(n == 1, "signals after F_SETSIG %d", n);
  }
  n = fasync_signals(sig, sv[0]);
  CHECK(n == 0, "old signal %d", n);
  int s0 = sv[0];
  close(sv[0]);
  CHECK(write(sv[1], "y", 1) == 1, "write after close");
  n = fasync_signals(sig2, s0);
  CHECK(n == 1, "child's copy signals %d", n);
  write(go[1], "x", 1);
  close(go[1]);
  int st;
  CHECK(waitpid(child, &st, 0) == child, "reap");
  close(sv[1]);
  close(ino);
  unlink(path);
  rmdir(dir);
  exit(0);
}

static void fasync_fork_once(void) {
  pid_t owner = fork();
  if (owner == 0) fasync_fork_once_owner();
  int st;
  CHECK(waitpid(owner, &st, 0) == owner && WIFEXITED(st) && WEXITSTATUS(st) == 0, "owner %#x", st);
  printf("ok fasync_fork_once\n");
}

// Each holder in turn clears O_ASYNC and the other sets it again: the one
// that stopped watching gives up signalling, so each event still signals
// the owner once.
static void fasync_handoff_owner(void) {
  int sig = SIGRTMIN + 5;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0, "block");
  int sv[2], cmd[2], ack[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && pipe(cmd) == 0 && pipe(ack) == 0, "fds");
  CHECK(fcntl(sv[0], F_SETOWN, getpid()) == 0 && fcntl(sv[0], F_SETSIG, sig) == 0 &&
            fcntl(sv[0], F_SETFL, O_ASYNC) == 0,
        "fasync");
  pid_t child = fork();
  if (child == 0) {
    char c;
    while (read(cmd[0], &c, 1) == 1 && c != 'q') {
      fcntl(sv[0], F_SETFL, c == 's' ? O_ASYNC : 0);
      write(ack[1], &c, 1);
    }
    _exit(0);
  }
  usleep(200 * 1000);
  for (int round = 0; round < 2; round++) {
    // Someone wins the election.
    CHECK(write(sv[1], "x", 1) == 1, "write");
    int n = fasync_signals(sig, sv[0]);
    CHECK(n == 1, "round %d: signals %d", round, n);
    char c = round == 0 ? 's' : 'c';
    if (round == 0) CHECK(fcntl(sv[0], F_SETFL, 0) == 0, "parent clears");
    else {
      CHECK(write(cmd[1], &c, 1) == 1 && read(ack[0], &c, 1) == 1, "child clears");
      c = 's';
    }
    if (round == 0) CHECK(write(cmd[1], &c, 1) == 1 && read(ack[0], &c, 1) == 1, "child sets");
    else CHECK(fcntl(sv[0], F_SETFL, O_ASYNC) == 0, "parent sets");
    CHECK(write(sv[1], "y", 1) == 1, "write");
    n = fasync_signals(sig, sv[0]);
    CHECK(n == 1, "round %d after the hand-off: signals %d", round, n);
  }
  CHECK(write(cmd[1], "q", 1) == 1, "quit");
  int st;
  CHECK(waitpid(child, &st, 0) == child, "reap");
  exit(0);
}

// Concurrent owner changes from two holders lose none: each reads back
// what it just set.
static void fasync_record_race_owner(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
  CHECK(fcntl(sv[0], F_SETSIG, SIGRTMIN) == 0, "F_SETSIG");
  pid_t parent = getpid();
  pid_t child = fork();
  if (child == 0) {
    pid_t me = getpid();
    int bad = 0;
    for (int i = 0; i < 3000; i++) {
      pid_t want = i % 2 ? me : parent;
      fcntl(sv[0], F_SETOWN, want);
      bad += fcntl(sv[0], F_GETOWN) != want;
    }
    _exit(bad ? 1 : 0);
  }
  int bad = 0;
  for (int i = 0; i < 3000; i++) {
    int want = SIGRTMIN + i % 2;
    fcntl(sv[0], F_SETSIG, want);
    bad += fcntl(sv[0], F_GETSIG) != want;
  }
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st), "reap");
  CHECK(bad == 0 && WEXITSTATUS(st) == 0, "lost changes: parent %d, child %d", bad,
        WEXITSTATUS(st));
  exit(0);
}

static void fasync_shared_record(void) {
  void (*owners[2])(void) = {fasync_handoff_owner, fasync_record_race_owner};
  for (int i = 0; i < 2; i++) {
    pid_t owner = fork();
    if (owner == 0) owners[i]();
    int st;
    CHECK(waitpid(owner, &st, 0) == owner && WIFEXITED(st) && WEXITSTATUS(st) == 0,
          "case %d: %#x", i, st);
  }
  printf("ok fasync_shared_record\n");
}

// A forked child inherits an epoll fd with its registrations.
static void epoll_fork(void) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 0x1234};
  CHECK(ep >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev) == 0, "epoll_ctl");
  // A ready descriptor can have no pending edge. Keep it readable
  // alongside a second descriptor whose edge has not yet been delivered.
  int a[2], b[2], edges = epoll_create1(0);
  CHECK(edges >= 0 && !pipe(a) && !pipe(b), "edge pipes");
  ev.events = EPOLLIN | EPOLLET;
  ev.data.u64 = 1;
  CHECK(!epoll_ctl(edges, EPOLL_CTL_ADD, a[0], &ev), "edge a");
  ev.data.u64 = 2;
  CHECK(!epoll_ctl(edges, EPOLL_CTL_ADD, b[0], &ev), "edge b");
  CHECK(write(a[1], "a", 1) == 1 && epoll_wait(edges, &ev, 1, 500) == 1 &&
        ev.data.u64 == 1 && write(b[1], "b", 1) == 1, "edge setup");
  int alias = dup(edges);
  CHECK(alias >= 0, "edge alias");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    struct epoll_event batch[2];
    int count = epoll_wait(alias, batch, 2, 500);
    CHECK(count == 1 && batch[0].data.u64 == 2, "pending edges %d", count);
    CHECK(!epoll_wait(edges, batch, 2, 0), "replayed edge");
    char byte;
    CHECK(read(a[0], &byte, 1) == 1 && write(a[1], "c", 1) == 1 &&
          epoll_wait(edges, &ev, 1, 500) == 1 && ev.data.u64 == 1, "new edge");
    struct epoll_event got;
    int n = epoll_wait(ep, &got, 1, 5000);
    _exit(n == 1 && got.data.u64 == 0x1234 && (fcntl(ep, F_GETFD) & FD_CLOEXEC) ? 0 : 1);
  }
  CHECK(write(p[1], "x", 1) == 1, "write");
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child %#x", st);
  printf("ok epoll_fork\n");
}

// After fork, private memory is each process's own copy and shared memory
// is one: writes to a private page after the fork stay in the process that
// made them, in both directions, while a MAP_SHARED page and a memfd
// mapping carry them across. Descriptors (with their close-on-exec flags),
// an eventfd watched by epoll, an inotify watch and an armed timerfd come
// along.
static void fork_memory(void) {
  enum { PAGE = 16384 };
  char* priv = mmap(NULL, 4 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  char* shared = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  int mfd = memfd_create("fork_memory", MFD_CLOEXEC);
  CHECK(mfd >= 0 && ftruncate(mfd, PAGE) == 0, "memfd");
  char* viamfd = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_SHARED, mfd, 0);
  // A page protected to nothing keeps its contents.
  char* hidden = mmap(NULL, PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(priv != MAP_FAILED && shared != MAP_FAILED && viamfd != MAP_FAILED && hidden != MAP_FAILED,
        "mmap");
  strcpy(priv, "before");
  strcpy(priv + 3 * PAGE, "far");
  strcpy(shared, "before");
  strcpy(viamfd, "before");
  strcpy(hidden, "hidden");
  CHECK(mprotect(hidden, PAGE, PROT_NONE) == 0, "mprotect");
  static int in_data = 1;
  int cloexec_fd = open("/data/local/tmp/process", O_RDONLY | O_CLOEXEC);
  int plain_fd = open("/data/local/tmp/process", O_RDONLY);
  int efd = eventfd(0, EFD_CLOEXEC);
  int ep = epoll_create1(EPOLL_CLOEXEC);
  struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 0xfeed};
  CHECK(cloexec_fd >= 0 && plain_fd >= 0 && efd >= 0 && ep >= 0, "fds");
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, efd, &ev) == 0, "epoll_ctl");
  mkdir("/data/local/tmp/watched", 0700);
  unlink("/data/local/tmp/watched/new");
  int in = inotify_init1(IN_CLOEXEC);
  CHECK(in >= 0 && inotify_add_watch(in, "/data/local/tmp/watched", IN_CREATE) >= 0, "inotify");
  int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
  struct itimerspec its = {.it_value = {.tv_nsec = 50 * 1000 * 1000}};
  CHECK(tfd >= 0 && timerfd_settime(tfd, 0, &its, NULL) == 0, "timerfd");
  int go[2], back[2];
  CHECK(pipe(go) == 0 && pipe(back) == 0, "pipes");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    char c;
    int bad = 0;
    bad |= strcmp(priv, "before") || strcmp(priv + 3 * PAGE, "far") || in_data != 1;
    bad |= (mprotect(hidden, PAGE, PROT_READ) != 0 || strcmp(hidden, "hidden")) << 1;
    bad |= !((fcntl(cloexec_fd, F_GETFD) & FD_CLOEXEC) && fcntl(plain_fd, F_GETFD) == 0) << 2;
    // The parent writes, then lets us look.
    if (read(go[0], &c, 1) != 1) _exit(99);
    bad |= (strcmp(priv, "before") || in_data != 1) << 3;
    bad |= (strcmp(shared, "parent") || strcmp(viamfd, "parent")) << 4;
    strcpy(priv, "child");
    in_data = 3;
    strcpy(shared, "child");
    strcpy(viamfd, "child");
    uint64_t one = 1;
    bad |= (write(efd, &one, 8) != 8) << 6;
    struct epoll_event got;
    bad |= (epoll_wait(ep, &got, 1, 5000) != 1 || got.data.u64 != 0xfeed) << 6;
    close(open("/data/local/tmp/watched/new", O_CREAT | O_WRONLY, 0600));
    char buf[256];
    struct pollfd pin = {.fd = in, .events = POLLIN};
    bad |= (poll(&pin, 1, 5000) != 1 || read(in, buf, sizeof(buf)) <= 0 ||
            ((struct inotify_event*)buf)->mask != IN_CREATE) << 5;
    uint64_t ticks = 0;
    bad |= (read(tfd, &ticks, 8) != 8 || ticks != 1) << 7;
    if (write(back[1], "y", 1) != 1) _exit(98);
    _exit(bad);
  }
  strcpy(priv, "parent");
  in_data = 2;
  strcpy(shared, "parent");
  strcpy(viamfd, "parent");
  CHECK(write(go[1], "x", 1) == 1, "go");
  char c;
  CHECK(read(back[0], &c, 1) == 1, "back");
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child %#x", st);
  CHECK(WEXITSTATUS(st) == 0, "child checks failed: mask %#x", WEXITSTATUS(st));
  CHECK(strcmp(priv, "parent") == 0 && in_data == 2, "the child's private writes stay its own");
  CHECK(strcmp(shared, "child") == 0 && strcmp(viamfd, "child") == 0, "shared writes arrive");
  uint64_t v = 0;
  CHECK(read(efd, &v, 8) == 8 && v == 1, "the child's eventfd write reaches the parent");
  printf("ok fork_memory\n");
}

// Whether touching `p` (writing when `write`) kills a forked child with
// SIGSEGV or SIGBUS.
static int faults(volatile char* p, int write) {
  pid_t pid = fork();
  if (pid == 0) {
    if (write) *p = 1;
    else (void)*p;
    _exit(0);
  }
  int st;
  if (waitpid(pid, &st, 0) != pid) return -1;
  return WIFSIGNALED(st) && (WTERMSIG(st) == SIGSEGV || WTERMSIG(st) == SIGBUS);
}

// Adjacent private mappings are copied as one run (docs/fork.md): each
// page keeps its contents and its own protection in the child (and in the
// child's child), a private file mapping among them included, and the
// copies stay private both ways. A page never touched splits the run.
static void fork_memory_runs(void) {
  enum { PAGE = 16384, N = 9, UNTOUCHED = 4, FILE_PAGE = 7 };
  const int rw = PROT_READ | PROT_WRITE;
  const int prot[N] = {rw, PROT_READ, PROT_NONE, rw, PROT_READ, rw, PROT_READ, PROT_READ | PROT_EXEC, rw};
  char* m = mmap(NULL, N * PAGE, rw, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(m != MAP_FAILED, "mmap");
  int fd = open("/data/local/tmp/process", O_RDONLY | O_CLOEXEC);
  CHECK(fd >= 0, "open");
  CHECK(mmap(m + FILE_PAGE * PAGE, PAGE, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_FIXED, fd, 0) ==
            m + FILE_PAGE * PAGE,
        "file mapping");
  close(fd);
  char want[N][16];
  for (int i = 0; i < N; i++) {
    if (i == FILE_PAGE) {
      memcpy(want[i], m + i * PAGE, sizeof(want[i]));
      CHECK(memcmp(want[i], "\177ELF", 4) == 0, "ELF header");
      continue;
    }
    snprintf(want[i], sizeof(want[i]), "page %d", i);
    if (i != UNTOUCHED) memcpy(m + i * PAGE, want[i], sizeof(want[i]));
    CHECK(mprotect(m + i * PAGE, PAGE, prot[i]) == 0, "mprotect %d", i);
  }
  int go[2], back[2];
  CHECK(pipe(go) == 0 && pipe(back) == 0, "pipes");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    int bad = 0;
    for (int i = 0; i < N; i++) {
      if (!(prot[i] & PROT_READ)) continue;
      int same = i == UNTOUCHED ? m[i * PAGE] == 0 : !memcmp(m + i * PAGE, want[i], sizeof(want[i]));
      bad |= !same << 0;
    }
    for (int i = 0; i < N; i++) {
      bad |= (faults(m + i * PAGE, 0) != !(prot[i] & PROT_READ)) << 1;
      bad |= (faults(m + i * PAGE, 1) != !(prot[i] & PROT_WRITE)) << 2;
    }
    bad |= (mprotect(m + 2 * PAGE, PAGE, PROT_READ) != 0 || strcmp(m + 2 * PAGE, "page 2")) << 3;
    char c;
    if (read(go[0], &c, 1) != 1) _exit(99);
    bad |= (strcmp(m, "page 0") != 0) << 4;
    strcpy(m + 3 * PAGE, "child");
    if (write(back[1], "y", 1) != 1) _exit(98);
    _exit(bad);
  }
  strcpy(m, "parent");
  CHECK(write(go[1], "x", 1) == 1, "go");
  char c;
  CHECK(read(back[0], &c, 1) == 1, "back");
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child %#x", st);
  CHECK(WEXITSTATUS(st) == 0, "child checks failed: mask %#x", WEXITSTATUS(st));
  CHECK(strcmp(m + 3 * PAGE, "page 3") == 0 && m[UNTOUCHED * PAGE] == 0,
        "the child's writes stay its own");
  CHECK(faults(m + PAGE, 1) == 1 && faults(m + 2 * PAGE, 0) == 1, "the parent's protections");
  munmap(m, N * PAGE);
  printf("ok fork_memory_runs\n");
}

#ifndef PR_SET_VMA
#define PR_SET_VMA 0x53564d41
#define PR_SET_VMA_ANON_NAME 0
#endif

enum { RACE_PAGE = 16384, RACE_SIZE = 3 * RACE_PAGE, RACE_KEPT = 8 };
static char* volatile race_kept[RACE_KEPT];
static volatile int race_stop;

// Maps, names and then marks memory, and unmaps it again, until stopped.
static void* race_names(void* arg) {
  (void)arg;
  for (unsigned i = 0; !race_stop; i++) {
    char* old = race_kept[i % RACE_KEPT];
    race_kept[i % RACE_KEPT] = NULL;
    if (old) munmap(old, RACE_SIZE);
    char* p = mmap(NULL, RACE_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (p == MAP_FAILED) continue;
    if (prctl(PR_SET_VMA, PR_SET_VMA_ANON_NAME, p, RACE_SIZE, "fork-race") != 0) _exit(2);
    p[0] = 1;
    race_kept[i % RACE_KEPT] = p;
  }
  return NULL;
}

// The /proc/self/maps line of the mapping holding `p`, if any.
static int maps_line(const char* p, char* line, size_t size) {
  FILE* f = fopen("/proc/self/maps", "r");
  if (!f) return 0;
  int found = 0;
  while (!found && fgets(line, size, f)) {
    unsigned long lo, hi;
    found = sscanf(line, "%lx-%lx", &lo, &hi) == 2 && lo <= (unsigned long)p &&
            (unsigned long)p < hi;
  }
  fclose(f);
  return found;
}

// While another thread maps and names memory, a fork child that has a
// mapping of it also has the mapping's name: the records of the memory
// (names, the program break, stub islands, ...) are never older than the
// memory the child holds, as on Linux, where fork copies them together.
static void fork_records_follow_memory(void) {
  race_stop = 0;
  pthread_t t;
  CHECK(pthread_create(&t, NULL, race_names, NULL) == 0, "thread");
  int checked = 0;
  for (int n = 0; n < 100; n++) {
    int p[2];
    CHECK(pipe(p) == 0, "pipe");
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) {
      int marked = 0, bad = 0;
      for (int i = 0; i < RACE_KEPT; i++) {
        char* m = race_kept[i];
        char line[512];
        if (!m || !maps_line(m, line, sizeof(line)) || !strstr(line, " rw-p ") || m[0] != 1)
          continue;
        marked++;
        bad |= strstr(line, "[anon:fork-race]") == NULL;
      }
      if (write(p[1], &marked, sizeof(marked)) != sizeof(marked)) _exit(3);
      _exit(bad);
    }
    close(p[1]);
    int marked = 0;
    CHECK(read(p[0], &marked, sizeof(marked)) == sizeof(marked), "child report");
    close(p[0]);
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child %#x", st);
    CHECK(WEXITSTATUS(st) == 0, "fork %d: a marked mapping without its name", n);
    checked += marked;
  }
  race_stop = 1;
  pthread_join(t, NULL);
  CHECK(checked > 0, "no mapping was checked");
  printf("ok fork_records_follow_memory\n");
}

static volatile int race_memfd = -1, race_go = -1, race_ready = -1, race_done = -1;

// For each round the main thread starts: makes an executable-mode memfd
// (its contents in memory, not the file), writes it, and then closes its
// last descriptor a varying time later, while the main thread forks.
static void* race_memfds(void* arg) {
  (void)arg;
  for (int n = 0; !race_stop; n++) {
    while (race_go < n)
      if (race_stop) return NULL;
    int fd = memfd_create("fork-race", 0);
    if (fd < 0 || ftruncate(fd, RACE_PAGE) != 0 || pwrite(fd, "old!", 4, 0) != 4) _exit(2);
    void* p = mmap(NULL, RACE_PAGE, PROT_READ | PROT_EXEC, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED || munmap(p, RACE_PAGE) != 0) _exit(3);
    if (pwrite(fd, "new!", 4, 0) != 4) _exit(4);
    race_memfd = fd;
    race_ready = n;
    usleep(n * 37 % 3000);
    race_memfd = -1;
    close(fd);
    race_done = n;
  }
  return NULL;
}

// While another thread closes the last descriptor of an executable-mode
// memfd, a fork child that inherits it reads its contents, not the stale
// file: the memfd's record is saved with the fd table and the memory, and
// its reclaim waits for the copy. Only the close races the fork.
static void fork_memfd_close_race(void) {
  race_stop = 0;
  pthread_t t;
  CHECK(pthread_create(&t, NULL, race_memfds, NULL) == 0, "thread");
  int checked = 0;
  for (int n = 0; n < 100; n++) {
    int p[2];
    CHECK(pipe(p) == 0, "pipe");
    race_go = n;
    while (race_ready < n) {
    }
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) {
      int fd = race_memfd, seen = 0, bad = 0;
      char got[4];
      if (fd >= 0) {
        seen = 1;
        bad = pread(fd, got, 4, 0) != 4 || memcmp(got, "new!", 4) != 0;
      }
      if (write(p[1], &seen, sizeof(seen)) != sizeof(seen)) _exit(3);
      _exit(bad);
    }
    close(p[1]);
    int seen = 0;
    CHECK(read(p[0], &seen, sizeof(seen)) == sizeof(seen), "child report");
    close(p[0]);
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child %#x", st);
    CHECK(WEXITSTATUS(st) == 0, "fork %d: the memfd read its stale file", n);
    checked += seen;
    while (race_done < n) {
    }
  }
  race_stop = 1;
  pthread_join(t, NULL);
  CHECK(checked > 0, "no memfd was checked");
  printf("ok fork_memfd_close_race\n");
}

// Adjacent mappings never touched are allocated afresh in the child as
// one run (docs/fork.md): each page reads as zeros, keeps its own
// protection in the child (and in the child's child) and stays private.
static void fork_untouched_runs(void) {
  enum { PAGE = 16384, N = 6 };
  const int rw = PROT_READ | PROT_WRITE;
  const int prot[N] = {rw, PROT_NONE, PROT_READ, rw, PROT_NONE, rw};
  char* m = mmap(NULL, N * PAGE, rw, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(m != MAP_FAILED, "mmap");
  for (int i = 0; i < N; i++) CHECK(mprotect(m + i * PAGE, PAGE, prot[i]) == 0, "mprotect %d", i);
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    int bad = 0;
    for (int i = 0; i < N; i++) {
      if (prot[i] & PROT_READ) bad |= (m[i * PAGE] != 0) << 0;
      bad |= (faults(m + i * PAGE, 0) != !(prot[i] & PROT_READ)) << 1;
      bad |= (faults(m + i * PAGE, 1) != !(prot[i] & PROT_WRITE)) << 2;
    }
    bad |= (mprotect(m + PAGE, PAGE, rw) != 0 || m[PAGE] != 0) << 3;
    m[PAGE] = 1;
    m[3 * PAGE] = 1;
    _exit(bad);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child %#x", st);
  CHECK(WEXITSTATUS(st) == 0, "child checks failed: mask %#x", WEXITSTATUS(st));
  CHECK(m[3 * PAGE] == 0 && faults(m + PAGE, 0) == 1, "the child's changes stay its own");
  munmap(m, N * PAGE);
  printf("ok fork_untouched_runs\n");
}

// A parent that exits right after fork (daemon()'s double fork): the
// grandchild still starts and runs.
static void fork_then_exit(void) {
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    if (fork() == 0) {
      usleep(100 * 1000);
      _exit(write(p[1], "g", 1) == 1 ? 0 : 1);
    }
    _exit(0);
  }
  close(p[1]);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child %#x", st);
  char c = 0;
  CHECK(read(p[0], &c, 1) == 1 && c == 'g', "the grandchild ran");
  close(p[0]);
  printf("ok fork_then_exit\n");
}

static volatile sig_atomic_t suspend_usr1, suspend_term;
static void count_usr1(int sig) { (void)sig; suspend_usr1++; }
static void count_term(int sig) { (void)sig; suspend_term++; }

// sigsuspend(2) sleeps with a mask; a pending signal that mask blocks
// neither wakes nor kills the process, and is delivered once unblocked.
// (bionic's pause() is sigsuspend with an empty mask, so there it would.)
static void suspend_pending(void) {
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    sigset_t term, usr1, set;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigemptyset(&usr1);
    sigaddset(&usr1, SIGUSR1);
    signal(SIGUSR1, count_usr1);
    sigprocmask(SIG_BLOCK, &term, NULL);
    kill(getpid(), SIGTERM);
    if (sigsuspend(&term) != -1 || errno != EINTR || suspend_usr1 != 1) _exit(10);
    sigprocmask(SIG_BLOCK, &usr1, NULL);
    if (sigpending(&set) != 0 || !sigismember(&set, SIGTERM)) _exit(11);
    if (sigsuspend(&term) != -1 || errno != EINTR || suspend_usr1 != 2) _exit(12);
    // sigsuspend restores the mask it replaced.
    if (sigprocmask(SIG_BLOCK, NULL, &set) != 0 || !sigismember(&set, SIGUSR1)) _exit(13);
    signal(SIGTERM, count_term);
    sigprocmask(SIG_UNBLOCK, &term, NULL);
    _exit(suspend_term == 1 ? 3 : 14);
  }
  int st;
  for (int i = 0; i < 2; i++) {
    usleep(300000);
    CHECK(waitpid(pid, &st, WNOHANG) == 0, "the child ended (%d): status %#x", i, st);
    kill(pid, SIGUSR1);
  }
  CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 3, "status %#x", st);
  printf("ok suspend_pending\n");
}

static volatile uintptr_t raw_return;
static void raw_handler(int sig) {
  (void)sig;
  raw_return = (uintptr_t)__builtin_return_address(0);
}

// A handler installed without SA_RESTORER (raw rt_sigaction; bionic always
// sets one) returns through the vDSO's __kernel_rt_sigreturn, as Linux's
// arm64 setup_return arranges.
static void vdso_sigreturn(void) {
  struct {
    uintptr_t handler;
    unsigned long flags;
    uintptr_t restorer;
    uint64_t mask;
  } ka = {(uintptr_t)raw_handler, 0, 0, 0}, old;
  CHECK(syscall(SYS_rt_sigaction, SIGUSR2, &ka, &old, 8) == 0, "rt_sigaction");
  CHECK(kill(getpid(), SIGUSR2) == 0, "kill");
  uintptr_t vdso = getauxval(AT_SYSINFO_EHDR);
  CHECK(vdso != 0 && raw_return >= vdso && raw_return < vdso + 16384,
        "return address %#lx, vDSO at %#lx", (unsigned long)raw_return, (unsigned long)vdso);
  CHECK(syscall(SYS_rt_sigaction, SIGUSR2, &old, NULL, 8) == 0, "restore");
  printf("ok vdso_sigreturn\n");
}

static void death_by_signal(void) {
  pid_t pid = fork();
  if (pid == 0) {
    *(volatile int*)16 = 1;
    _exit(0);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
  CHECK(WIFSIGNALED(st) && (WTERMSIG(st) == SIGSEGV || WTERMSIG(st) == SIGBUS), "status %#x", st);
  printf("ok death_by_signal\n");
}

static void identity(void) {
  struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
  struct __user_cap_data_struct d[2];
  CHECK(getuid() == 0 && geteuid() == 0 && getgid() == 0, "starts as root");
  CHECK(capget(&h, d) == 0 && d[0].effective == 0xffffffff && d[1].effective == 0x1ff,
        "root caps %#x %#x", d[0].effective, d[1].effective);
  CHECK(prctl(PR_CAPBSET_READ, 40) == 1 && prctl(PR_CAPBSET_READ, 41) == -1, "bounding set");
  gid_t groups[] = {3003, 1065};
  CHECK(setgroups(2, groups) == 0 && getgroups(0, NULL) == 2, "groups");
  pid_t pid = fork();
  if (pid == 0) {
    // A child inherits the identity, then drops to an app uid.
    CHECK(getgroups(0, NULL) == 2, "inherited groups");
    CHECK(setresgid(10057, 10057, 10057) == 0, "setresgid");
    CHECK(setresuid(10057, 10057, 10057) == 0, "setresuid");
    uid_t r, e, s;
    CHECK(getresuid(&r, &e, &s) == 0 && r == 10057 && e == 10057 && s == 10057, "resuid");
    CHECK(capget(&h, d) == 0 && d[0].effective == 0 && d[0].permitted == 0, "caps dropped");
    CHECK(setuid(0) == -1 && errno == EPERM, "cannot regain root");
    CHECK(setgroups(0, NULL) == -1 && errno == EPERM, "setgroups needs CAP_SETGID");
    // exec keeps the ids.
    execve(self_path, (char*[]){"ids", NULL}, NULL);
    _exit(9);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child %#x", st);
  CHECK(getuid() == 0, "parent unchanged");
  struct utsname u;
  CHECK(uname(&u) == 0 && strcmp(u.sysname, "Linux") == 0 && strstr(u.release, "-android"),
        "uname %s", u.release);
  struct rlimit rl;
  CHECK(getrlimit(RLIMIT_NICE, &rl) == 0, "getrlimit");
  rl.rlim_cur = rl.rlim_max = 30;
  CHECK(setrlimit(RLIMIT_NICE, &rl) == 0 && getrlimit(RLIMIT_NICE, &rl) == 0 && rl.rlim_cur == 30,
        "setrlimit");
  CHECK(umask(022) >= 0 && umask(077) == 022, "umask");
  printf("ok identity\n");
}

// Started by tests/process.rs with --identity (uid 1000, gid 1001, groups
// 3003 1065, CAP_SETGID, CAP_SETUID, CAP_NET_ADMIN and CAP_NET_RAW,
// priority 10, RLIMIT_NICE 40),
// --inherit-env and fd 3 open.
static void identity_file(void) {
  struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
  struct __user_cap_data_struct d[2];
  gid_t groups[4];
  CHECK(getuid() == 1000 && geteuid() == 1000 && getgid() == 1001, "ids %d %d", getuid(), getgid());
  CHECK(getgroups(4, groups) == 2 && groups[0] == 3003 && groups[1] == 1065, "groups");
  CHECK(capget(&h, d) == 0 && d[0].effective == 0x30c0 && d[0].permitted == 0x30c0, "caps %#x",
        d[0].effective);
  CHECK(prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_IS_SET, 12, 0, 0) == 1, "ambient");
  struct rlimit rl;
  CHECK(getrlimit(RLIMIT_NICE, &rl) == 0 && rl.rlim_cur == 40 && rl.rlim_max == 40, "rlimit");
  CHECK(getpriority(PRIO_PROCESS, 0) == 10, "priority %d", getpriority(PRIO_PROCESS, 0));
  CHECK(getenv("ANDROID_SOCKET_test") && strcmp(getenv("ANDROID_SOCKET_test"), "3") == 0, "env");
  CHECK(fcntl(3, F_GETFD) == 0, "inherited fd 3 open without FD_CLOEXEC");

  int go[2], ready[2];
  CHECK(pipe(go) == 0 && pipe(ready) == 0, "pipes");
  pid_t pid = fork();
  if (pid == 0) {
    close(go[1]);  // so that a failed check in the parent ends the wait
    CHECK(setresuid(10057, 10057, 10057) == 0, "setresuid");
    write(ready[1], "r", 1);
    char c;
    read(go[0], &c, 1);
    _exit(0);
  }
  close(ready[1]);
  close(go[0]);
  char c, path[128], text[1024] = {0};
  CHECK(read(ready[0], &c, 1) == 1, "child ready");
  // The native fixture checks the private identity file before releasing
  // this barrier; guest-init exposes credentials through /proc, not that file.
  CHECK(write(3, &pid, sizeof(pid)) == sizeof(pid), "report child");
  CHECK(read(3, &c, 1) == 1, "identity file checked");
  snprintf(path, sizeof(path), "/proc/%d/status", pid);
  int fd = open(path, O_RDONLY);
  CHECK(fd >= 0, "%s", path);
  read(fd, text, sizeof(text) - 1);
  close(fd);
  CHECK(strstr(text, "\nUid:\t10057\t10057\t10057\t10057\n") &&
        strstr(text, "\nGroups:\t3003 1065 \n"), "status '%s'", text);
  // /proc holds the process table's processes (a pid namespace), not the
  // host's: the child and this process, not the test that started it.
  int listed_self = 0, listed_child = 0, listed_other = 0;
  DIR* proc = opendir("/proc");
  CHECK(proc != NULL, "opendir /proc");
  for (struct dirent* e; (e = readdir(proc));) {
    int p = atoi(e->d_name);
    if (p == getpid()) listed_self = 1;
    else if (p == pid) listed_child = 1;
    else if (p > 0) listed_other = 1;
  }
  closedir(proc);
  CHECK(listed_self && listed_child && !listed_other, "/proc lists %d %d %d", listed_self,
        listed_child, listed_other);
  // The host process that started this one is outside: its pid is 0, in
  // /proc/self/stat too.
  CHECK(getppid() == 0, "parent %d", getppid());
  int ppid = -1;
  FILE* stat = fopen("/proc/self/stat", "r");
  CHECK(stat && fscanf(stat, "%*d (%*[^)]) %*c %d", &ppid) == 1 && ppid == 0, "stat ppid %d", ppid);
  fclose(stat);
  snprintf(path, sizeof(path), "/proc/%d/stat", pid);
  CHECK(access(path, F_OK) == 0, "the child is in /proc");
  write(go[1], "g", 1);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st), "child");
  CHECK(access(path, F_OK) == -1 && errno == ENOENT, "entry removed at exit");
  // Without CAP_SYS_NICE, RLIMIT_NICE bounds how far the nice value drops
  // (SystemUI's wmshell thread takes -4 under init's limit of 40).
  CHECK(setpriority(PRIO_PROCESS, 0, -4) == 0 && getpriority(PRIO_PROCESS, 0) == -4, "nice -4");
  rl.rlim_cur = rl.rlim_max = 25;
  CHECK(setrlimit(RLIMIT_NICE, &rl) == 0, "lower RLIMIT_NICE");
  CHECK(setpriority(PRIO_PROCESS, 0, -10) == -1 && errno == EACCES, "nice -10 beyond the limit");
  CHECK(setpriority(PRIO_PROCESS, 0, -5) == 0, "nice -5 within it");
  printf("ok identity_file\n");
}

static volatile sig_atomic_t ticks;
static void on_tick(int sig) { (void)sig; ticks++; }

// A forked process, and one forked by it, takes signals that interrupt its
// own code, on its ordinary stack.
static void fork_signal_in_code(void) {
  pid_t pid = fork();
  if (pid == 0) {
    pid_t inner = fork();
    int st = 0;
    if (inner > 0 && (waitpid(inner, &st, 0) != inner || st != 0)) _exit(1);
    struct itimerval it = {.it_value = {.tv_usec = 1000}, .it_interval = {.tv_usec = 1000}};
    if (signal(SIGALRM, on_tick) == SIG_ERR || setitimer(ITIMER_REAL, &it, NULL) != 0) _exit(2);
    volatile uint64_t n = 0;
    while (ticks < 50) n++;
    _exit(0);
  }
  int st;
  CHECK(pid > 0 && waitpid(pid, &st, 0) == pid && st == 0, "status %#x", st);
  printf("ok fork_signal_in_code\n");
}

// A pid namespace (run with --identity, so the process table is the
// namespace): host process `host`, which leads its own process group, does
// not exist for the guest, and signals to groups or to every process reach
// the table's processes only.
static volatile sig_atomic_t init_usr1;
static void on_init_usr1(int sig) { (void)sig; init_usr1 = 1; }

// The init of a private namespace gets from inside it only the signals it
// handles (SIGNAL_UNKILLABLE): the others, SIGKILL and SIGSTOP among them,
// are dropped and kill() succeeds. So are its own timers' signals and those
// it queues itself.
static void ns_init_unkillable(void) {
  CHECK(signal(SIGUSR1, on_init_usr1) != SIG_ERR, "handler");
  pid_t init = getpid();
  pid_t sender = fork();
  if (sender == 0) {
    if (kill(init, SIGTERM) != 0) _exit(1);
    if (kill(init, SIGKILL) != 0) _exit(2);
    if (kill(init, SIGSTOP) != 0) _exit(3);
    if (kill(init, SIGUSR1) != 0) _exit(4);
    _exit(0);
  }
  int st;
  CHECK(waitpid(sender, &st, 0) == sender && WIFEXITED(st) && WEXITSTATUS(st) == 0,
        "signals to init: status %d", st);
  for (int i = 0; i < 100 && !init_usr1; i++) usleep(10000);
  CHECK(init_usr1, "init's handled signal delivered");

  struct itimerval it = {.it_value = {.tv_usec = 10000}};
  CHECK(setitimer(ITIMER_REAL, &it, NULL) == 0, "setitimer");
  timer_t timer;
  struct sigevent ev = {.sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGRTMIN + 1};
  CHECK(timer_create(CLOCK_MONOTONIC, &ev, &timer) == 0, "timer_create");
  struct itimerspec ts = {.it_value = {.tv_nsec = 10000000}};
  CHECK(timer_settime(timer, 0, &ts, NULL) == 0, "timer_settime");
  usleep(200000);
  CHECK(timer_delete(timer) == 0, "timer_delete");

  union sigval value = {0};
  CHECK(sigqueue(init, SIGUSR2, value) == 0, "rt_sigqueueinfo of an unhandled signal");
  CHECK(pthread_sigqueue(pthread_self(), SIGUSR2, value) == 0,
        "rt_tgsigqueueinfo of an unhandled signal");
  init_usr1 = 0;
  CHECK(sigqueue(init, SIGUSR1, value) == 0, "rt_sigqueueinfo of a handled signal");
  for (int i = 0; i < 100 && !init_usr1; i++) usleep(10000);
  CHECK(init_usr1, "init's queued handled signal delivered");
  init_usr1 = 0;
  CHECK(pthread_sigqueue(pthread_self(), SIGUSR1, value) == 0,
        "rt_tgsigqueueinfo of a handled signal");
  for (int i = 0; i < 100 && !init_usr1; i++) usleep(10000);
  CHECK(init_usr1, "init's thread-queued handled signal delivered");
  printf("ok ns_init_unkillable\n");
}

static void pid_namespace(pid_t host) {
  char path[64];
#define GONE(call) CHECK((call) == -1 && errno == ESRCH, "%s", #call)
  GONE(kill(host, 0));
  GONE(kill(host, SIGKILL));
  GONE(kill(-host, SIGKILL));
  GONE(syscall(SYS_tkill, host, SIGKILL));
  GONE(syscall(SYS_tgkill, host, host, SIGKILL));
  siginfo_t si = {.si_signo = SIGKILL, .si_code = SI_QUEUE};
  GONE(syscall(SYS_rt_sigqueueinfo, host, SIGKILL, &si));
  GONE(pidfd_open(host, 0));
  struct sched_param sp = {0};
  cpu_set_t set;
  GONE(sched_getscheduler(host));
  GONE(sched_setscheduler(host, SCHED_OTHER, &sp));
  GONE(sched_getparam(host, &sp));
  GONE(sched_setparam(host, &sp));
  GONE(sched_getaffinity(host, sizeof(set), &set));
  GONE(sched_setaffinity(host, sizeof(set), &set));
  errno = 0;
  GONE(getpriority(PRIO_PROCESS, host));
  GONE(setpriority(PRIO_PROCESS, host, 19));
  GONE(getpriority(PRIO_PGRP, host));
  GONE(setpriority(PRIO_PGRP, host, 19));
  struct rlimit rl;
  GONE(prlimit(host, RLIMIT_NOFILE, NULL, &rl));
  GONE(getpgid(host));
  GONE(getsid(host));
  GONE(setpgid(host, host));
  char buf[8];
  struct iovec local = {buf, sizeof(buf)}, remote = {buf, sizeof(buf)};
  GONE(process_vm_readv(host, &local, 1, &remote, 1, 0));
  struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, host};
  struct __user_cap_data_struct d[2];
  GONE(capget(&h, d));
  snprintf(path, sizeof(path), "/proc/%d/stat", host);
  CHECK(access(path, F_OK) == -1 && errno == ENOENT, "%s", path);
  // The host process that started this one is its parent, and its group
  // and session come from outside too, whether or not their leader still
  // runs.
  CHECK(getppid() == 0, "outside parent %d", getppid());
  CHECK(getpgid(0) == 0 && getsid(0) == 0, "outside group %d session %d", getpgid(0), getsid(0));
  // Alone in the namespace, kill(-1) has no target (Linux skips the caller)
  // and PRIO_USER names this process only.
  GONE(kill(-1, 0));
  CHECK(setpriority(PRIO_USER, 0, 5) == 0 && getpriority(PRIO_USER, 0) == 5, "PRIO_USER");
  CHECK(getpriority(PRIO_USER, getuid() + 1) == -1 && errno == ESRCH, "another uid");
  CHECK(kill(0, 0) == 0, "own group");
  struct sysinfo sys;
  CHECK(sysinfo(&sys) == 0 && sys.procs == 1, "procs %d alone", sys.procs);

  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t child = fork();
  if (child == 0) {
    setpgid(0, 0);
    write(ready[1], "r", 1);
    for (;;) pause();
  }
  // Right after fork, before the child ran: in the namespace.
  CHECK(kill(child, 0) == 0 && getpgid(child) >= 0, "child");
  char c;
  CHECK(read(ready[0], &c, 1) == 1, "child ready");
  CHECK(getpgid(child) == child && getsid(child) == 0, "child group %d", getpgid(child));
  CHECK(sysinfo(&sys) == 0 && sys.procs == 2, "procs %d with the child", sys.procs);
  int fd = pidfd_open(child, 0);
  CHECK(fd >= 0 && pidfd_send_signal(fd, 0) == 0, "pidfd");
  CHECK(kill(-child, 0) == 0 && kill(-1, 0) == 0, "child group and kill(-1)");
  CHECK(kill(-1, SIGKILL) == 0, "kill(-1) reaches the child");
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "child killed");
  close(fd);

#undef GONE
  printf("ok pid_namespace\n");
}

// A child that takes real, effective and saved uid `r`, `e`, `s` (and the
// same gids), starts a session if asked, reports on `ready` and waits.
static pid_t idle_as(uid_t r, uid_t e, uid_t s, int session, const int ready[2]) {
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    if (session) setsid();
    if (setresgid(r, e, s) != 0 || setresuid(r, e, s) != 0) _exit(9);
    write(ready[1], "r", 1);
    for (;;) pause();
  }
  char c;
  CHECK(read(ready[0], &c, 1) == 1, "child %d ready", pid);
  return pid;
}

// A child that becomes uid `uid` keeping capabilities `caps` (bits of the
// first word), runs `fn` and exits with its failures.
static void run_as(uid_t uid, uint32_t caps, void (*fn)(void)) {
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct d[2] = {{caps, caps, 0}, {0, 0, 0}};
    CHECK(prctl(PR_SET_KEEPCAPS, 1) == 0, "keepcaps");
    CHECK(setresgid(uid, uid, uid) == 0 && setresuid(uid, uid, uid) == 0, "uid %d", uid);
    CHECK(capset(&h, d) == 0, "capset %#x", caps);
    fn();
    _exit(0);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "uid %d: %#x", uid,
        st);
}

// Processes of the permission checks: system uid 1000; an app (10060)
// whose saved uid is 10050; an app 10051 in a session of its own.
static pid_t perm_system, perm_saved, perm_other;

#define DENIED(call) CHECK((call) == -1 && errno == EPERM, "%s", #call)

// An app (uid 10050, no capabilities) against the others.
static void app_permissions(void) {
  struct sched_param sp = {0};
  cpu_set_t set;
  CPU_ZERO(&set);
  CPU_SET(0, &set);
  DENIED(kill(perm_system, 0));
  DENIED(kill(perm_system, SIGKILL));
  DENIED(kill(getppid(), SIGTERM));
  DENIED(syscall(SYS_tgkill, perm_system, perm_system, SIGKILL));
  int fd = pidfd_open(perm_system, 0);
  CHECK(fd >= 0, "pidfd_open needs no permission");
  DENIED(pidfd_send_signal(fd, SIGKILL));
  close(fd);
  DENIED(setpriority(PRIO_PROCESS, perm_system, 19));
  DENIED(sched_setscheduler(perm_system, SCHED_OTHER, &sp));
  DENIED(sched_setparam(perm_system, &sp));
  DENIED(sched_setaffinity(perm_system, sizeof(set), &set));
  CHECK(getpriority(PRIO_PROCESS, perm_system) >= -20 && sched_getscheduler(perm_system) >= 0,
        "reading is allowed");
  // SIGCONT within the session, not outside it.
  CHECK(kill(perm_system, SIGCONT) == 0, "SIGCONT in the session");
  DENIED(kill(perm_other, SIGCONT));
  // The target's saved uid is ours: enough to signal it, but prlimit
  // needs every uid and gid to match.
  CHECK(kill(perm_saved, 0) == 0, "saved uid");
  struct rlimit rl;
  DENIED(prlimit(perm_saved, RLIMIT_NOFILE, NULL, &rl));
  DENIED(prlimit(perm_system, RLIMIT_NOFILE, NULL, &rl));
  // kill(-1) ignores the processes it may not signal.
  CHECK(kill(-1, SIGKILL) == 0, "kill(-1)");
  CHECK(kill(perm_system, 0) == -1 && errno == EPERM, "system survives");
  // Its own processes: signal and renice, but not below their RLIMIT_NICE.
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t own = fork();
  if (own == 0) {
    struct rlimit rl = {20, 20};
    setrlimit(RLIMIT_NICE, &rl);
    write(ready[1], "r", 1);
    for (;;) pause();
  }
  char c;
  CHECK(read(ready[0], &c, 1) == 1, "own ready");
  CHECK(prlimit(own, RLIMIT_NICE, NULL, &rl) == 0 && rl.rlim_cur == 20 && rl.rlim_max == 20,
        "own process's limit %lu", (unsigned long)rl.rlim_cur);
  CHECK(prlimit(own, RLIMIT_NOFILE, NULL, &rl) == 0 && rl.rlim_cur > 0, "an inherited limit");
  CHECK(syscall(SYS_prlimit64, own, 99, NULL, &rl) == -1 && errno == EINVAL, "bad resource");
  CHECK(setpriority(PRIO_PROCESS, own, 5) == 0 && getpriority(PRIO_PROCESS, own) == 5,
        "renice own");
  CHECK(setpriority(PRIO_PROCESS, own, 0) == 0 && getpriority(PRIO_PROCESS, own) == 0,
        "target RLIMIT_NICE allows a raise");
  CHECK(setpriority(PRIO_PROCESS, own, 5) == 0, "renice own again");
  CHECK(setpriority(PRIO_PROCESS, own, -1) == -1 && errno == EACCES, "below RLIMIT_NICE");
  CHECK(sched_setscheduler(own, SCHED_BATCH, &sp) == 0, "own scheduling");
  // It sets its own processes' limits, but raises no hard limit.
  struct rlimit lower = {10, 15};
  CHECK(prlimit(own, RLIMIT_NICE, &lower, &rl) == 0 && rl.rlim_cur == 20 && rl.rlim_max == 20,
        "set own process's limit, old %lu", (unsigned long)rl.rlim_cur);
  CHECK(prlimit(own, RLIMIT_NICE, NULL, &rl) == 0 && rl.rlim_cur == 10 && rl.rlim_max == 15,
        "own process's new limit %lu", (unsigned long)rl.rlim_cur);
  struct rlimit raise = {15, 16}, inverted = {12, 11};
  DENIED(prlimit(own, RLIMIT_NICE, &raise, NULL));
  CHECK(prlimit(own, RLIMIT_NICE, &inverted, NULL) == -1 && errno == EINVAL, "soft above hard");
  CHECK(setpriority(PRIO_PROCESS, own, 4) == -1 && errno == EACCES, "below the new RLIMIT_NICE");
  CHECK(kill(own, SIGKILL) == 0 && waitpid(own, NULL, 0) == own, "kill own");
}

// uid 1000 with CAP_KILL and CAP_SYS_NICE, as zygote leaves system_server.
static void system_permissions(void) {
  struct sched_param sp = {0};
  CHECK(kill(perm_system, 0) == 0, "same uid");
  CHECK(setpriority(PRIO_PROCESS, perm_other, 10) == 0, "CAP_SYS_NICE renices an app");
  CHECK(setpriority(PRIO_PROCESS, perm_other, -19) == 0 &&
        getpriority(PRIO_PROCESS, perm_other) == -19, "CAP_SYS_NICE raises another uid");
  CHECK(sched_setscheduler(perm_other, SCHED_BATCH, &sp) == 0, "and schedules it");
  CHECK(kill(perm_other, 0) == 0 && kill(getppid(), 0) == 0, "CAP_KILL");
  struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
  struct __user_cap_data_struct d[2] = {{1 << CAP_SYS_NICE, 1 << CAP_SYS_NICE, 0}, {0, 0, 0}};
  CHECK(capset(&h, d) == 0, "drop CAP_KILL");
  DENIED(kill(perm_other, 0));
  struct rlimit rl;
  DENIED(prlimit(perm_other, RLIMIT_NOFILE, NULL, &rl));
  CHECK(kill(perm_system, SIGKILL) == 0, "same uid");
}

static void permissions(void) {
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  perm_system = idle_as(1000, 1000, 1000, 0, ready);
  perm_saved = idle_as(10060, 10060, 10050, 0, ready);
  perm_other = idle_as(10051, 10051, 10051, 1, ready);
  run_as(10050, 0, app_permissions);
  run_as(1000, 1 << CAP_KILL | 1 << CAP_SYS_NICE, system_permissions);
  struct rlimit rl;
  CHECK(prlimit(perm_other, RLIMIT_NOFILE, NULL, &rl) == 0, "CAP_SYS_RESOURCE reads any limit");
  int st;
  CHECK(waitpid(perm_system, &st, 0) == perm_system && WIFSIGNALED(st), "system killed");
  CHECK(kill(perm_saved, SIGKILL) == 0 && kill(perm_other, SIGKILL) == 0, "root kills");
  CHECK(waitpid(perm_saved, NULL, 0) == perm_saved && waitpid(perm_other, NULL, 0) == perm_other,
        "reaped");
  printf("ok permissions\n");
}
#undef DENIED

static char* slurp(const char* path) {
  static char buf[4096];
  int fd = open(path, O_RDONLY);
  if (fd < 0) return NULL;
  ssize_t n = read(fd, buf, sizeof(buf) - 1);
  close(fd);
  buf[n < 0 ? 0 : n] = 0;
  return buf;
}

static volatile pid_t chld_pid;
static volatile uid_t chld_uid;

static void on_chld(int sig, siginfo_t* si, void* uc) {
  (void)sig;
  (void)uc;
  chld_pid = si->si_pid;
  chld_uid = si->si_uid;
}

// Another process's credentials as the kernel reports them: /proc/<pid>
// belongs to its effective ids, its status has its ids and capabilities,
// and SIGCHLD and waitid carry its pid and uid (a uid 10057 child).
static void peer_ids(void) {
  struct sigaction sa = {.sa_sigaction = on_chld, .sa_flags = SA_SIGINFO | SA_RESTART};
  sigaction(SIGCHLD, &sa, NULL);
  int ready[2], go[2];
  CHECK(pipe(ready) == 0 && pipe(go) == 0, "pipes");
  pid_t child = fork();
  if (child == 0) {
    close(go[1]);
    if (setresgid(10057, 10057, 10057) != 0 || setresuid(10057, 10057, 10057) != 0) _exit(9);
    write(ready[1], "r", 1);
    char c;
    read(go[0], &c, 1);
    _exit(0);
  }
  close(go[0]);
  char c, path[64], *text;
  CHECK(read(ready[0], &c, 1) == 1, "child ready");
  struct stat st;
  snprintf(path, sizeof(path), "/proc/%d", child);
  CHECK(stat(path, &st) == 0 && st.st_uid == 10057 && st.st_gid == 10057, "owner %d", st.st_uid);
  snprintf(path, sizeof(path), "/proc/%d/status", child);
  CHECK((text = slurp(path)) && strstr(text, "\nUid:\t10057\t10057\t10057\t10057\n") &&
            strstr(text, "\nCapEff:\t0000000000000000\n"),
        "status '%s'", text);
  CHECK((text = slurp("/proc/self/status")) && strstr(text, "\nCapEff:\t000001ffffffffff\n"),
        "own status '%s'", text);
  write(go[1], "x", 1);
  siginfo_t si = {0};
  CHECK(waitid(P_PID, child, &si, WEXITED) == 0 && si.si_pid == child && si.si_uid == 10057,
        "waitid pid %d uid %d", si.si_pid, si.si_uid);
  for (int i = 0; i < 1000 && !chld_pid; i++) usleep(1000);
  CHECK(chld_pid == child && chld_uid == 10057, "SIGCHLD pid %d uid %d", chld_pid, chld_uid);
  signal(SIGCHLD, SIG_DFL);
  printf("ok peer_ids\n");
}

// Signals to another process's thread, and real-time signals (Darwin has
// none) to another process: tgkill reaches the named thread only, and
// queued signals keep their code and value (signal(7), tgkill(2),
// rt_sigqueueinfo(2)).
static volatile pid_t peer_handled_tid;
static volatile int peer_handled_code;
static void on_peer_signal(int sig, siginfo_t* si, void* uc) {
  (void)sig;
  (void)uc;
  peer_handled_code = si->si_code;
  peer_handled_tid = gettid();
}
static int peer_out;
static void* peer_worker(void* arg) {
  (void)arg;
  sigset_t rt1;
  sigemptyset(&rt1);
  sigaddset(&rt1, SIGRTMIN + 1);
  pthread_sigmask(SIG_UNBLOCK, &rt1, NULL);
  pid_t tid = gettid();
  write(peer_out, &tid, sizeof(tid));
  for (int i = 0; i < 5000 && !peer_handled_tid; i++) usleep(1000);
  int r[2] = {peer_handled_tid, peer_handled_code};
  write(peer_out, r, sizeof(r));
  // A process-directed queued signal, then one directed at this thread.
  sigset_t queued;
  sigemptyset(&queued);
  sigaddset(&queued, SIGRTMIN + 2);
  sigaddset(&queued, SIGRTMIN + 3);
  for (int k = 0; k < 2; k++) {
    siginfo_t si = {0};
    struct timespec ts = {5, 0};
    int got = sigtimedwait(&queued, &si, &ts);
    int q[4] = {got, si.si_code, si.si_value.sival_int, si.si_pid};
    write(peer_out, q, sizeof(q));
  }
  return NULL;
}
static void peer_thread_signals(void) {
  int out[2];
  CHECK(pipe(out) == 0, "pipe");
  pid_t me = getpid();
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    peer_out = out[1];
    struct sigaction sa = {.sa_sigaction = on_peer_signal, .sa_flags = SA_SIGINFO};
    sigaction(SIGRTMIN + 1, &sa, NULL);
    sigset_t all;
    sigemptyset(&all);
    sigaddset(&all, SIGRTMIN + 1);
    sigaddset(&all, SIGRTMIN + 2);
    sigaddset(&all, SIGRTMIN + 3);
    pthread_sigmask(SIG_BLOCK, &all, NULL);
    pthread_t t;
    if (pthread_create(&t, NULL, peer_worker, NULL) != 0) _exit(9);
    pthread_join(t, NULL);
    _exit(0);
  }
  close(out[1]);
  pid_t tid;
  CHECK(read(out[0], &tid, sizeof(tid)) == sizeof(tid) && tid != child, "worker tid %d", tid);
  CHECK(syscall(SYS_tgkill, child, tid, SIGRTMIN + 1) == 0, "tgkill");
  int r[2];
  CHECK(read(out[0], r, sizeof(r)) == sizeof(r), "handled");
  CHECK(r[0] == tid && r[1] == SI_TKILL, "handled on %d code %d, sent to %d", r[0], r[1], tid);
  siginfo_t si = {0};
  si.si_code = SI_QUEUE;
  si.si_pid = me;
  si.si_uid = getuid();
  si.si_value.sival_int = 77;
  CHECK(syscall(SYS_rt_sigqueueinfo, child, SIGRTMIN + 2, &si) == 0, "rt_sigqueueinfo");
  int q[4];
  CHECK(read(out[0], q, sizeof(q)) == sizeof(q), "queued");
  CHECK(q[0] == SIGRTMIN + 2 && q[1] == SI_QUEUE && q[2] == 77 && q[3] == me,
        "got %d code %d value %d pid %d", q[0], q[1], q[2], q[3]);
  // A kernel code claimed towards another process is refused.
  si.si_code = SI_KERNEL;
  CHECK(syscall(SYS_rt_sigqueueinfo, child, SIGRTMIN + 2, &si) == -1 && errno == EPERM,
        "SI_KERNEL claim");
  si.si_code = SI_QUEUE;
  si.si_value.sival_int = 78;
  CHECK(syscall(SYS_rt_tgsigqueueinfo, child, tid, SIGRTMIN + 3, &si) == 0, "rt_tgsigqueueinfo");
  CHECK(read(out[0], q, sizeof(q)) == sizeof(q), "thread queued");
  CHECK(q[0] == SIGRTMIN + 3 && q[1] == SI_QUEUE && q[2] == 78 && q[3] == me,
        "got %d code %d value %d pid %d", q[0], q[1], q[2], q[3]);
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
        "child status %x", status);
  close(out[0]);
  printf("ok peer_thread_signals\n");
}

// A real-time signal, which Darwin cannot carry, with its default action
// kills the peer it is sent to, and kill(2) reports success (signal(7)):
// the peer's agent replies before the process ends.
static void peer_fatal_rt(void) {
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    close(ready[0]);
    write(ready[1], "r", 1);
    for (;;) pause();
  }
  close(ready[1]);
  char c;
  CHECK(read(ready[0], &c, 1) == 1, "ready");
  close(ready[0]);
  CHECK(kill(child, SIGRTMIN + 4) == 0, "kill: errno %d", errno);
  int st;
  CHECK(waitpid(child, &st, 0) == child, "waitpid: errno %d", errno);
  CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGRTMIN + 4, "status %#x", st);
  printf("ok peer_fatal_rt\n");
}

// SIGSTOP and SIGKILL sent to a peer's thread stop or end the whole peer,
// and tgkill(2) returns 0 to the sender for both: the peer's agent replies
// before the peer stops or ends.
static int stop_kill_out = -1;
static void* stop_kill_worker(void* arg) {
  (void)arg;
  pid_t tid = gettid();
  write(stop_kill_out, &tid, sizeof(tid));
  for (;;) pause();
  return NULL;
}
static void peer_thread_stop_kill(void) {
  int out[2];
  CHECK(pipe(out) == 0, "pipe");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    close(out[0]);
    stop_kill_out = out[1];
    pthread_t t;
    if (pthread_create(&t, NULL, stop_kill_worker, NULL) != 0) _exit(9);
    for (;;) pause();
  }
  close(out[1]);
  pid_t tid;
  CHECK(read(out[0], &tid, sizeof(tid)) == sizeof(tid) && tid != child, "worker tid %d", tid);
  close(out[0]);
  CHECK(syscall(SYS_tgkill, child, tid, SIGSTOP) == 0, "tgkill SIGSTOP: errno %d", errno);
  CHECK(kill(child, SIGCONT) == 0, "SIGCONT: errno %d", errno);
  CHECK(syscall(SYS_tgkill, child, tid, SIGKILL) == 0, "tgkill SIGKILL: errno %d", errno);
  int st;
  CHECK(waitpid(child, &st, 0) == child, "waitpid: errno %d", errno);
  CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "status %#x", st);
  printf("ok peer_thread_stop_kill\n");
}

// A signal to a child that exited and is not yet reaped succeeds, as
// kill(2) of a zombie does, also for one only its agent could carry.
static void peer_zombie_signal(void) {
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) _exit(7);
  siginfo_t si = {0};
  CHECK(waitid(P_PID, child, &si, WEXITED | WNOWAIT) == 0, "waitid: errno %d", errno);
  CHECK(kill(child, SIGRTMIN + 4) == 0, "kill zombie: errno %d", errno);
  int st;
  CHECK(waitpid(child, &st, 0) == child && WIFEXITED(st) && WEXITSTATUS(st) == 7,
        "status %#x", st);
  CHECK(kill(child, SIGRTMIN + 4) == -1 && errno == ESRCH, "kill reaped: errno %d", errno);
  printf("ok peer_zombie_signal\n");
}

// A child that kills itself with `sig`, or exits with `code` when `sig` is
// 0, as its parent's SIGCHLD, waitid and waitpid report it (wait(2)): a
// signal Darwin cannot carry too, and an exit of 128 + a signal stays an
// exit.
static void child_end(int sig, int code) {
  sigset_t set, old;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  CHECK(sigprocmask(SIG_BLOCK, &set, &old) == 0, "block SIGCHLD");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    if (sig == 0) _exit(code);
    sigprocmask(SIG_SETMASK, &old, NULL);
    signal(sig, SIG_DFL);
    kill(getpid(), sig);
    for (;;) pause();
  }
  int want_code = sig ? CLD_KILLED : CLD_EXITED, want_status = sig ? sig : code;
  siginfo_t si = {0};
  struct timespec timeout = {.tv_sec = 10};
  CHECK(sigtimedwait(&set, &si, &timeout) == SIGCHLD, "sig %d: SIGCHLD", sig);
  CHECK(si.si_pid == child && si.si_code == want_code && si.si_status == want_status,
        "sig %d code %d: SIGCHLD code %d status %d", sig, code, si.si_code, si.si_status);
  memset(&si, 0, sizeof(si));
  CHECK(waitid(P_PID, child, &si, WEXITED | WNOWAIT) == 0, "sig %d: waitid", sig);
  CHECK(si.si_signo == SIGCHLD && si.si_pid == child && si.si_code == want_code &&
            si.si_status == want_status,
        "sig %d code %d: waitid code %d status %d", sig, code, si.si_code, si.si_status);
  int st;
  CHECK(waitpid(child, &st, 0) == child, "sig %d: waitpid", sig);
  if (sig)
    CHECK(WIFSIGNALED(st) && WTERMSIG(st) == sig && !WCOREDUMP(st), "sig %d: status %#x", sig, st);
  else
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == code, "exit %d: status %#x", code, st);
  CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0, "restore mask");
}

// SIGCHLD reports the child as it exited even when the parent reaps it
// before taking the signal: its pid, uid and the signal it died of.
static void sigchld_after_reap(void) {
  sigset_t set, old;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  CHECK(sigprocmask(SIG_BLOCK, &set, &old) == 0, "block SIGCHLD");
  for (int round = 0; round < 50; round++) {
    int sig = round % 2 ? SIGRTMIN + 4 : SIGUSR1;
    pid_t child = fork();
    CHECK(child >= 0, "fork");
    if (child == 0) {
      if (setresuid(10057, 10057, 10057) != 0) _exit(9);
      sigprocmask(SIG_SETMASK, &old, NULL);
      kill(getpid(), sig);
      for (;;) pause();
    }
    int st;
    CHECK(waitpid(child, &st, 0) == child && WIFSIGNALED(st) && WTERMSIG(st) == sig,
          "round %d: status %#x", round, st);
    siginfo_t si = {0};
    struct timespec timeout = {.tv_sec = 10};
    CHECK(sigtimedwait(&set, &si, &timeout) == SIGCHLD, "round %d: SIGCHLD", round);
    CHECK(si.si_pid == child && si.si_uid == 10057 && si.si_code == CLD_KILLED &&
              si.si_status == sig,
          "round %d: pid %d/%d uid %d code %d status %d", round, si.si_pid, child, si.si_uid,
          si.si_code, si.si_status);
  }
  CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0, "restore mask");
  printf("ok sigchld_after_reap\n");
}

static void wait_signal_status(void) {
  // Carried by Darwin under another number; real-time, SIGSTKFLT and
  // SIGPWR, which it cannot carry; exits of 128 + such a signal.
  int sigs[] = {SIGUSR1, SIGRTMIN, SIGRTMIN + 4, SIGRTMAX, SIGSTKFLT, SIGPWR};
  for (size_t i = 0; i < sizeof(sigs) / sizeof(sigs[0]); i++) child_end(sigs[i], 0);
  int codes[] = {128 + SIGRTMIN + 4, 128 + SIGSTKFLT, 128 + SIGPWR, 128 + SIGUSR1};
  for (size_t i = 0; i < sizeof(codes) / sizeof(codes[0]); i++) child_end(0, codes[i]);
  printf("ok wait_signal_status\n");
}

// A process rewrites its entry in place on every credential change: a
// reader never sees one half done. The child flips between one group and
// many while this process reads its status.
static void entry_rewrites(void) {
  enum { MANY = 200 };
  static gid_t many[MANY];
  for (int i = 0; i < MANY; i++) many[i] = 20000 + i;
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t child = fork();
  if (child == 0) {
    gid_t one = 3003;
    if (setgroups(1, &one) != 0) _exit(9);
    write(ready[1], "r", 1);
    for (;;)
      if (setgroups(MANY, many) != 0 || setgroups(1, &one) != 0) _exit(9);
  }
  char c, path[64], *text;
  CHECK(read(ready[0], &c, 1) == 1, "child ready");
  snprintf(path, sizeof(path), "/proc/%d/status", child);
  int seen[2] = {0, 0};
  for (int i = 0; i < 2000; i++) {
    CHECK((text = slurp(path)), "status");
    char* g = strstr(text, "\nGroups:\t");
    CHECK(g && strstr(text, "\nCapBnd:\t000001ffffffffff\n"), "status '%s'", text);
    g += strlen("\nGroups:\t");
    if (strncmp(g, "3003 \n", 6) == 0) {
      seen[0]++;
    } else {
      for (int k = 0; k < MANY; k++) {
        char want[16];
        int n = snprintf(want, sizeof(want), "%d ", 20000 + k);
        CHECK(strncmp(g, want, n) == 0, "groups '%.80s' at %d", g, k);
        g += n;
      }
      CHECK(*g == '\n', "groups end '%.20s'", g);
      seen[1]++;
    }
  }
  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  printf("entry_rewrites read %d with one group, %d with many\n", seen[0], seen[1]);
  printf("ok entry_rewrites\n");
}

// Without a process table, linux-run is the init of a private pid
// namespace: this prints its pid and a child's and exits, and the child
// dies with it (tests/process.rs).
/* The argument area, which a program may rewrite (zygote names its
 * children so). */
static char* arg_area;
static size_t arg_len;

static int named_thread_pipe = -1;
static void* named_thread(void* arg) {
  (void)arg;
  prctl(PR_SET_NAME, "RenderThread");
  struct timespec t0, t;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t0);
  do clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
  while ((t.tv_sec - t0.tv_sec) * 1000000000L + t.tv_nsec - t0.tv_nsec < 50000000L);
  pid_t tid = gettid();
  write(named_thread_pipe, &tid, sizeof(tid));
  for (;;) pause();
  return NULL;
}

/* proc(5) of another process: its command line as its memory holds it,
 * its comm, and its threads under /proc/<pid>/task and /proc/<tid>. */
static void other_procs(void) {
  // Preserve observations even if a later CHECK or the layer exits (#1913).
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    close(p[0]);
    memset(arg_area, 0, arg_len);
    strlcpy(arg_area, "com.example.app", arg_len);
    prctl(PR_SET_NAME, "com.example.app");
    named_thread_pipe = p[1];
    pthread_t t;
    pthread_create(&t, NULL, named_thread, NULL);
    for (;;) pause();
  }
  close(p[1]);
  pid_t tid = 0;
  CHECK(read(p[0], &tid, sizeof(tid)) == sizeof(tid) && tid != pid, "tid %d", tid);
  dprintf(STDOUT_FILENO, "other_procs parent=%d child=%d tid=%d\n", getpid(), pid, tid);
  char path[96], cmd[4096];
  snprintf(path, sizeof(path), "/proc/%d/cmdline", pid);
  int fd = open(path, O_RDONLY);
  int n = read(fd, cmd, sizeof(cmd));
  close(fd);
  dprintf(STDOUT_FILENO, "%s bytes=%d expected=%zu '%.*s'\n", path, n, arg_len, n > 0 ? n : 0, cmd);
  CHECK(n == (int)arg_len && strcmp(cmd, "com.example.app") == 0, "cmdline %d '%.*s'", n, n > 0 ? n : 0, cmd);
  for (int i = 16; i < n; i++) CHECK(cmd[i] == 0, "cmdline byte %d", i);
  snprintf(path, sizeof(path), "/proc/%d/comm", pid);
  char* c = slurp(path);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
  CHECK(c && strcmp(c, "com.example.app\n") == 0, "comm '%s'", c ? c : "");

  snprintf(path, sizeof(path), "/proc/%d/task", pid);
  DIR* d = opendir(path);
  CHECK(d != NULL, "opendir %s", path);
  int seen_main = 0, seen_tid = 0, others = 0;
  for (struct dirent* e; (e = readdir(d));) {
    if (e->d_name[0] == '.') continue;
    dprintf(STDOUT_FILENO, "%s entry=%s\n", path, e->d_name);
    int t = atoi(e->d_name);
    if (t == pid) seen_main++;
    else if (t == tid) seen_tid++;
    else others++;
  }
  closedir(d);
  CHECK(seen_main == 1 && seen_tid == 1 && others == 0, "task %d %d %d", seen_main, seen_tid, others);
  snprintf(path, sizeof(path), "/proc/%d/task/%d/comm", pid, tid);
  c = slurp(path);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
  CHECK(c && strcmp(c, "RenderThread\n") == 0, "thread comm '%s'", c ? c : "");
  snprintf(path, sizeof(path), "/proc/%d/task/%d/stat", pid, tid);
  c = slurp(path);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
  char want[64];
  int wn = snprintf(want, sizeof(want), "%d (RenderThread) S ", tid);
  CHECK(c && strncmp(c, want, wn) == 0, "thread stat '%s'", c ? c : "");
  /* It sleeps; utime and stime are fields 14 and 15, and it ran 50 ms. */
  char* f = strchr(c, ')') + 2;
  for (int i = 3; i < 14; i++) f = strchr(f, ' ') + 1;
  long utime = strtol(f, &f, 10), stime = strtol(f, NULL, 10);
  CHECK(utime + stime >= 3, "thread ticks %ld %ld", utime, stime);
  snprintf(path, sizeof(path), "/proc/%d/task/%d/status", pid, tid);
  c = slurp(path);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
  snprintf(want, sizeof(want), "\nPid:\t%d\n", tid);
  CHECK(c && strncmp(c, "Name:\tRenderThread\n", 19) == 0 && strstr(c, want), "status '%s'", c ? c : "");
  snprintf(path, sizeof(path), "/proc/%d/stat", tid);
  c = slurp(path);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
  wn = snprintf(want, sizeof(want), "%d (RenderThread) S ", tid);
  CHECK(c && strncmp(c, want, wn) == 0, "/proc/<tid>/stat '%s'", c ? c : "");
  snprintf(path, sizeof(path), "/proc/%d/task/%d", pid, tid + 1);
  CHECK(access(path, F_OK) != 0 && errno == ENOENT, "a tid that is not there");

  d = opendir("/proc");
  CHECK(d != NULL, "opendir /proc");
  int listed = 0;
  for (struct dirent* e; (e = readdir(d));) {
    if (e->d_name[0] != '.') dprintf(STDOUT_FILENO, "/proc entry=%s\n", e->d_name);
    listed += atoi(e->d_name) == tid;
  }
  closedir(d);
  CHECK(listed == 0, "/proc lists only thread-group leaders");

  kill(pid, SIGKILL);
  int st;
  CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
  snprintf(path, sizeof(path), "/proc/%d/task", pid);
  CHECK(access(path, F_OK) != 0, "a reaped process's tasks");
  close(p[0]);
  printf("ok other_procs\n");
}

static void ns_init_exit(void) {
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    close(1);
    close(2);
    for (;;) pause();
  }
  printf("pids %d %d\n", getpid(), child);
}

// pid_namespaces(7): even SIGKILL from the parent namespace ends init's
// descendants, including one in a different session, and tears down its state.
static void ns_init_wait(void) {
  int ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    close(1);
    close(2);
    CHECK(setsid() == getpid(), "setsid");
    CHECK(write(ready[1], "r", 1) == 1, "ready");
    for (;;) pause();
  }
  char c;
  CHECK(read(ready[0], &c, 1) == 1, "child ready");
  // The native namespace watcher must not be a waitable guest child.
  int status;
  CHECK(waitpid(-1, &status, WNOHANG) == 0, "only the running child is waitable");
  printf("pids %d %d\n", getpid(), child);
  fflush(stdout);
  for (;;) pause();
}

static double now_us(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1e6 + ts.tv_nsec / 1e3;
}

static int cmp(const void* a, const void* b) {
  double x = *(const double*)a, y = *(const double*)b;
  return x < y ? -1 : x > y;
}

// A peer closing its notification stream only invalidates that subscription.
// It must neither report an event nor restart the guest's timeout.
static void fork_epoll_peer_exit(void) {
  int ep = epoll_create1(0), sync[2], ack[2];
  CHECK(ep >= 0 && !pipe(sync) && !pipe(ack), "sync");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  struct epoll_event e = {.events = EPOLLIN, .data.u64 = 86};
  char byte;
  if (!child) {
    close(sync[0]);
    close(ack[1]);
    int a[2];
    CHECK(!pipe(a) && !epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "private add");
    CHECK(write(sync[1], "r", 1) == 1 && read(ack[0], &byte, 1) == 1, "armed");
    usleep(30000);
    _exit(0);
  }
  close(sync[1]);
  close(ack[0]);
  CHECK(read(sync[0], &byte, 1) == 1, "registered");
  for (int i = 0; i < 4; ++i)
    CHECK(!epoll_wait(ep, &e, 1, 3), "cancel remote wait");
  CHECK(write(ack[1], "g", 1) == 1, "exit");
  double start = now_us();
  CHECK(!epoll_wait(ep, &e, 1, 100), "peer exit while waiting");
  CHECK(now_us() - start >= 95000, "early timeout");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "peer exit");
  puts("ok fork_epoll_peer_exit");
}

// The target exists only in the writer. Timestamp each write after the
// waiter has gone idle, then measure through epoll_wait returning.
static void bench_epoll_remote(void) {
  enum { N = 40 };
  int ep = epoll_create1(0), sync[2], ack[2], a[2];
  CHECK(ep >= 0 && !pipe(sync) && !pipe(ack), "sync");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 85};
  char byte;
  if (!child) {
    close(sync[1]);
    close(ack[0]);
    CHECK(read(sync[0], &byte, 1) == 1, "registered");
    double t[N];
    for (int i = 0; i < N; ++i) {
      CHECK(write(ack[1], "r", 1) == 1, "waiting");
      CHECK(epoll_wait(ep, &e, 1, 1000) == 1 && e.data.u64 == 85, "delayed edge");
      double end = now_us(), start;
      CHECK(read(sync[0], &start, sizeof(start)) == sizeof(start), "timestamp");
      t[i] = end - start;
    }
    CHECK(write(ack[1], "r", 1) == 1, "last edge");
    qsort(t, N, sizeof(double), cmp);
    dprintf(1, "bench remote epoll p50 %.0f us p90 %.0f us\n", t[N / 2], t[N * 9 / 10]);
    CHECK(read(sync[0], &byte, 1) == 1, "deleted");
    dprintf(2, "idle begin\n");
    double start = now_us();
    CHECK(!epoll_wait(ep, &e, 1, 500), "idle after delete");
    dprintf(2, "idle end %.0f us\n", now_us() - start);
    _exit(0);
  }
  close(sync[0]);
  close(ack[1]);
  CHECK(!pipe(a) && !epoll_ctl(ep, EPOLL_CTL_ADD, a[0], &e), "add");
  CHECK(write(sync[1], "g", 1) == 1, "start");
  for (int i = 0; i < N; ++i) {
    CHECK(read(ack[0], &byte, 1) == 1, "ready");
    if (i) CHECK(read(a[0], &byte, 1) == 1, "drain");
    usleep(5000 + (i * 7919) % 28000);
    double start = now_us();
    CHECK(write(a[1], "x", 1) == 1, "write");
    CHECK(write(sync[1], &start, sizeof(start)) == sizeof(start), "send timestamp");
  }
  CHECK(read(ack[0], &byte, 1) == 1, "last delivery");
  CHECK(!epoll_ctl(ep, EPOLL_CTL_DEL, a[0], NULL), "delete");
  CHECK(write(sync[1], "g", 1) == 1, "idle");
  int status;
  CHECK(waitpid(child, &status, 0) == child && !status, "remote benchmark");
}

// fork+exit+wait and fork+exec+wait latency (p50 and p90 over N runs).
static void bench(void) {
  enum { N = 50 };
  double t[N];
  for (int i = 0; i < N; i++) {
    double s = now_us();
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) _exit(0);
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "fork child");
    t[i] = now_us() - s;
  }
  qsort(t, N, sizeof(double), cmp);
  printf("bench fork+exit+wait p50 %.0f us p90 %.0f us\n", t[N / 2], t[N * 9 / 10]);
  for (int i = 0; i < N / 5; i++) {
    double s = now_us();
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) {
      execve(self_path, (char*[]){"exit", NULL}, NULL);
      _exit(127);
    }
    int st;
    CHECK(waitpid(pid, &st, 0) == pid, "waitpid");
    CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0, "exec status %#x", st);
    t[i] = now_us() - s;
  }
  qsort(t, N / 5, sizeof(double), cmp);
  printf("bench fork+exec+exit+wait p50 %.0f us p90 %.0f us\n", t[N / 10], t[N / 5 * 9 / 10]);
  // A credential change, as zygote's specialization makes about 45: each
  // drop changes the bounding set.
  int p[2];
  CHECK(pipe(p) == 0, "pipe");
  pid_t pid = fork();
  CHECK(pid >= 0, "fork");
  if (pid == 0) {
    double d[CAP_LAST_CAP + 1];
    for (int c = 0; c <= CAP_LAST_CAP; c++) {
      double s = now_us();
      if (prctl(PR_CAPBSET_DROP, c, 0, 0, 0) != 0) _exit(1);
      d[c] = now_us() - s;
    }
    qsort(d, CAP_LAST_CAP + 1, sizeof(double), cmp);
    dprintf(p[1], "bench PR_CAPBSET_DROP p50 %.1f us p90 %.1f us\n", d[(CAP_LAST_CAP + 1) / 2],
            d[(CAP_LAST_CAP + 1) * 9 / 10]);
    _exit(0);
  }
  close(p[1]);
  char out[128];
  ssize_t n = read(p[0], out, sizeof(out) - 1);
  int st;
  CHECK(n > 0 && waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0,
        "capbset child %#x", st);
  out[n] = 0;
  printf("%s", out);
  // A private read-only mapping of a plain file, as of an APK or a font.
  enum { MAPPED = 4 << 20, M = 50 };
  int fd = open("/data/local/tmp/bench-map", O_RDWR | O_CREAT | O_TRUNC, 0600);
  CHECK(fd >= 0 && ftruncate(fd, MAPPED) == 0, "bench-map");
  double m[M];
  for (int i = 0; i < M; i++) {
    double s = now_us();
    char* p = mmap(NULL, MAPPED, PROT_READ, MAP_PRIVATE, fd, 0);
    CHECK(p != MAP_FAILED, "mmap");
    m[i] = now_us() - s;
    munmap(p, MAPPED);
  }
  close(fd);
  unlink("/data/local/tmp/bench-map");
  qsort(m, M, sizeof(double), cmp);
  printf("bench mmap 4 MiB MAP_PRIVATE file p50 %.1f us p90 %.1f us\n", m[M / 2], m[M * 9 / 10]);
}

// fork+exit+wait with a large address space: N mappings of alternating
// protection (so none merge), each with a dirty page, and M MiB touched in
// one more (argv: bench_mappings N M).
static void bench_mappings(int n, int mib) {
  enum { PAGE = 16384 };
  double s = now_us();
  for (int i = 0; i < n; i++) {
    char* p = mmap(NULL, 2 * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(p != MAP_FAILED, "mmap %d", i);
    p[0] = (char)i;
    if (i % 2) CHECK(mprotect(p + PAGE, PAGE, PROT_READ) == 0, "mprotect");
  }
  size_t big = (size_t)mib << 20;
  char* b = mmap(NULL, big, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(b != MAP_FAILED, "big");
  for (size_t off = 0; off < big; off += PAGE) b[off] = 1;
  printf("bench setup %d mappings + %d MiB in %.0f ms\n", n, mib, (now_us() - s) / 1000);
  enum { R = 10 };
  double t[R];
  for (int i = 0; i < R; i++) {
    double s = now_us();
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) _exit(b[big - PAGE] == 1 ? 0 : 1);
    int st = 0;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "child %#x", st);
    t[i] = now_us() - s;
  }
  qsort(t, R, sizeof(double), cmp);
  printf("bench %d mappings + %d MiB: fork+exit+wait p50 %.0f us p90 %.0f us\n", n, mib, t[R / 2],
         t[R * 9 / 10]);
  // How long the parent's fork call itself takes.
  for (int i = 0; i < R; i++) {
    double s = now_us();
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    if (pid == 0) _exit(0);
    t[i] = now_us() - s;
    int st;
    CHECK(waitpid(pid, &st, 0) == pid && WIFEXITED(st) && WEXITSTATUS(st) == 0, "fork child");
  }
  qsort(t, R, sizeof(double), cmp);
  printf("bench %d mappings + %d MiB: fork in the parent p50 %.0f us p90 %.0f us\n", n, mib,
         t[R / 2], t[R * 9 / 10]);
}

static void seccomp_filter(void) {
  // What minijail does for mediaextractor and media.swcodec.
  struct sock_filter allow = BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
  struct sock_fprog prog = {1, &allow};
  CHECK(prctl(PR_GET_SECCOMP) == 0, "no filter yet");
  CHECK(prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0, "no_new_privs");
  CHECK(prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog) == 0, "filter");
  CHECK(prctl(PR_GET_SECCOMP) == SECCOMP_MODE_FILTER, "mode");
  printf("ok seccomp_filter\n");
}

// Default-disposition SIGCHLD stays pending while blocked, including when
// an exec'ed child exits before the parent enters its timed signal wait.
static void default_sigchld_sigtimedwait(void) {
  struct sigaction original, reset = {.sa_handler = SIG_DFL};
  CHECK(sigaction(SIGCHLD, NULL, &original) == 0 && original.sa_handler == SIG_DFL,
        "initial SIGCHLD disposition");
  sigset_t set, old;
  sigemptyset(&set);
  sigaddset(&set, SIGCHLD);
  CHECK(sigprocmask(SIG_BLOCK, &set, &old) == 0, "block SIGCHLD");
  for (int explicit_default = 0; explicit_default < 2; explicit_default++) {
    if (explicit_default) CHECK(sigaction(SIGCHLD, &reset, NULL) == 0, "reset SIGCHLD");
    pid_t child = fork();
    CHECK(child >= 0, "fork SIGCHLD child");
    if (child == 0) {
      char* args[] = {"exit", NULL};
      execv(self_path, args);
      _exit(99);
    }
    // Let exit precede sigtimedwait: retaining a blocked signal matters even
    // when no thread has entered the wait yet.
    usleep(100000);
    siginfo_t info = {0};
    struct timespec timeout = {.tv_sec = 2};
    int signal = sigtimedwait(&set, &info, &timeout);
    int error = errno, status = 0;
    CHECK(waitpid(child, &status, 0) == child, "reap owned SIGCHLD child");
    CHECK(signal == SIGCHLD, "default blocked SIGCHLD wait returned %d errno %d", signal, error);
    CHECK(info.si_signo == SIGCHLD && info.si_pid == child && info.si_code == CLD_EXITED &&
              info.si_status == 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "SIGCHLD identity/status: pid %d code %d status %d", info.si_pid, info.si_code, info.si_status);
  }
  CHECK(sigprocmask(SIG_SETMASK, &old, NULL) == 0, "restore signal mask");
  puts("ok default_sigchld_sigtimedwait");
}

// sockfs inode ownership is shared through actual inherited and SCM sockets.
static void socket_inode_owner_fork(void) {
  int socket_fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(socket_fd >= 0, "allocate socket inode");
  CHECK(fchown(socket_fd, 1073, (gid_t)-1) == 0, "resolver socket chown");
  struct stat before;
  CHECK(fstat(socket_fd, &before) == 0 && before.st_uid == 1073, "socket fstat owner");
  pid_t child = fork();
  CHECK(child >= 0, "socket owner fork");
  if (child == 0) {
    struct stat shared;
    if (fstat(socket_fd, &shared) != 0 || shared.st_ino != before.st_ino || shared.st_uid != 1073) _exit(31);
    if (fchown(socket_fd, 4099, (gid_t)-1) != 0) _exit(32);
    _exit(0);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
        "fork socket owner status %#x", status);
  struct stat after;
  CHECK(fstat(socket_fd, &after) == 0 && after.st_ino == before.st_ino && after.st_uid == 4099,
        "parent did not observe child socket owner");
  int channel[2]; CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, channel) == 0, "SCM owner channel");
  child = fork(); CHECK(child >= 0, "SCM owner fork");
  if (child == 0) {
    close(channel[0]); close(socket_fd);
    if (setgid(40001) != 0 || setuid(40001) != 0) _exit(41);
    char byte, control[CMSG_SPACE(sizeof(int))]; struct iovec iov = {&byte, 1};
    struct msghdr message = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
    if (recvmsg(channel[1], &message, 0) != 1) _exit(42);
    struct cmsghdr* header = CMSG_FIRSTHDR(&message); int received;
    if (header == NULL || header->cmsg_type != SCM_RIGHTS) _exit(43);
    memcpy(&received, CMSG_DATA(header), sizeof(received)); struct stat transferred;
    if (fstat(received, &transferred) != 0 || transferred.st_ino != before.st_ino || transferred.st_uid != 4099) _exit(44);
    errno = 0; if (fchown(received, 40001, (gid_t)-1) != -1 || errno != EPERM) _exit(45);
    close(received); close(channel[1]); _exit(0);
  }
  close(channel[1]); char byte = 1, control[CMSG_SPACE(sizeof(int))] = {0}; struct iovec iov = {&byte, 1};
  struct msghdr message = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
  struct cmsghdr* header = CMSG_FIRSTHDR(&message); header->cmsg_level = SOL_SOCKET; header->cmsg_type = SCM_RIGHTS; header->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(header), &socket_fd, sizeof(socket_fd)); CHECK(sendmsg(channel[0], &message, 0) == 1, "send real socket owner FD");
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0, "foreign SCM owner status %#x", status);
  close(channel[0]); close(socket_fd);
  puts("ok socket_inode_owner_fork");
}

int main(int argc, char** argv) {
  self_path = "/data/local/tmp/process";
  arg_area = argv[0];
  arg_len = argv[argc - 1] + strlen(argv[argc - 1]) + 1 - argv[0];
  // An empty argv arrives as one empty argv[0].
  if (argc == 1 && argv[0][0] == 0) return 3;
  if (strcmp(argv[0], "exit") == 0) return 0;
  if (argc == 2 && !strcmp(argv[0], "edge-restored")) {
    struct epoll_event e;
    CHECK(epoll_wait(atoi(argv[1]), &e, 1, 1000) == 1 && e.data.u64 == 73, "exec edge");
    return 0;
  }
  if (!strcmp(argv[0], "queue-restored")) {
    queue_restored();
    return 0;
  }
  if (!strcmp(argv[0], "queue-exec")) {
    for (int i = 0; i < 3; i++) CHECK(fcntl(512 + i, F_GETFD) == -1 && errno == EBADF, "closed");
    puts("ok kqueue_host_exec");
    return 0;
  }
  if (strcmp(argv[0], "files-exec") == 0 && argc == 3)
    return fcntl(atoi(argv[2]), F_GETFD) >= 0 || errno != EBADF || close(atoi(argv[1])) != 0;
  if (strcmp(argv[0], "vfork-reader") == 0 && argc == 2) {
    struct pollfd f = {atoi(argv[1]), POLLIN, 0};
    return poll(&f, 1, 3000) == 1 && (f.revents & POLLIN) ? 0 : 4;
  }
  if (strcmp(argv[0], "execstate") == 0 && argc == 3) return exec_state_child(argv);
  if (strcmp(argv[0], "ids") == 0) {
    struct __user_cap_header_struct h = {_LINUX_CAPABILITY_VERSION_3, 0};
    struct __user_cap_data_struct d[2];
    return getuid() == 10057 && getegid() == 10057 && getgroups(0, NULL) == 2 &&
                   capget(&h, d) == 0 && d[0].effective == 0
               ? 0
               : 1;
  }
  // As exec target and as a script's interpreter (argv[1] is the #! argument).
  if (strcmp(argv[0], "zeroth") == 0 || (argc >= 2 && strcmp(argv[1], "argv  opt arg") == 0)) {
    printf("argv ");
    for (int i = 0; i < argc; i++) printf("%s|", argv[i]);
    printf("\nexecfn %s\n", (const char*)getauxval(AT_EXECFN));
    printf("env %s\n", getenv("CHECK_ENV") ? "CHECK_ENV=yes" : "missing");
    return 0;
  }
  const char* which = argc > 1 ? argv[1] : "all";
  if (strcmp(which, "pid_namespace") == 0 && argc == 3) {
    pid_namespace(atoi(argv[2]));
    return 0;
  }
  if (strcmp(which, "bench_epoll_remote") == 0) {
    bench_epoll_remote();
    return 0;
  }
  if (strcmp(which, "bench_mappings") == 0 && argc == 4) {
    bench_mappings(atoi(argv[2]), atoi(argv[3]));
    return 0;
  }
  struct {
    const char* name;
    void (*fn)(void);
  } checks[] = {
      {"socket_inode_owner_fork", socket_inode_owner_fork},
      {"default_sigchld_sigtimedwait", default_sigchld_sigtimedwait},
      {"clone_new_mount_namespace", clone_new_mount_namespace},
      {"fork_proc_pool", fork_proc_pool},
      {"fork_binder_pty", fork_binder_pty},
      {"fork_watchers", fork_watchers},
      {"clone_poll_files", clone_poll_files},
      {"clone_replace", clone_replace},
      {"clone_file_slots", clone_file_slots},
      {"clone_files", clone_files},
      {"clone_edges", clone_edges},
      {"untraced_edges", untraced_edges},
      {"fork_edges", fork_edges},
      {"fork_epoll_last_alias", fork_epoll_last_alias},
      {"fork_epoll_peer_exit", fork_epoll_peer_exit},
      {"inotify_late_async", inotify_late_async},
      {"fork_epoll_remote", fork_epoll_remote},
      {"fork_epoll_control", fork_epoll_control},
      {"clone_watches", clone_watches},
      {"clone_process_options", clone_process_options},
      {"fork_timer", fork_timer},
      {"fork_signal_state", fork_signal_state},
      {"fork_posix_timer", fork_posix_timer},
      {"fork_signal_in_code", fork_signal_in_code},
      {"fork_socket_poll", fork_socket_poll},
      {"fork_queue_poll", fork_queue_poll},
      {"fork_child_wait", fork_child_wait},
      {"fork_pidfd_poll", fork_pidfd_poll},
      {"fork_masked_poll", fork_masked_poll},
      {"fork_pipe_poll", fork_pipe_poll},
      {"fork_inotify_read", fork_inotify_read},
      {"fork_inotify_select", fork_inotify_select},
      {"fork_service_waits", fork_service_waits},
      {"fork_waiters", fork_waiters},
      {"fork_during_mapping", fork_during_mapping},
      {"fork_group_exit", fork_group_exit},
      {"fork_join", fork_join},
      {"fork_contention", fork_contention},
      {"oom_score_adj", oom_score_adj}, {"fork_wait", fork_wait},     {"fork_new_code", fork_new_code},
      {"pipe_echo", pipe_echo},     {"mount_ns", mount_ns},
      {"vfork_wait", vfork_wait},
      {"exec_edges", exec_edges},
      {"queue_survivors", queue_survivors},
      {"kqueue_host_exec", kqueue_host_exec},
      {"exec_image", exec_image},   {"exec_argv", exec_argv},
      {"exec_script", exec_script}, {"exec_state", exec_state},
      {"waitid_variants", waitid_variants},
      {"pidfd_poll", pidfd_poll},   {"epoll_fork", epoll_fork},   {"death_by_signal", death_by_signal},
      {"pidfd_dup", pidfd_dup},     {"pidfd_setfl", pidfd_setfl},
      {"kqueue_fd_cloexec_fork", kqueue_fd_cloexec_fork}, {"fasync_fork_once", fasync_fork_once},
      {"fasync_shared_record", fasync_shared_record},
      {"suspend_pending", suspend_pending}, {"vdso_sigreturn", vdso_sigreturn},
      {"fork_memory", fork_memory}, {"fork_memory_runs", fork_memory_runs},
      {"fork_untouched_runs", fork_untouched_runs}, {"fork_then_exit", fork_then_exit},
      {"fork_records_follow_memory", fork_records_follow_memory},
      {"fork_memfd_close_race", fork_memfd_close_race},
      {"identity", identity},       {"identity_file", identity_file},
      {"seccomp_filter", seccomp_filter},
      {"xattrs", xattrs},           {"pf_key", pf_key},
      {"random_writes", random_writes},
      {"empty_rights", empty_rights}, {"own_files_thread", own_files_thread},
      {"permissions", permissions}, {"peer_ids", peer_ids},
      {"peer_thread_signals", peer_thread_signals},
      {"peer_fatal_rt", peer_fatal_rt}, {"peer_zombie_signal", peer_zombie_signal}, {"peer_thread_stop_kill", peer_thread_stop_kill}, {"wait_signal_status", wait_signal_status},
      {"sigchld_after_reap", sigchld_after_reap},
      {"entry_rewrites", entry_rewrites}, {"other_procs", other_procs},
      {"bench", bench},             {"ns_init_exit", ns_init_exit},
      {"ns_init_unkillable", ns_init_unkillable},
      {"ns_init_wait", ns_init_wait},
  };
  for (size_t i = 0; i < sizeof(checks) / sizeof(checks[0]); i++) {
    if (strcmp(which, checks[i].name) == 0 ||
        (strcmp(which, "all") == 0 && checks[i].fn != bench && checks[i].fn != identity_file &&
         checks[i].fn != ns_init_exit && checks[i].fn != ns_init_unkillable &&
         checks[i].fn != ns_init_wait)) {
      fflush(stdout);
      checks[i].fn();
      fflush(stdout);
    }
  }
  return 0;
}
