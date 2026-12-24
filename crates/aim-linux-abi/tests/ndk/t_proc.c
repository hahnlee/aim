// /proc and /sys as bionic, ART and system_server read them.
#include <time.h>
#include <sys/personality.h>
#include <sys/auxv.h>
#include <dirent.h>
#include <dlfcn.h>
#include <grp.h>
#include <fcntl.h>
#include <poll.h>
#include <sys/uio.h>
#include <limits.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/utsname.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static char self_path[256];
static char** args;
static int nargs;

static ssize_t slurp(const char* path, char* buf, size_t cap) {
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) return -1;
  size_t n = 0;
  ssize_t r;
  while (n + 1 < cap && (r = read(fd, buf + n, cap - 1 - n)) > 0) n += r;
  buf[n] = 0;
  close(fd);
  return n;
}

static char big[1 << 20];

static void shared_snapshot(void) {
  int fd = open("/proc/self/status", O_RDONLY | O_CLOEXEC);
  CHECK(fd >= 0);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 8);
  CHECK((fcntl(fd, F_GETFL) & O_ACCMODE) == O_RDONLY);
  CHECK(write(fd, "x", 1) == -1 && errno == EBADF);
  CHECK(mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, 0) == MAP_FAILED && errno == ENODEV);
  struct pollfd p = {fd, POLLIN, 0};
  CHECK(poll(&p, 1, 0) == 1 && p.revents == POLLIN);
  char expected[8], actual[8];
  CHECK(pread(fd, expected, sizeof expected, 0) == sizeof expected);
  CHECK(lseek(fd, 0, SEEK_CUR) == 0);
  int alias = dup(fd);
  CHECK(alias >= 0);
  struct iovec iov[] = {{actual, 2}, {actual + 2, 2}};
  CHECK(readv(alias, iov, 2) == 4);
  CHECK(read(fd, actual + 4, 4) == 4 && !memcmp(actual, expected, sizeof actual));
  char link[64];
  snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
  int other = open(link, O_RDONLY);
  CHECK(other >= 0 && lseek(other, 0, SEEK_CUR) == 0);
  close(other);
  FORK_OR_SKIP(child);
  if (child == 0) {
    char number[32];
    snprintf(number, sizeof number, "%d", alias);
    execl(self_path, self_path, "snapshot", number, (char*)NULL);
    _exit(2);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(lseek(fd, 0, SEEK_CUR) == 9);
  CHECK(lseek(fd, -1, SEEK_END) == st.st_size - 1 && read(alias, actual, 8) == 1);
  CHECK(read(fd, actual, 8) == 0);
  close(alias);
  close(fd);
}

static void maps_and_main_stack(void) {
  CHECK(slurp("/proc/self/maps", big, sizeof big) > 0);
  int local = 0;
  uintptr_t me = (uintptr_t)&local;
  int in_stack = 0, has_libc = 0, has_self = 0;
  const char* foreign = NULL;
  for (char* line = strtok(big, "\n"); line; line = strtok(NULL, "\n")) {
    uintptr_t lo, hi;
    char perms[5];
    int at = 0;
    if (sscanf(line, "%lx-%lx %4s %*x %*x:%*x %*u %n", &lo, &hi, perms, &at) != 3) continue;
    if (strstr(line, "[stack]") && lo <= me && me < hi) in_stack = 1;
    if (strstr(line, "/apex/com.android.runtime/lib64/bionic/libc.so") && perms[2] == 'x') has_libc = 1;
    if (strstr(line, self_path)) has_self = 1;
    // Every file named is one of this process's filesystem: the host's
    // (the runtime, its libraries) is no file of it.
    struct stat st;
    const char* name = line + at;
    if (at && name[0] == '/' && !strstr(name, " (deleted)") && stat(name, &st) != 0) foreign = line;
  }
  if (foreign) printf("not a guest file: %s\n", foreign);
  CHECK(in_stack && has_libc && has_self && !foreign);
  pthread_attr_t a;
  CHECK(pthread_getattr_np(pthread_self(), &a) == 0);
  void* base;
  size_t size;
  CHECK(pthread_attr_getstack(&a, &base, &size) == 0);
  CHECK((uintptr_t)base <= me && me < (uintptr_t)base + size);
}

static char smaps_text[8 << 20];

// The Rss (kB) of the mapping of smaps_text that contains addr, or -1.
static long rss_at(uintptr_t addr) {
  for (char* line = strtok(smaps_text, "\n"); line; line = strtok(NULL, "\n")) {
    uintptr_t lo, hi;
    if (sscanf(line, "%lx-%lx ", &lo, &hi) != 2 || addr < lo || addr >= hi) continue;
    while ((line = strtok(NULL, "\n")) && strncmp(line, "Rss:", 4) != 0) {}
    return line ? strtol(line + 4, NULL, 10) : -1;
  }
  return -1;
}

