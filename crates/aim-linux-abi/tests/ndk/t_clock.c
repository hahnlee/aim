// Linux clock semantics, after LTP's clock_gettime, clock_getres,
// clock_nanosleep and timerfd tests: ids, resolutions, the order between
// clocks, CPU clocks, and sleeps and timers on each clock. The calls go
// through syscall(2); `vdso` checks bionic's vDSO path against them.
#include <pthread.h>
#include <stdint.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/capability.h>
#include <sys/syscall.h>
#include <sys/sysinfo.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <sys/timex.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

#define TICK_NS 4000000  // CONFIG_HZ=250
#define CLOCK_TAI_ 11
// An encoded CPU clock: ~pid << 3 | per-thread 4 | which.
#define CPU_CLOCK(id, bits) ((clockid_t)(~(unsigned)(id) << 3 | (bits)))

static int gettime(clockid_t id, struct timespec* ts) {
  return syscall(SYS_clock_gettime, id, ts);
}

static int64_t ns_of(clockid_t id) {
  struct timespec ts;
  if (gettime(id, &ts) != 0) return -1;
  return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

static void getres(void) {
  const clockid_t fine[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_RAW,
                            CLOCK_BOOTTIME, CLOCK_REALTIME_ALARM, CLOCK_BOOTTIME_ALARM,
                            CLOCK_TAI_, CLOCK_PROCESS_CPUTIME_ID, CLOCK_THREAD_CPUTIME_ID};
  struct timespec r;
  for (unsigned i = 0; i < sizeof(fine) / sizeof(fine[0]); i++) {
    CHECK(syscall(SYS_clock_getres, fine[i], &r) == 0 && r.tv_sec == 0 && r.tv_nsec == 1);
  }
  CHECK(syscall(SYS_clock_getres, CLOCK_REALTIME_COARSE, &r) == 0 && r.tv_nsec == TICK_NS);
  CHECK(syscall(SYS_clock_getres, CLOCK_MONOTONIC_COARSE, &r) == 0 && r.tv_nsec == TICK_NS);
  CHECK(syscall(SYS_clock_getres, CLOCK_MONOTONIC, NULL) == 0);
  CHECK(syscall(SYS_clock_getres, 10, &r) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_clock_getres, 12, &r) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_clock_getres, 100, NULL) == -1 && errno == EINVAL);
  struct timespec ts;
  CHECK(gettime(10, &ts) == -1 && errno == EINVAL);
}

// Nanosecond resolution: not every reading is a whole microsecond.
static void resolution(void) {
  const clockid_t ids[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_RAW, CLOCK_BOOTTIME};
  for (unsigned i = 0; i < sizeof(ids) / sizeof(ids[0]); i++) {
    int sub_us = 0;
    for (int k = 0; k < 1000; k++) sub_us += ns_of(ids[i]) % 1000 != 0;
    CHECK(sub_us > 500);
  }
}

static void order(void) {
  int64_t last = ns_of(CLOCK_MONOTONIC);
  for (int k = 0; k < 100000; k++) {
    int64_t t = ns_of(CLOCK_MONOTONIC);
    CHECK(t >= last);
    last = t;
  }
  // BOOTTIME also counts the host's sleep, so it is never behind.
  int64_t mono = ns_of(CLOCK_MONOTONIC), boot = ns_of(CLOCK_BOOTTIME);
  CHECK(boot >= mono);
  CHECK(llabs(ns_of(CLOCK_BOOTTIME_ALARM) - ns_of(CLOCK_BOOTTIME)) < 1000000);
  CHECK(llabs(ns_of(CLOCK_MONOTONIC_RAW) - ns_of(CLOCK_MONOTONIC)) < 1000000);
  int64_t coarse = ns_of(CLOCK_MONOTONIC_COARSE);
  CHECK(coarse <= ns_of(CLOCK_MONOTONIC));
  int64_t real = ns_of(CLOCK_REALTIME);
  CHECK(real > 1600000000LL * 1000000000LL);
  CHECK(llabs(ns_of(CLOCK_REALTIME_COARSE) - real) < 10000000);
  CHECK(llabs(ns_of(CLOCK_REALTIME_ALARM) - real) < 10000000);
  CHECK(llabs(ns_of(CLOCK_TAI_) - real) < 10000000);
  struct timeval tv;
  struct timezone tz = {.tz_minuteswest = 99, .tz_dsttime = 99};
  CHECK(syscall(SYS_gettimeofday, &tv, &tz) == 0);
  CHECK(llabs(tv.tv_sec * 1000000000LL + tv.tv_usec * 1000LL - ns_of(CLOCK_REALTIME)) < 10000000);
  CHECK(tz.tz_minuteswest == 0 && tz.tz_dsttime == 0);
}

