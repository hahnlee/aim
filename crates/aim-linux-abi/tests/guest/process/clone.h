// clone and the state its sharing flags keep or copy.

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
