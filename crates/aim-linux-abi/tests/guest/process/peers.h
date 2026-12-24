// What one process sees of and may do to another.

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

// Signals to a stopped peer (signal(7), tgkill(2)): the send returns at
// once, whether or not the peer was signalled before; they stay pending in
// order until SIGCONT, and SIGKILL ends the peer without one.
static void on_stopped_signal(int sig, siginfo_t* si, void* uc) {
  (void)uc;
  int r[4] = {sig, si->si_code, si->si_value.sival_int, gettid()};
  write(stop_kill_out, r, sizeof(r));
}
static void stopped_peer_sends(pid_t child, pid_t tid, int out, int base) {
  int st;
  CHECK(kill(child, SIGSTOP) == 0, "SIGSTOP: errno %d", errno);
  CHECK(waitpid(child, &st, WUNTRACED) == child && WIFSTOPPED(st), "stopped: %#x", st);
  struct timespec from, to;
  clock_gettime(CLOCK_MONOTONIC, &from);
  for (int i = 0; i < 3; i++)
    CHECK(sigqueue(child, SIGRTMIN + 1, (union sigval){.sival_int = base + i}) == 0,
          "sigqueue: errno %d", errno);
  CHECK(syscall(SYS_tgkill, child, tid, SIGRTMIN + 2) == 0, "tgkill: errno %d", errno);
  clock_gettime(CLOCK_MONOTONIC, &to);
  long ms = (to.tv_sec - from.tv_sec) * 1000 + (to.tv_nsec - from.tv_nsec) / 1000000;
  CHECK(ms < 1000, "sends took %ld ms", ms);
  struct pollfd p = {.fd = out, .events = POLLIN};
  CHECK(poll(&p, 1, 100) == 0, "delivered while stopped");
  CHECK(kill(child, SIGCONT) == 0, "SIGCONT: errno %d", errno);
  int queued = 0, directed = 0;
  for (int i = 0; i < 4; i++) {
    int r[4];
    CHECK(read(out, r, sizeof(r)) == sizeof(r), "handled");
    if (r[0] == SIGRTMIN + 1) {
      CHECK(r[1] == SI_QUEUE && r[2] == base + queued, "code %d value %d, sent %d", r[1], r[2],
            base + queued);
      queued++;
    } else {
      CHECK(r[0] == SIGRTMIN + 2 && r[1] == SI_TKILL && r[3] == tid, "got %d code %d on %d", r[0],
            r[1], r[3]);
      directed++;
    }
  }
  CHECK(queued == 3 && directed == 1, "queued %d directed %d", queued, directed);
}
static void peer_stopped_signals(void) {
  int out[2];
  CHECK(pipe(out) == 0, "pipe");
  pid_t child = fork();
  CHECK(child >= 0, "fork");
  if (child == 0) {
    close(out[0]);
    stop_kill_out = out[1];
    struct sigaction sa = {.sa_sigaction = on_stopped_signal, .sa_flags = SA_SIGINFO};
    // One handler at a time, so that the order is the queue's.
    sigfillset(&sa.sa_mask);
    sigaction(SIGRTMIN + 1, &sa, NULL);
    sigaction(SIGRTMIN + 2, &sa, NULL);
    pthread_t t;
    if (pthread_create(&t, NULL, stop_kill_worker, NULL) != 0) _exit(9);
    // The queued signals are the worker's alone, which takes them in order.
    sigset_t rt;
    sigemptyset(&rt);
    sigaddset(&rt, SIGRTMIN + 1);
    pthread_sigmask(SIG_BLOCK, &rt, NULL);
    pthread_join(t, NULL);
  }
  close(out[1]);
  pid_t tid;
  CHECK(read(out[0], &tid, sizeof(tid)) == sizeof(tid) && tid != child, "worker tid %d", tid);
  usleep(50000);
  stopped_peer_sends(child, tid, out[0], 10);
  CHECK(syscall(SYS_tgkill, child, tid, SIGRTMIN + 2) == 0, "tgkill: errno %d", errno);
  int r[4];
  CHECK(read(out[0], r, sizeof(r)) == sizeof(r) && r[0] == SIGRTMIN + 2, "handled");
  stopped_peer_sends(child, tid, out[0], 20);
  close(out[0]);
  int st;
  CHECK(kill(child, SIGSTOP) == 0, "SIGSTOP: errno %d", errno);
  CHECK(waitpid(child, &st, WUNTRACED) == child && WIFSTOPPED(st), "stopped: %#x", st);
  CHECK(syscall(SYS_tgkill, child, tid, SIGSTOP) == 0, "tgkill SIGSTOP: errno %d", errno);
  CHECK(syscall(SYS_tgkill, child, tid, SIGKILL) == 0, "tgkill SIGKILL: errno %d", errno);
  CHECK(waitpid(child, &st, 0) == child, "waitpid: errno %d", errno);
  CHECK(WIFSIGNALED(st) && WTERMSIG(st) == SIGKILL, "status %#x", st);
  printf("ok peer_stopped_signals\n");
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