// smaps (proc(5)): each mapping's maps line, then its sizes in the
// kernel's order up to VmFlags; an anonymous mapping's Rss grows as its
// pages are touched, and smaps_rollup adds every mapping up.
static void smaps(void) {
  size_t len = 64 * sysconf(_SC_PAGESIZE);
  char* p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED);
  CHECK(slurp("/proc/self/smaps", smaps_text, sizeof smaps_text) > 0);
  long before = rss_at((uintptr_t)p);
  CHECK(before >= 0);
  memset(p, 1, len);
  ssize_t n = slurp("/proc/self/smaps", smaps_text, sizeof smaps_text);
  CHECK(n > 0 && (size_t)n < sizeof smaps_text - 1);
  int vmas = 0, flags = 0, sizes = 0;
  long size = -1, rss = -1, pss = -1, total_rss = 0;
  for (char* s = smaps_text; *s; s = strchr(s, '\n') + 1) {
    uintptr_t lo, hi;
    if (sscanf(s, "%lx-%lx ", &lo, &hi) == 2) vmas++;
    if (sscanf(s, "Size: %ld kB", &size) == 1) sizes++;
    if (sscanf(s, "Rss: %ld kB", &rss) == 1) total_rss += rss;
    if (sscanf(s, "Pss: %ld kB", &pss) == 1) CHECK(pss <= rss && rss <= size);
    if (!strncmp(s, "VmFlags: ", 9)) flags++;
  }
  CHECK(vmas > 0 && sizes == vmas && flags == vmas);
  long after = rss_at((uintptr_t)p);
  CHECK(after >= before + (long)(len / 1024));
  CHECK(slurp("/proc/self/smaps_rollup", big, sizeof big) > 0);
  CHECK(strstr(big, " ---p 00000000 00:00 0 ") && strstr(big, "[rollup]\nRss:"));
  long rollup_rss = -1, rollup_pss = -1;
  CHECK(sscanf(strstr(big, "\nRss:"), "\nRss: %ld kB\nPss: %ld kB", &rollup_rss, &rollup_pss) == 2);
  CHECK(rollup_rss >= after && rollup_pss <= rollup_rss && strstr(big, "\nPss_Anon:"));
  CHECK(labs(rollup_rss - total_rss) < total_rss / 4);
  munmap(p, len);
}

static void status_stat_cmdline(void) {
  char want[64];
  CHECK(slurp("/proc/self/status", big, sizeof big) > 0);
  snprintf(want, sizeof want, "\nPid:\t%d\n", getpid());
  CHECK(strstr(big, want) && strstr(big, "\nThreads:\t") && strstr(big, "\nVmRSS:\t"));
  snprintf(want, sizeof want, "\nUid:\t%d\t", getuid());
  CHECK(strstr(big, want) != NULL);
  long rss_kb = strtol(strstr(big, "\nVmRSS:\t") + 8, NULL, 10);
  CHECK(slurp("/proc/self/stat", big, sizeof big) > 0);
  int pid = 0, ppid = 0;
  char state;
  CHECK(sscanf(big, "%d (%*[^)]) %c %d", &pid, &state, &ppid) == 3);
  CHECK(pid == getpid() && ppid == getppid());
  // rss (field 24) and statm count pages of the page size (proc(5)).
  char* f = strrchr(big, ')');
  for (int i = 2; i < 24; i++) f = strchr(f + 1, ' ');
  long page_kb = sysconf(_SC_PAGESIZE) / 1024, stat_kb = strtol(f + 1, NULL, 10) * page_kb;
  CHECK(slurp("/proc/self/statm", big, sizeof big) > 0);
  long size, resident;
  CHECK(sscanf(big, "%ld %ld", &size, &resident) == 2);
  CHECK(labs(stat_kb - rss_kb) < rss_kb / 4 && labs(resident * page_kb - rss_kb) < rss_kb / 4);
  ssize_t n = slurp("/proc/self/cmdline", big, sizeof big);
  CHECK(n > 0);
  char* q = big;
  for (int i = 0; i < nargs; i++) {
    CHECK(strcmp(q, args[i]) == 0);
    q += strlen(q) + 1;
  }
  CHECK(q == big + n);
  CHECK(slurp("/proc/self/comm", big, sizeof big) > 0 && strcmp(big, "t_proc\n") == 0);
  snprintf(want, sizeof want, "/proc/%d/status", getpid());
  CHECK(slurp(want, big, sizeof big) > 0);
}

