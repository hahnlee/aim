// Forks while other threads wait, and in a multithreaded process.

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
      CHECK(read(STDIN_FILENO, &byte, 1) == 1 && byte == 'a' + i, "inherited file");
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
    CHECK(lseek(STDIN_FILENO, 0, SEEK_CUR) == i + 1, "shared file offset");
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
