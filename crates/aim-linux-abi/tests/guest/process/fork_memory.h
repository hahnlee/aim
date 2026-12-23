// Memory across fork.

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
