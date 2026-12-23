// Latency measurements.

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