// /proc/self/cmdline after the argument area is rewritten in place
// (proc(5), Linux's get_mm_cmdline): the whole area while its last byte is
// NUL (zygote's setArgV0 renames within it); else, setproctitle(3) style,
// the title up to its NUL, which may run on into the environment area.
static void setproctitle_area(void) {
  extern char** environ;
  char* start = args[0];
  char* end = args[nargs - 1] + strlen(args[nargs - 1]) + 1;
  size_t area = end - start;
  size_t room = environ[0] == end ? strlen(environ[0]) : 0;
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    int bad = 0;
    memset(start, 0, area);
    strcpy(start, "renamed");
    ssize_t n = slurp("/proc/self/cmdline", big, sizeof big);
    bad |= (n != (ssize_t)area || strcmp(big, "renamed") != 0) << 0;
    size_t len = area + (room < 10 ? room : 10);
    memset(start, 'x', len);
    if (room > 0) start[len] = 0;
    n = slurp("/proc/self/cmdline", big, sizeof big);
    size_t want = room > 0 ? len + 1 : area;
    bad |= (n != (ssize_t)want || memcmp(big, start, want) != 0) << 1;
    strcpy(start, "abc");
    n = slurp("/proc/self/cmdline", big, sizeof big);
    bad |= (n != 4 || strcmp(big, "abc") != 0) << 2;
    _exit(bad);
  }
  int st;
  CHECK(waitpid(pid, &st, 0) == pid);
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) printf("child status %#x\n", st);
  CHECK(WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static void fds_and_links(void) {
  struct stat dir;
  CHECK(stat("/proc", &dir) == 0 && S_ISDIR(dir.st_mode));
  CHECK(stat("/proc/self/fd", &dir) == 0 && S_ISDIR(dir.st_mode));
  CHECK(stat("/proc/self/task", &dir) == 0 && S_ISDIR(dir.st_mode));
  char link[256];
  ssize_t n = readlink("/proc/self/exe", link, sizeof link - 1);
  CHECK(n > 0);
  link[n] = 0;
  CHECK(strcmp(link, self_path) == 0);
  int fd = open("/system/build.prop", O_RDONLY);
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
  n = readlink(path, link, sizeof link - 1);
  CHECK(n > 0);
  link[n] = 0;
  CHECK(strcmp(link, "/system/build.prop") == 0);
  struct stat a, b;
  CHECK(fstat(fd, &a) == 0 && stat(path, &b) == 0 && a.st_ino == b.st_ino);
  int again = open(path, O_RDONLY);
  CHECK(again >= 0 && fstat(again, &b) == 0 && a.st_ino == b.st_ino);
  close(again);
  int seen = 0;
  DIR* d = opendir("/proc/self/fd");
  CHECK(d != NULL);
  struct dirent* e;
  while ((e = readdir(d)) != NULL) {
    if (atoi(e->d_name) == fd) seen = 1;
  }
  closedir(d);
  CHECK(seen);
  int p[2];
  pipe(p);
  snprintf(path, sizeof path, "/proc/self/fd/%d", p[0]);
  n = readlink(path, link, sizeof link - 1);
  CHECK(n > 5 && strncmp(link, "pipe:[", 6) == 0);
  // Reusing the descriptor must immediately change the same proc link.
  CHECK(dup2(fd, p[0]) == p[0]);
  n = readlink(path, link, sizeof link - 1);
  CHECK(n > 0);
  link[n] = 0;
  CHECK(strcmp(link, "/system/build.prop") == 0);
  close(p[0]);
  CHECK(readlink(path, link, sizeof link) == -1 && errno == ENOENT);
  close(p[1]);
  close(fd);
  CHECK(access("/proc/self/maps", R_OK) == 0);
  CHECK(access("/proc/self/nonexistent", F_OK) == -1 && errno == ENOENT);
  n = readlink("/proc/self", link, sizeof link - 1);
  CHECK(n > 0);
  link[n] = 0;
  CHECK(atoi(link) == getpid());
}

static long status_kb(pid_t pid, const char* field) {
  char path[64], line[256];
  snprintf(path, sizeof path, "/proc/%d/status", pid);
  FILE* f = fopen(path, "r");
  if (f == NULL) return -1;
  long value = -1;
  size_t n = strlen(field);
  while (fgets(line, sizeof line, f) != NULL) {
    if (strncmp(line, field, n) == 0 && line[n] == ':') {
      value = strtol(line + n + 1, NULL, 10);
      break;
    }
  }
  fclose(f);
  return value;
}

// task_mem: VmSize and VmData are the process's own mappings, which an
// mmap grows by its length and a munmap shrinks; VmPeak keeps the most;
// another process (a fork child) reads the same.
static void vm_totals(void) {
  long size = status_kb(getpid(), "VmSize");
  long data = status_kb(getpid(), "VmData");
  CHECK(size > 0 && data > 0);
  // Not the host's reserved address space (hundreds of GiB).
  CHECK(size < 64L << 20);
  size_t len = 64 << 20;
  void* p = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(p != MAP_FAILED);
  CHECK(status_kb(getpid(), "VmSize") == size + (long)(len >> 10));
  CHECK(status_kb(getpid(), "VmData") == data + (long)(len >> 10));
  long peak = status_kb(getpid(), "VmPeak");
  CHECK(peak >= size + (long)(len >> 10));
  pid_t parent = getpid();
  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    // The child sees its parent's totals, and inherits its peak.
    if (status_kb(parent, "VmSize") != size + (long)(len >> 10)) _exit(10);
    if (status_kb(getpid(), "VmPeak") < peak) _exit(11);
    _exit(0);
  }
  int status = 0;
  CHECK(waitpid(child, &status, 0) == child);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
  CHECK(munmap(p, len) == 0);
  CHECK(status_kb(getpid(), "VmSize") == size);
  CHECK(status_kb(getpid(), "VmPeak") == peak);
}

// The common lines of /proc/<pid>/fdinfo/<fd>: 0 if they are `pos`, `flags`,
// a mount of mountinfo when `mounted`, and the inode of `fd`.
static int fdinfo_differs(pid_t pid, int fd, long pos, unsigned flags, int mounted) {
  char path[64], line[16];
  static char text[1 << 16];
  snprintf(path, sizeof path, "/proc/%d/fdinfo/%d", pid, fd);
  long at;
  unsigned got;
  int mount;
  unsigned long ino;
  struct stat st;
  if (slurp(path, text, sizeof text) <= 0) return 1;
  if (sscanf(text, "pos:\t%ld\nflags:\t0%o\nmnt_id:\t%d\nino:\t%lu\n", &at, &got, &mount, &ino) != 4)
    return 2;
  if (at != pos || got != flags) return 3;
  if (fstat(fd, &st) != 0 || ino != st.st_ino) return 4;
  snprintf(line, sizeof line, "\n%d ", mount);
  text[0] = '\n';
  if (slurp("/proc/self/mountinfo", text + 1, sizeof text - 1) <= 0) return 5;
  return (strstr(text, line) != NULL) != mounted ? 6 : 0;
}