// /proc/uptime and sysinfo count CLOCK_BOOTTIME.
static void uptime(void) {
  FILE* f = fopen("/proc/uptime", "r");
  CHECK(f != NULL);
  double up = 0;
  int n = fscanf(f, "%lf", &up);
  fclose(f);
  CHECK(n == 1);
  CHECK(llabs((int64_t)(up * 1e9) - ns_of(CLOCK_BOOTTIME)) < 100000000);
  struct sysinfo si;
  CHECK(sysinfo(&si) == 0);
  CHECK(llabs((int64_t)si.uptime - ns_of(CLOCK_BOOTTIME) / 1000000000) <= 1);
}

static _Atomic int stop;

static void* spinner(void* arg) {
  (void)arg;
  while (!stop) {
  }
  return NULL;
}

static void cpu_clocks(void) {
  // Busy for 30 ms of the thread's own CPU time, however loaded the host
  // is: the CPU clocks advance only while it runs, and never past the
  // monotonic clock; the process's counts at least the thread's.
  // The process's and the monotonic clocks are read around the thread's,
  // so their intervals hold the thread's.
  int64_t w0 = ns_of(CLOCK_MONOTONIC), p0 = ns_of(CLOCK_PROCESS_CPUTIME_ID);
  int64_t t0 = ns_of(CLOCK_THREAD_CPUTIME_ID);
  int64_t t1;
  while ((t1 = ns_of(CLOCK_THREAD_CPUTIME_ID)) - t0 < 30000000 &&
         ns_of(CLOCK_MONOTONIC) - w0 < 10000000000LL) {
  }
  int64_t p1 = ns_of(CLOCK_PROCESS_CPUTIME_ID), w1 = ns_of(CLOCK_MONOTONIC);
  CHECK(t1 - t0 >= 30000000);
  CHECK(t1 - t0 <= w1 - w0);
  CHECK(p1 - p0 >= t1 - t0);
  CHECK(p1 >= t1);

  // Short nested intervals expose skew between separately sampled host
  // task/thread counters, without depending on elapsed wall time.
  for (int i = 0; i < 128; ++i) {
    p0 = ns_of(CLOCK_PROCESS_CPUTIME_ID);
    t0 = ns_of(CLOCK_THREAD_CPUTIME_ID);
    do {
      t1 = ns_of(CLOCK_THREAD_CPUTIME_ID);
    } while (t1 - t0 < 100000);
    p1 = ns_of(CLOCK_PROCESS_CPUTIME_ID);
    CHECK(p1 - p0 >= t1 - t0);
    CHECK(p1 >= t1);
  }

  clockid_t self;
  CHECK(pthread_getcpuclockid(pthread_self(), &self) == 0);
  CHECK(llabs(ns_of(self) - ns_of(CLOCK_THREAD_CPUTIME_ID)) < 5000000);
  clockid_t proc;
  CHECK(clock_getcpuclockid(getpid(), &proc) == 0);
  CHECK(llabs(ns_of(proc) - ns_of(CLOCK_PROCESS_CPUTIME_ID)) < 5000000);

  // Another thread's clock counts that thread's time, not ours.
  pthread_t th;
  stop = 0;
  CHECK(pthread_create(&th, NULL, spinner, NULL) == 0);
  // Tids fit what a CPU clock id encodes, whatever the pid.
  CHECK(pthread_gettid_np(th) < (1 << 28));
  clockid_t other;
  CHECK(pthread_getcpuclockid(th, &other) == 0 && other < 0);
  // Its clock is valid before it first runs; on a busy host that takes a
  // while, so wait for it to count 10 ms (at most 5 s).
  struct timespec r;
  int res = syscall(SYS_clock_getres, other, &r) == 0 ? r.tv_nsec : -errno;
  int64_t o = 0, deadline = ns_of(CLOCK_MONOTONIC) + 5000000000LL;
  while ((o = ns_of(other)) >= 0 && o < 10000000 && ns_of(CLOCK_MONOTONIC) < deadline) {
    usleep(10000);
  }
  int64_t own = ns_of(CLOCK_THREAD_CPUTIME_ID);
  int64_t live = ns_of(CLOCK_PROCESS_CPUTIME_ID);
  CHECK(live >= own + o);
  stop = 1;
  pthread_join(th, NULL);
  CHECK(o >= 10000000 && res == 1);
  // Exiting transfers the thread's time to the process's dead-thread
  // accounting; the process clock must retain all of the live total.
  CHECK(ns_of(CLOCK_PROCESS_CPUTIME_ID) >= live);
  // A thread that exited has no clock.
  CHECK(syscall(SYS_clock_getres, other, &r) == -1 && errno == EINVAL);

  // VIRT is tick-based; which 3 and ids of no process or thread are
  // invalid.
  clockid_t virt = CPU_CLOCK(0, 4 | 1);
  CHECK(ns_of(virt) >= 0);
  CHECK(syscall(SYS_clock_getres, virt, &r) == 0 && r.tv_nsec == TICK_NS);
  struct timespec ts;
  CHECK(gettime(CPU_CLOCK(0, 3), &ts) == -1 && errno == EINVAL);
  CHECK(gettime(CPU_CLOCK(0x3ffffff, 2), &ts) == -1 && errno == EINVAL);
  CHECK(gettime(CPU_CLOCK(0x3ffffff, 4 | 2), &ts) == -1 && errno == EINVAL);
}

