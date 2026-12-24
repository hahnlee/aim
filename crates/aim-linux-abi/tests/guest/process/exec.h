// vfork, exec and the descriptors they keep.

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

// Another process of the namespace signals its init (this process, the first
// of its run) with the sender's siginfo, and for an O_ASYNC file only it
// still holds.
static siginfo_t init_take(int sig) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  siginfo_t info = {0};
  struct timespec wait = {2, 0};
  CHECK(sigtimedwait(&set, &info, &wait) == sig, "signal %d", sig);
  return info;
}

static void init_siginfo(void) {
  int sigs[] = {SIGUSR1, SIGRTMIN + 3, SIGIO, SIGSEGV};
  sigset_t set;
  sigfillset(&set);
  CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0, "block");
  pid_t me = getpid();
  for (int i = 0; i < 4; i++) {
    int codes[] = {SI_USER, SI_QUEUE, SI_TKILL};
    for (int how = 0; how < 3; how++) {
      pid_t child = fork();
      if (child == 0) {
        union sigval value = {.sival_int = 42};
        _exit(how == 0   ? kill(me, sigs[i])
              : how == 1 ? sigqueue(me, sigs[i], value)
                         : syscall(SYS_tgkill, me, me, sigs[i]));
      }
      int st;
      CHECK(waitpid(child, &st, 0) == child && st == 0, "signal %d, %d: %#x", sigs[i], how, st);
      siginfo_t info = init_take(sigs[i]);
      CHECK(info.si_code == codes[how] && info.si_pid == child &&
                (how != 1 || info.si_value.sival_int == 42),
            "signal %d, %d: code %d pid %d", sigs[i], how, info.si_code, info.si_pid);
    }
  }
  int sv[2], sig = SIGRTMIN + 5;
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && fcntl(sv[0], F_SETOWN, me) == 0 &&
            fcntl(sv[0], F_SETSIG, sig) == 0 && fcntl(sv[0], F_SETFL, O_ASYNC) == 0,
        "fasync");
  int fd = sv[0], ready[2];
  CHECK(pipe(ready) == 0, "pipe");
  pid_t child = fork();
  if (child == 0) {
    close(sv[1]);
    write(ready[1], "x", 1);
    pause();
  }
  char c;
  CHECK(read(ready[0], &c, 1) == 1 && close(sv[0]) == 0, "child holds the file");
  CHECK(write(sv[1], "x", 1) == 1, "write");
  siginfo_t info;
  do info = init_take(sig);
  while (info.si_code != POLL_IN);
  CHECK(info.si_fd == fd, "fd %d", info.si_fd);
  kill(child, SIGKILL);
  waitpid(child, NULL, 0);
  puts("ok init_siginfo");
}

// What a host exec (one a POSIX timer forces) hands to the new image: an
// O_ASYNC socket with its owner and unread data, a listener and a file's
// offset. The fds are at 512 to 515.
static void host_exec_fds(void) {
  struct sigevent ev = {.sigev_notify = SIGEV_NONE};
  timer_t timer;
  CHECK(!timer_create(CLOCK_MONOTONIC, &ev, &timer), "exec timer");
  int sig = SIGRTMIN + 5, sv[2], tcp = socket(AF_INET, SOCK_STREAM, 0);
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, sig);
  CHECK(sigprocmask(SIG_BLOCK, &set, NULL) == 0, "block");
  struct sockaddr_in any = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  CHECK(bind(tcp, (struct sockaddr*)&any, sizeof(any)) == 0 && listen(tcp, 1) == 0, "listen");
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && write(sv[1], "kept", 4) == 4, "socketpair");
  int file = open("/data/local/tmp/host-exec-fds", O_RDWR | O_CREAT | O_TRUNC, 0600);
  CHECK(write(file, "offset", 6) == 6 && lseek(file, 3, SEEK_SET) == 3, "file");
  int fds[] = {sv[0], sv[1], tcp, file};
  for (int i = 0; i < 4; i++) CHECK(dup2(fds[i], 512 + i) == 512 + i && close(fds[i]) == 0, "dup2");
  CHECK(fcntl(512, F_SETOWN, getpid()) == 0 && fcntl(512, F_SETSIG, sig) == 0 &&
            fcntl(512, F_SETFL, O_ASYNC) == 0,
        "fasync");
  execl(self_path, "fds-exec", NULL);
  CHECK(0, "exec");
}

static void host_exec_fds_restored(void) {
  char buf[8] = {0};
  CHECK(read(512, buf, sizeof(buf)) == 4 && !memcmp(buf, "kept", 4), "unread data");
  CHECK(fcntl(512, F_GETOWN) == getpid() && fcntl(512, F_GETSIG) == SIGRTMIN + 5 &&
            (fcntl(512, F_GETFL) & O_ASYNC),
        "fasync state");
  while (fasync_signals(SIGRTMIN + 5, 512) > 0) {}
  CHECK(write(513, "x", 1) == 1, "write");
  int signals = fasync_signals(SIGRTMIN + 5, 512);
  CHECK(signals == 1, "signals %d", signals);
  struct sockaddr_in to;
  socklen_t len = sizeof(to);
  int client = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(getsockname(514, (struct sockaddr*)&to, &len) == 0 &&
            connect(client, (struct sockaddr*)&to, len) == 0 && accept(514, NULL, NULL) >= 0,
        "listener");
  CHECK(read(515, buf, sizeof(buf)) == 3 && !memcmp(buf, "set", 3), "file offset");
  unlink("/data/local/tmp/host-exec-fds");
  puts("ok host_exec_fds");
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