static void fdinfo(void) {
  int file = open("/data/local/tmp/fdinfo", O_RDWR | O_CREAT | O_CLOEXEC, 0600), p[2];
  CHECK(file >= 0 && write(file, "0123456789", 10) == 10 && lseek(file, 4, SEEK_SET) == 4);
  CHECK(pipe(p) == 0);
  int flags = fcntl(file, F_GETFL) | O_CLOEXEC;
  CHECK(fdinfo_differs(getpid(), file, 4, flags, 1) == 0);
  CHECK(fdinfo_differs(getpid(), p[1], 0, fcntl(p[1], F_GETFL), 0) == 0);
  struct stat st;
  CHECK(stat("/proc/self/fdinfo", &st) == 0 && st.st_mode == (S_IFDIR | 0555));
  CHECK(access("/proc/self/fdinfo/9999", F_OK) == -1 && errno == ENOENT);
  char name[16];
  snprintf(name, sizeof name, "%d", file);
  DIR* d = opendir("/proc/thread-self/fdinfo");
  CHECK(d != NULL);
  int found = 0;
  for (struct dirent* e; (e = readdir(d)) != NULL;)
    found += !strcmp(e->d_name, name) && e->d_type == DT_REG;
  closedir(d);
  CHECK(found == 1);
  // Another process's, and one it may not read.
  pid_t parent = getpid();
  FORK_OR_SKIP(child);
  if (child == 0) {
    int differs = fdinfo_differs(parent, file, 4, flags, 1);
    if (differs) _exit(differs);
    snprintf(big, sizeof big, "/proc/%d/fdinfo/%d", parent, file);
    // In the group that sees every process.
    if (setresgid(3009, 3009, 3009) != 0 || setresuid(10001, 10001, 10001) != 0) _exit(10);
    if (open(big, O_RDONLY) != -1 || errno != EACCES) _exit(11);
    *strrchr(big, '/') = 0;
    _exit(open(big, O_RDONLY | O_DIRECTORY) == -1 && errno == EACCES ? 0 : 12);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status));
  CHECK(WEXITSTATUS(status) == 0);
  close(file);
  close(p[0]);
  close(p[1]);
  unlink("/data/local/tmp/fdinfo");
}

// Reopening /proc/self/fd/N opens the file itself, which may_open checks
// for the new open's access: an inherited descriptor gives no more.
static void fd_reopen_checks_the_file(void) {
  char file[128];
  snprintf(file, sizeof file, "/data/local/tmp/proc-fd-%d", getpid());
  int fd = open(file, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
  CHECK(fd >= 0);
  int inherited = dup(fd);
  CHECK(inherited >= 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    if (setresgid(10001, 10001, 10001) != 0) _exit(10);
    if (setresuid(10001, 10001, 10001) != 0) _exit(11);
    char path[64];
    snprintf(path, sizeof path, "/proc/self/fd/%d", inherited);
    errno = 0;
    if (open(path, O_RDONLY) != -1 || errno != EACCES) _exit(12);
    _exit(0);
  }
  int status = 0;
  CHECK(waitpid(child, &status, 0) == child);
  CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0);
  // Its owner reopens it.
  char path[64];
  snprintf(path, sizeof path, "/proc/self/fd/%d", inherited);
  int again = open(path, O_RDWR);
  CHECK(again >= 0);
  close(again);
  close(inherited);
  close(fd);
  unlink(file);
}

static void system_files(void) {
  CHECK(slurp("/proc/meminfo", big, sizeof big) > 0);
  long total = 0;
  CHECK(sscanf(big, "MemTotal: %ld kB", &total) == 1 && total > 1024 * 1024);
  CHECK(strstr(big, "MemAvailable:") != NULL);
  long ncpu = sysconf(_SC_NPROCESSORS_CONF);
  CHECK(ncpu >= 1 && sysconf(_SC_NPROCESSORS_ONLN) == ncpu);
  CHECK(slurp("/proc/cpuinfo", big, sizeof big) > 0);
  int procs = 0;
  for (char* s = big; (s = strstr(s, "processor\t:")); s++) procs++;
  CHECK(procs == ncpu && strstr(big, "Features\t: fp asimd") != NULL);
  char cpus[32];
  snprintf(cpus, sizeof cpus, "0-%ld\n", ncpu - 1);
  CHECK(slurp("/sys/devices/system/cpu/possible", big, sizeof big) > 0 && !strcmp(big, cpus));
  CHECK(slurp("/sys/devices/system/cpu/present", big, sizeof big) > 0 && !strcmp(big, cpus));
  CHECK(slurp("/proc/stat", big, sizeof big) > 0 && !strncmp(big, "cpu ", 4) && strstr(big, "\nbtime "));
  double up = 0, idle = 0;
  CHECK(slurp("/proc/uptime", big, sizeof big) > 0 && sscanf(big, "%lf %lf", &up, &idle) == 2 && up > 0);
  char id1[64], id2[64];
  CHECK(slurp("/proc/sys/kernel/random/boot_id", id1, sizeof id1) == 37 && id1[8] == '-');
  CHECK(slurp("/proc/sys/kernel/random/boot_id", id2, sizeof id2) == 37 && !strcmp(id1, id2));
  CHECK(slurp("/proc/sys/kernel/random/uuid", id2, sizeof id2) == 37 && strcmp(id1, id2));
  // A value init recorded under kernfs.
  CHECK(slurp("/proc/sys/kernel/panic_on_oops", big, sizeof big) > 0 && !strcmp(big, "1\n"));
  CHECK(slurp("/proc/version", big, sizeof big) > 0 && !strncmp(big, "Linux version", 13));
  // All three are utsname()->release.
  struct utsname u;
  CHECK(uname(&u) == 0);
  char release[80];
  snprintf(release, sizeof release, "Linux version %s ", u.release);
  CHECK(!strncmp(big, release, strlen(release)) && strstr(big, u.version) != NULL);
  snprintf(release, sizeof release, "%s\n", u.release);
  CHECK(slurp("/proc/sys/kernel/osrelease", big, sizeof big) > 0 && !strcmp(big, release));
}