static void process_clock_peer(void) {
  int ready[2], done[2];
  CHECK(pipe(ready) == 0 && pipe(done) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    close(ready[0]);
    close(done[1]);
    pthread_t th;
    stop = 0;
    CHECK(pthread_create(&th, NULL, spinner, NULL) == 0);
    clockid_t other;
    CHECK(pthread_getcpuclockid(th, &other) == 0);
    int64_t deadline = ns_of(CLOCK_MONOTONIC) + 5000000000LL;
    int64_t used;
    do {
      used = ns_of(other);
    } while (used < 10000000 && ns_of(CLOCK_MONOTONIC) < deadline);
    CHECK(used >= 10000000);
    stop = 1;
    CHECK(pthread_join(th, NULL) == 0);
    int64_t own = ns_of(CLOCK_PROCESS_CPUTIME_ID);
    CHECK(write(ready[1], &own, sizeof own) == sizeof own);
    char ack;
    CHECK(read(done[0], &ack, 1) == 1);
    _exit(0);
  }
  close(ready[1]);
  close(done[0]);
  int64_t reported;
  CHECK(read(ready[0], &reported, sizeof reported) == sizeof reported);
  clockid_t clock;
  CHECK(clock_getcpuclockid(child, &clock) == 0);
  CHECK(ns_of(clock) >= reported);
  CHECK(write(done[1], "r", 1) == 1);
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  close(ready[0]);
  close(done[1]);
}

static int64_t nsleep(clockid_t id, int flags, int64_t ns) {
  struct timespec req = {ns / 1000000000, ns % 1000000000};
  return syscall(SYS_clock_nanosleep, id, flags, &req, NULL) == 0 ? 0 : -errno;
}

static void nanosleep_clocks(void) {
  int64_t t0 = ns_of(CLOCK_MONOTONIC);
  CHECK(nsleep(CLOCK_MONOTONIC, 0, 10000000) == 0);
  CHECK(ns_of(CLOCK_MONOTONIC) - t0 >= 10000000);
  const clockid_t abs[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME, CLOCK_TAI_};
  for (unsigned i = 0; i < sizeof(abs) / sizeof(abs[0]); i++) {
    int64_t deadline = ns_of(abs[i]) + 10000000;
    CHECK(nsleep(abs[i], TIMER_ABSTIME, deadline) == 0);
    CHECK(ns_of(abs[i]) >= deadline);
  }
  CHECK(nsleep(CLOCK_MONOTONIC_RAW, 0, 1000) == -EOPNOTSUPP);
  CHECK(nsleep(CLOCK_MONOTONIC_COARSE, 0, 1000) == -EOPNOTSUPP);
  CHECK(nsleep(CLOCK_THREAD_CPUTIME_ID, 0, 1000) == -EINVAL);
  CHECK(nsleep(100, 0, 1000) == -EINVAL);
}

static void timerfd_clocks(void) {
  int fd = timerfd_create(CLOCK_BOOTTIME, 0);
  CHECK(fd >= 0);
  int64_t deadline = ns_of(CLOCK_BOOTTIME) + 20000000;
  struct itimerspec its = {.it_value = {deadline / 1000000000, deadline % 1000000000}};
  CHECK(timerfd_settime(fd, TFD_TIMER_ABSTIME, &its, NULL) == 0);
  uint64_t n = 0;
  CHECK(read(fd, &n, 8) == 8 && n == 1);
  CHECK(ns_of(CLOCK_BOOTTIME) >= deadline);
  close(fd);
  CHECK(timerfd_create(CLOCK_TAI_, 0) == -1 && errno == EINVAL);
  CHECK(timerfd_create(CLOCK_MONOTONIC_RAW, 0) == -1 && errno == EINVAL);
}

