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
#include <netinet/in.h>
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

#include "process/clone.h"
#include "process/fork_waits.h"
#include "process/exec.h"
#include "process/fork_memory.h"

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

#include "process/identity.h"
#include "process/peers.h"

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
  char want[64];
  int wn = snprintf(want, sizeof(want), "%d (RenderThread) S ", tid);
  // It pauses some time after it wrote its tid.
  for (int i = 0; (c = slurp(path)) && strncmp(c, want, wn) != 0 && i < 1000; i++) usleep(1000);
  dprintf(STDOUT_FILENO, "%s: %s\n", path, c ? c : "<unreadable>");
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

#include "process/bench.h"
#include "process/socket_state.h"
#include "process/socket_peer.h"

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
  if (!strcmp(argv[0], "fds-exec")) {
    host_exec_fds_restored();
    return 0;
  }
  if (strcmp(argv[0], "files-exec") == 0 && argc == 3)
    return fcntl(atoi(argv[2]), F_GETFD) >= 0 || errno != EBADF || close(atoi(argv[1])) != 0;
  if (strcmp(argv[0], "vfork-reader") == 0 && argc == 2) {
    struct pollfd f = {atoi(argv[1]), POLLIN, 0};
    return poll(&f, 1, 3000) == 1 && (f.revents & POLLIN) ? 0 : 4;
  }
  if (strcmp(argv[0], "socketstate") == 0) exec_socket_state(argv);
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
      {"socket_state_shared", socket_state_shared},
      {"socket_peer_change", socket_peer_change},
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
      {"host_exec_fds", host_exec_fds},
      {"init_siginfo", init_siginfo},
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
      {"peer_fatal_rt", peer_fatal_rt}, {"peer_zombie_signal", peer_zombie_signal}, {"peer_thread_stop_kill", peer_thread_stop_kill}, {"peer_stopped_signals", peer_stopped_signals}, {"wait_signal_status", wait_signal_status},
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