// AT_MINSIGSTKSZ covers what a signal frame takes from a stack, whatever the
// alignment of its top.
static uintptr_t frame_low;

static void note_frame(int sig, siginfo_t* info, void* uc) { frame_low = (uintptr_t)info; }

static void minimum_signal_stack(void) {
  unsigned long min = getauxval(AT_MINSIGSTKSZ), most = 0;
  static char stack[65536];
  struct sigaction act = {.sa_sigaction = note_frame, .sa_flags = SA_SIGINFO | SA_ONSTACK}, old;
  CHECK(sigaction(SIGUSR1, &act, &old) == 0);
  stack_t before;
  CHECK(sigaltstack(NULL, &before) == 0);
  for (int skew = 0; skew < 16; skew++) {
    stack_t alt = {.ss_sp = stack, .ss_size = sizeof stack - skew};
    CHECK(sigaltstack(&alt, NULL) == 0);
    frame_low = 0;
    CHECK(raise(SIGUSR1) == 0 && frame_low > (uintptr_t)stack);
    unsigned long used = (uintptr_t)stack + alt.ss_size - frame_low;
    if (used > most) most = used;
  }
  CHECK(sigaltstack(&before, NULL) == 0 && sigaction(SIGUSR1, &old, NULL) == 0);
  CHECK(most <= min && min - most < 16);
}

// A CPU that advertises pointer authentication signs with the process's keys;
// one that does not has no keys to reset.
static void pointer_authentication(void) {
  unsigned long caps = getauxval(AT_HWCAP);
  int changed = 0;
  for (uintptr_t modifier = 1; modifier <= 16; modifier++) {
    register uintptr_t pointer __asm__("x17") = (uintptr_t)note_frame;
    register uintptr_t context __asm__("x16") = modifier;
    __asm__("hint #8" : "+r"(pointer) : "r"(context));  // pacia1716
    changed |= pointer != (uintptr_t)note_frame;
  }
  CHECK(changed == !!(caps & HWCAP_PACA));
  errno = 0;
  int reset = prctl(PR_PAC_RESET_KEYS, 0, 0, 0, 0);
  if (caps & (HWCAP_PACA | HWCAP_PACG)) {
    CHECK(reset == 0);
  } else {
    CHECK(reset == -1 && errno == EINVAL);
  }
}

// The files of the process itself: its auxiliary vector, limits, CPU times
// and personality.
static void own_files(void) {
  ssize_t n = slurp("/proc/self/auxv", big, sizeof big);
  CHECK(n > 0 && n % 16 == 0);
  unsigned long* v = (unsigned long*)big;
  int pairs = n / 16, phdr = 0;
  CHECK(v[2 * pairs - 2] == AT_NULL);
  for (int i = 0; i < pairs - 1; i++) {
    CHECK(getauxval(v[2 * i]) == v[2 * i + 1]);
    phdr |= v[2 * i] == AT_PHDR;
  }
  CHECK(phdr);
  struct stat st;
  CHECK(stat("/proc/self/auxv", &st) == 0 && st.st_mode == (S_IFREG | 0400));
  CHECK(stat("/proc/self/environ", &st) == 0 && st.st_mode == (S_IFREG | 0400));
  CHECK(stat("/proc/self/limits", &st) == 0 && st.st_mode == (S_IFREG | 0444));

  struct rlimit old, l;
  CHECK(getrlimit(RLIMIT_NOFILE, &old) == 0);
  l = old;
  l.rlim_cur = 321;
  CHECK(setrlimit(RLIMIT_NOFILE, &l) == 0);
  CHECK(slurp("/proc/self/limits", big, sizeof big) > 0);
  CHECK(setrlimit(RLIMIT_NOFILE, &old) == 0);
  char hard[32], want[128];
  snprintf(hard, sizeof hard, "%lu", (unsigned long)l.rlim_max);
  snprintf(want, sizeof want, "\nMax open files            321                  %-20s files     \n",
           l.rlim_max == RLIM_INFINITY ? "unlimited" : hard);
  CHECK(strncmp(big, "Limit                     Soft Limit           Hard Limit           Units     \n", 79) == 0);
  CHECK(strstr(big, want) != NULL);
  int lines = 0;
  for (char* s = big; (s = strchr(s, '\n')); s++) lines++;
  CHECK(lines == 17);

  // Half a second on a CPU shows in stat (clock ticks) and schedstat (ns).
  struct timespec t;
  do clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
  while (t.tv_sec == 0 && t.tv_nsec < 500000000);
  CHECK(slurp("/proc/self/stat", big, sizeof big) > 0);
  char* f = strrchr(big, ')');
  for (int i = 2; i < 14; i++) f = strchr(f + 1, ' ');
  unsigned long user, sys;
  CHECK(sscanf(f, "%lu %lu", &user, &sys) == 2);
  double seconds = (double)(user + sys) / sysconf(_SC_CLK_TCK);
  CHECK(clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t) == 0);
  double now = t.tv_sec + t.tv_nsec / 1e9;
  CHECK(seconds > 0.4 && seconds <= now + 0.1);
  unsigned long long run, delay, times;
  CHECK(slurp("/proc/self/schedstat", big, sizeof big) > 0);
  CHECK(sscanf(big, "%llu %llu %llu\n", &run, &delay, &times) == 3);
  CHECK(run > 400000000ull && run / 1e9 < now + 1 && times > 0);

  CHECK(slurp("/proc/self/personality", big, sizeof big) == 9);
  CHECK(strtoul(big, NULL, 16) == (unsigned long)personality(0xffffffff));
  CHECK(slurp("/proc/self/cpuset", big, sizeof big) >= 2 && big[0] == '/');
  CHECK(slurp("/proc/self/wchan", big, sizeof big) == 1 && big[0] == '0');
}

