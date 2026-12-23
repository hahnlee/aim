// A process's recorded identity and pid namespace.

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