// Alarm clocks need CAP_WAKE_ALARM.
static void alarm_capability(void) {
  int fd = timerfd_create(CLOCK_BOOTTIME_ALARM, 0);
  CHECK(fd >= 0);
  close(fd);
  FORK_OR_SKIP(p);
  if (p == 0) {
    struct __user_cap_header_struct h = {.version = _LINUX_CAPABILITY_VERSION_3};
    struct __user_cap_data_struct d[2] = {{0}};
    int ok = syscall(SYS_capset, &h, d) == 0 &&
             timerfd_create(CLOCK_BOOTTIME_ALARM, 0) == -1 && errno == EPERM &&
             nsleep(CLOCK_REALTIME_ALARM, 0, 1000) == -EPERM &&
             timerfd_create(CLOCK_BOOTTIME, 0) >= 0;
    _exit(ok ? 0 : 1);
  }
  int st;
  CHECK(waitpid(p, &st, 0) == p && WIFEXITED(st) && WEXITSTATUS(st) == 0);
}

static int64_t vdso_ns(clockid_t id) {
  struct timespec ts;
  if (clock_gettime(id, &ts) != 0) return -errno;
  return ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

// bionic's clock_gettime, clock_getres and gettimeofday go through the
// vDSO: each agrees with the syscall, served clock or not.
static void vdso(void) {
  CHECK(getauxval(AT_SYSINFO_EHDR) != 0);
  const clockid_t ids[] = {CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_MONOTONIC_RAW,
                           CLOCK_REALTIME_COARSE, CLOCK_MONOTONIC_COARSE, CLOCK_BOOTTIME,
                           CLOCK_REALTIME_ALARM, CLOCK_BOOTTIME_ALARM, CLOCK_TAI_};
  // The wall clock may be slewed between reads; allow it a microsecond.
  for (unsigned i = 0; i < sizeof(ids) / sizeof(ids[0]); i++) {
    int slack = ids[i] == CLOCK_MONOTONIC || ids[i] == CLOCK_MONOTONIC_RAW ||
                        ids[i] == CLOCK_MONOTONIC_COARSE || ids[i] == CLOCK_BOOTTIME ||
                        ids[i] == CLOCK_BOOTTIME_ALARM
                    ? 0
                    : 1000;
    int64_t before = ns_of(ids[i]), t = vdso_ns(ids[i]), after = ns_of(ids[i]);
    CHECK(before - slack <= t && t <= after + slack);
  }
  CHECK(vdso_ns(CLOCK_THREAD_CPUTIME_ID) > 0);
  CHECK(vdso_ns(10) == -EINVAL && vdso_ns(12) == -EINVAL && vdso_ns(-100) == -EINVAL);
  for (clockid_t id = -1; id <= 12; id++) {
    struct timespec a = {7, 7}, b = {7, 7};
    int ra = syscall(SYS_clock_getres, id, &a) == 0 ? 0 : -errno;
    int rb = clock_getres(id, &b) == 0 ? 0 : -errno;
    CHECK(ra == rb && a.tv_sec == b.tv_sec && a.tv_nsec == b.tv_nsec);
  }
  CHECK(clock_getres(CLOCK_MONOTONIC, NULL) == 0);
  // Interleaved, the two paths never go back.
  int64_t last = ns_of(CLOCK_MONOTONIC);
  for (int k = 0; k < 100000; k++) {
    int64_t t = k & 1 ? ns_of(CLOCK_MONOTONIC) : vdso_ns(CLOCK_MONOTONIC);
    CHECK(t >= last);
    last = t;
  }
  struct timeval tv;
  struct timezone tz = {.tz_minuteswest = 99, .tz_dsttime = 99};
  int64_t before = ns_of(CLOCK_REALTIME) / 1000;
  CHECK(gettimeofday(&tv, &tz) == 0);
  int64_t after = ns_of(CLOCK_REALTIME) / 1000, us = tv.tv_sec * 1000000LL + tv.tv_usec;
  CHECK(before - 1 <= us && us <= after + 1 && tv.tv_usec < 1000000);
  CHECK(tz.tz_minuteswest == 0 && tz.tz_dsttime == 0);
  CHECK(gettimeofday(NULL, NULL) == 0);
  // /proc/self/maps names it, as Linux does.
  FILE* f = fopen("/proc/self/maps", "r");
  CHECK(f != NULL);
  char line[512];
  int data = 0, code = 0;
  while (fgets(line, sizeof(line), f)) {
    data += strstr(line, " r--p ") && strstr(line, "[vvar]") != NULL;
    code += strstr(line, " r-xp ") && strstr(line, "[vdso]") != NULL;
  }
  fclose(f);
  CHECK(data == 1 && code == 1);
}

// Not a check: what a clock read costs through the syscall and through
// bionic (the vDSO).
static void cost(void) {
  const int n = 200000;
  struct timespec ts;
  int64_t t0 = ns_of(CLOCK_MONOTONIC);
  for (int k = 0; k < n; k++) gettime(CLOCK_MONOTONIC, &ts);
  int64_t t1 = ns_of(CLOCK_MONOTONIC);
  for (int k = 0; k < n; k++) clock_gettime(CLOCK_MONOTONIC, &ts);
  int64_t t2 = ns_of(CLOCK_MONOTONIC);
  printf("clock_gettime: syscall %lld ns, bionic %lld ns\n", (long long)((t1 - t0) / n),
         (long long)((t2 - t1) / n));
}

// The wall clock is the host's: every way to set it checks its arguments and
// then answers EPERM, and reading its discipline needs no privilege.
static void setting(void) {
  struct timespec ts = {1700000000, 0}, bad = {0, 1000000000};
#define SET(id, t) syscall(SYS_clock_settime, id, t)
  CHECK(SET(CLOCK_REALTIME, &ts) == -1 && errno == EPERM);
  CHECK(SET(CLOCK_REALTIME, &bad) == -1 && errno == EINVAL);
  bad = (struct timespec){-1, 0};
  CHECK(SET(CLOCK_REALTIME, &bad) == -1 && errno == EINVAL);
  CHECK(SET(CLOCK_REALTIME, (void*)1) == -1 && errno == EFAULT);
  const clockid_t fixed[] = {CLOCK_MONOTONIC, CLOCK_BOOTTIME, CLOCK_REALTIME_COARSE,
                             CLOCK_PROCESS_CPUTIME_ID, CLOCK_TAI_, 100};
  for (unsigned i = 0; i < sizeof(fixed) / sizeof(fixed[0]); i++) {
    CHECK(SET(fixed[i], &ts) == -1 && errno == EINVAL);
  }
  CHECK(SET(CPU_CLOCK(getpid(), 2), &ts) == -1 && errno == EPERM);

  struct timeval tv = {1700000000, 0}, over = {0, 1000001};
  struct timezone tz = {0, 0};
  CHECK(syscall(SYS_settimeofday, &tv, NULL) == -1 && errno == EPERM);
  CHECK(syscall(SYS_settimeofday, NULL, &tz) == -1 && errno == EPERM);
  CHECK(syscall(SYS_settimeofday, &over, NULL) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_settimeofday, (void*)1, NULL) == -1 && errno == EFAULT);

  struct timex t;
  memset(&t, 0, sizeof(t));
  int state = syscall(SYS_adjtimex, &t);
  CHECK(state >= TIME_OK && state <= TIME_ERROR && t.tick == 10000 && t.tolerance > 0);
  int64_t unit = t.status & STA_NANO ? 1 : 1000;
  int64_t told = t.time.tv_sec * 1000000000LL + t.time.tv_usec * unit;
  CHECK(llabs(ns_of(CLOCK_REALTIME) - told) < 1000000000);
  CHECK(syscall(SYS_clock_adjtime, CLOCK_REALTIME, &t) == state);
  CHECK(syscall(SYS_clock_adjtime, CLOCK_MONOTONIC, &t) == -1 && errno == EOPNOTSUPP);
  CHECK(syscall(SYS_clock_adjtime, 100, &t) == -1 && errno == EINVAL);
  t.modes = ADJ_OFFSET_SS_READ;
  CHECK(syscall(SYS_adjtimex, &t) == state && t.offset == 0);
  t.modes = ADJ_TICK;
  CHECK(syscall(SYS_adjtimex, &t) == -1 && errno == EPERM);
  t.modes = 0x8000;
  CHECK(syscall(SYS_adjtimex, &t) == -1 && errno == EINVAL);
  CHECK(syscall(SYS_adjtimex, (void*)1) == -1 && errno == EFAULT);
}

int main(void) {
  RUN(getres);
  RUN(resolution);
  RUN(order);
  RUN(uptime);
  RUN(cpu_clocks);
  RUN(process_clock_peer);
  RUN(nanosleep_clocks);
  RUN(timerfd_clocks);
  RUN(alarm_capability);
  RUN(setting);
  RUN(vdso);
  cost();
  DONE();
}