// A process without privilege searches its own directories, by every name.
static void own_directories_unprivileged(void) {
  pid_t child = fork();
  if (child == 0) {
    if (setresgid(10001, 10001, 10001) != 0 || setresuid(10001, 10001, 10001) != 0) _exit(1);
    int fd = open("/dev/null", O_RDONLY);
    if (fd < 0) _exit(2);
    const char* names[] = {"self", "thread-self", NULL};
    for (int i = 0; i < 3; i++) {
      char path[64], target[64];
      if (names[i]) snprintf(path, sizeof path, "/proc/%s/fd/%d", names[i], fd);
      else snprintf(path, sizeof path, "/proc/%d/fd/%d", getpid(), fd);
      ssize_t n = readlink(path, target, sizeof target);
      if (n != 9 || memcmp(target, "/dev/null", 9) != 0) _exit(3 + i);
      // A file is no directory, and a missing entry is missing.
      strcat(path, "/x");
      if (access(path, F_OK) != -1 || errno != ENOTDIR) _exit(6 + i);
    }
    if (access("/proc/self/fd/9999", F_OK) != -1 || errno != ENOENT) _exit(9);
    if (access("/proc/self/none/x", F_OK) != -1 || errno != ENOENT) _exit(10);
    _exit(0);
  }
  int status = -1;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status));
  CHECK(WEXITSTATUS(status) == 0);
}

// hidepid=invisible: a process that may not ptrace another, and is not in
// the mount's group, does not find it.
static int finds(pid_t pid) {
  char path[64];
  struct stat st;
  int found = 0, listed = 0;
  const char* names[] = {"", "/status", "/task"};
  for (int i = 0; i < 3; i++) {
    snprintf(path, sizeof path, "/proc/%d%s", pid, names[i]);
    int fd = open(path, O_RDONLY);
    if (fd >= 0) close(fd);
    else if (errno != ENOENT) return -1;
    if ((stat(path, &st) == 0) != (fd >= 0)) return -1;
    found += fd >= 0;
  }
  DIR* d = opendir("/proc");
  if (d == NULL) return -1;
  for (struct dirent* e; (e = readdir(d)) != NULL;) listed |= atoi(e->d_name) == pid;
  closedir(d);
  return found == 3 && listed ? 1 : found == 0 && !listed ? 0 : -1;
}

static void hidden_processes(void) {
  pid_t root = getpid();
  const gid_t readproc = 3009;
  for (int member = 0; member < 2; member++) {
    pid_t child = fork();
    if (child == 0) {
      if (setgroups(member, &readproc) != 0 || setresgid(10001, 10001, 10001) != 0 ||
          setresuid(10001, 10001, 10001) != 0)
        _exit(1);
      // Its own child has its ids.
      pid_t same = fork();
      if (same == 0) {
        pause();
        _exit(0);
      }
      int ok = finds(root) == member && finds(getpid()) == 1 && finds(same) == 1;
      kill(same, SIGKILL);
      waitpid(same, NULL, 0);
      _exit(ok ? 0 : 2);
    }
    int status = -1;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status));
    CHECK(WEXITSTATUS(status) == 0);
  }
}

static void proc_dirs(void) {
  DIR* d = opendir("/proc");
  CHECK(d != NULL);
  int self = 0, mine = 0;
  struct dirent* e;
  while ((e = readdir(d)) != NULL) {
    if (!strcmp(e->d_name, "self")) self = 1;
    if (atoi(e->d_name) == getpid()) mine = e->d_type == DT_DIR;
  }
  closedir(d);
  CHECK(self && mine);
  struct stat st;
  CHECK(stat("/proc/self", &st) == 0 && S_ISDIR(st.st_mode));
  CHECK(lstat("/proc/self", &st) == 0 && S_ISLNK(st.st_mode));
  CHECK(stat("/proc/thread-self", &st) == 0 && S_ISDIR(st.st_mode));
  CHECK(lstat("/proc/thread-self", &st) == 0 && S_ISLNK(st.st_mode));
  CHECK(stat("/proc/self/maps", &st) == 0 && S_ISREG(st.st_mode));
  int dfd = open("/proc/self", O_RDONLY | O_DIRECTORY);
  CHECK(dfd >= 0);
  int sfd = openat(dfd, "status", O_RDONLY);
  CHECK(sfd >= 0);
  close(sfd);
  close(dfd);
  d = opendir("/proc/self/task");
  CHECK(d != NULL);
  int tasks = 0;
  while ((e = readdir(d)) != NULL) {
    if (atoi(e->d_name) == getpid()) tasks++;
  }
  closedir(d);
  CHECK(tasks == 1);
  // bionic's realpath reads the link of an O_PATH fd (Rust's inherited-fd
  // scan of /proc/self/fd goes through it).
  char real[PATH_MAX], want[64];
  snprintf(want, sizeof want, "/proc/%d/fd", getpid());
  CHECK(realpath("/proc/self/fd", real) != NULL && !strcmp(real, want));

  // A cached translation must not replace a path reference to the image ELF.
  const char* lib = "/apex/com.android.runtime/lib64/bionic/libc.so";
  int path = open(lib, O_PATH | O_CLOEXEC);
  CHECK(path >= 0 && fcntl(path, F_GETFL) == O_PATH);
  CHECK(fcntl(path, F_GETFD) == FD_CLOEXEC);
  CHECK(read(path, real, 1) == -1 && errno == EBADF);
  struct stat original;
  CHECK(stat(lib, &original) == 0 && fstat(path, &st) == 0);
  CHECK(st.st_dev == original.st_dev && st.st_ino == original.st_ino);
  snprintf(want, sizeof want, "/proc/self/fd/%d", path);
  ssize_t len = readlink(want, real, sizeof real);
  CHECK(len == (ssize_t)strlen(lib) && !memcmp(real, lib, len));
  CHECK(close(path) == 0);
}

// vold, netd and libprocessgroup read the mount table.
static void mount_table(void) {
  CHECK(slurp("/proc/mounts", big, sizeof big) > 0);
  CHECK(!strncmp(big, "/dev/root / erofs ro,", 21));
  CHECK(strstr(big, "\nproc /proc proc rw,relatime,gid=3009,hidepid=invisible 0 0\n") && strstr(big, " /data ext4 rw,") &&
        strstr(big, "\ntmpfs /dev tmpfs rw,"));
  // Mount ids are the kernel's to choose; a shared mount names its peer
  // group (shared:N) before the separator.
  CHECK(slurp("/proc/self/mountinfo", big, sizeof big) > 0);
  char* root = strstr(big, " / / ro,");
  CHECK(root && root < strchr(big, '\n'));
  char* proc = strstr(big, " / /proc rw,relatime ");
  CHECK(proc);
  char* separator = strstr(proc, " - proc proc rw,gid=3009,hidepid=invisible\n");
  CHECK(separator && separator < strchr(proc, '\n'));
}

// A second thread for the per-thread files: it names itself, reports its
// tid and waits until told to finish.
static pid_t worker_tid;
static volatile int worker_hits;
static int worker_go[2];

static void on_usr1(int sig) {
  (void)sig;
  if (gettid() == worker_tid) worker_hits++;
}

static void check_worker(void) {
  int initial = prctl(PR_GET_TIMERSLACK);
  worker_tid = gettid();
  char c;
  read(worker_go[0], &c, 1);
  CHECK(initial == 61234);
  CHECK(prctl(PR_GET_TIMERSLACK) == 72500);
  CHECK(prctl(PR_SET_TIMERSLACK, 0UL) == 0);
  CHECK(prctl(PR_GET_TIMERSLACK) == 61234);
}

static void* worker(void* arg) {
  (void)arg;
  check_worker();
  return NULL;
}

// Namespace task ids are accepted by /proc, the scheduler calls and
// tgkill, and a thread's comm follows pthread_setname_np.
static void threads_and_names(void) {
  CHECK(pipe(worker_go) == 0);
  signal(SIGUSR1, on_usr1);
  pthread_t t;
  CHECK(prctl(PR_SET_TIMERSLACK, 61234UL) == 0);
  CHECK(pthread_create(&t, NULL, worker, NULL) == 0);
  while (!__atomic_load_n(&worker_tid, __ATOMIC_SEQ_CST)) usleep(1000);
  CHECK(worker_tid > 0 && worker_tid < (1 << 22));
  char path[96], name[32];
  snprintf(path, sizeof path, "/proc/self/task/%d", worker_tid);
  struct stat st;
  CHECK(stat(path, &st) == 0 && S_ISDIR(st.st_mode));
  snprintf(path, sizeof path, "/proc/%d/status", worker_tid);
  CHECK(slurp(path, big, sizeof big) > 0);
  int listed = 0;
  DIR* d = opendir("/proc/self/task");
  CHECK(d != NULL);
  struct dirent* e;
  while ((e = readdir(d)) != NULL) {
    if (atoi(e->d_name) == worker_tid) listed = 1;
  }
  closedir(d);
  CHECK(listed);
  // A value written for a thread (task profiles' timer slack) is kept, and
  // the thread stays out of /proc's list of processes.
  snprintf(path, sizeof path, "/proc/%d/timerslack_ns", worker_tid);
  int slack = open(path, O_RDWR | O_CLOEXEC);
  CHECK(slack >= 0 && write(slack, "72500", 5) == 5);
  CHECK(write(slack, "-1", 2) == -1 && errno == EINVAL);
  CHECK(read(slack, big, sizeof big) == 6 && !memcmp(big, "72500\n", 6));
  CHECK(slurp(path, big, sizeof big) > 0 && !strcmp(big, "72500\n"));
  CHECK(prctl(PR_GET_TIMERSLACK) == 61234);
  CHECK(prctl(PR_SET_TIMERSLACK, 0UL) == 0);
  CHECK(stat(path, &st) == 0);
  listed = 0;
  d = opendir("/proc");
  CHECK(d != NULL);
  while ((e = readdir(d)) != NULL) {
    if (atoi(e->d_name) == worker_tid) listed = 1;
  }
  closedir(d);
  CHECK(!listed);
  // Another thread's name goes through /proc/self/task/<tid>/comm.
  CHECK(pthread_setname_np(t, "worker-x") == 0);
  snprintf(path, sizeof path, "/proc/self/task/%d/comm", worker_tid);
  CHECK(slurp(path, big, sizeof big) > 0 && !strcmp(big, "worker-x\n"));
  CHECK(pthread_getname_np(t, name, sizeof name) == 0 && !strcmp(name, "worker-x"));
  // The calling thread's own name (prctl) is the process's comm here.
  CHECK(prctl(PR_SET_NAME, "main-y") == 0);
  CHECK(slurp("/proc/self/comm", big, sizeof big) > 0 && !strcmp(big, "main-y\n"));
  snprintf(path, sizeof path, "/proc/self/task/%d/comm", getpid());
  CHECK(slurp(path, big, sizeof big) > 0 && !strcmp(big, "main-y\n"));
  struct sched_param sp = {.sched_priority = 0};
  CHECK(sched_setscheduler(worker_tid, SCHED_BATCH, &sp) == 0);
  CHECK(sched_getscheduler(worker_tid) == SCHED_BATCH);
  CHECK(setpriority(PRIO_PROCESS, worker_tid, 5) == 0);
  errno = 0;
  CHECK(getpriority(PRIO_PROCESS, worker_tid) == 5 && errno == 0);
  CHECK(syscall(SYS_tgkill, getpid(), worker_tid, SIGUSR1) == 0);
  for (int i = 0; i < 1000 && !worker_hits; i++) usleep(1000);
  CHECK(worker_hits == 1);
  CHECK(write(worker_go[1], "x", 1) == 1);
  CHECK(pthread_join(t, NULL) == 0);
  CHECK(syscall(SYS_tgkill, getpid(), worker_tid, 0) == -1 && errno == ESRCH);
  CHECK(write(slack, "1", 1) == -1 && errno == ESRCH);
  close(slack);
  // The value goes with the thread.
  snprintf(path, sizeof path, "/proc/%d/timerslack_ns", worker_tid);
  CHECK(stat(path, &st) == -1 && errno == ENOENT);
  prctl(PR_SET_NAME, "t_proc");
}

// libselinux's view: every class of the image's policy is known and every
// check is allowed, and ftrace's marker takes writes.
static void selinuxfs_and_tracing(void) {
  char buf[64];
  CHECK(slurp("/sys/fs/selinux/class/service_manager/index", buf, sizeof buf) > 0 && atoi(buf) > 0);
  CHECK(slurp("/sys/fs/selinux/class/service_manager/perms/find", buf, sizeof buf) > 0 &&
        atoi(buf) == 2);
  int perms = 0;
  DIR* d = opendir("/sys/fs/selinux/class/file/perms");
  CHECK(d != NULL);
  struct dirent* e;
  while ((e = readdir(d)) != NULL) perms += e->d_name[0] != '.';
  closedir(d);
  CHECK(perms > 20);
  int fd = open("/sys/fs/selinux/access", O_RDWR | O_CLOEXEC);
  CHECK(fd >= 0);
  const char* q = "u:r:servicemanager:s0 u:object_r:service_manager:s0 2 2";
  CHECK(write(fd, q, strlen(q)) == (ssize_t)strlen(q));
  memset(buf, 0, sizeof buf);
  CHECK(read(fd, buf, sizeof buf - 1) > 0);
  unsigned allowed = 0, decided = 0;
  CHECK(sscanf(buf, "%x %x", &allowed, &decided) == 2 && allowed == ~0u && decided == ~0u);
  close(fd);
  void* se = dlopen("libselinux.so", RTLD_NOW);
  if (se) {
    int (*check)(const char*, const char*, const char*, const char*, void*) =
        dlsym(se, "selinux_check_access");
    CHECK(check && check("u:r:servicemanager:s0", "u:object_r:service_manager:s0",
                         "service_manager", "find", NULL) == 0);
  } else {
    printf("note: libselinux.so not loadable here: %s\n", dlerror());
  }
  fd = open("/sys/kernel/tracing/trace_marker", O_WRONLY | O_CLOEXEC);
  CHECK(fd >= 0 && write(fd, "B|1|x", 5) == 5);
  close(fd);
  fd = open("/sys/kernel/debug/tracing/trace_marker", O_WRONLY | O_CLOEXEC);
  CHECK(fd >= 0 && write(fd, "E|1", 3) == 3);
  close(fd);
  CHECK(slurp("/sys/kernel/tracing/tracing_on", buf, sizeof buf) > 0 && !strcmp(buf, "0\n"));
}

int main(int argc, char** argv) {
  if (argc == 3 && !strcmp(argv[1], "snapshot"))
    return lseek(atoi(argv[2]), 1, SEEK_CUR) == 9 ? 0 : 1;
  args = argv;
  nargs = argc;
  snprintf(self_path, sizeof self_path, "%s", argv[0]);
  RUN(shared_snapshot);
  RUN(maps_and_main_stack);
  RUN(status_stat_cmdline);
  RUN(smaps);
  RUN(setproctitle_area);
  RUN(fds_and_links);
  RUN(fdinfo);
  RUN(fd_reopen_checks_the_file);
  RUN(vm_totals);
  RUN(system_files);
  RUN(own_files);
  RUN(minimum_signal_stack);
  RUN(pointer_authentication);
  RUN(own_directories_unprivileged);
  RUN(hidden_processes);
  RUN(proc_dirs);
  RUN(mount_table);
  RUN(threads_and_names);
  RUN(selinuxfs_and_tracing);
  DONE();
}
