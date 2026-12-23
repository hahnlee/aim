// Signal delivery, alternate stacks and signal waits.

static void usr1_handler(int sig, siginfo_t *si, void *uc) {
  (void)uc;
  char probe;
  atomic_store(&on_altstack, &probe >= alt_base && &probe < alt_base + alt_size);
  atomic_store(&handled_code, si->si_code);
  atomic_store(&handled_tid, gettid());
  atomic_store(&handled_sig, sig);
}

static _Atomic int spinner_ready;
static void *spinner(void *arg) {
  (void)arg;
  stack_t ss = {.ss_sp = alt_base, .ss_size = alt_size, .ss_flags = 0};
  sigaltstack(&ss, NULL);
  atomic_store(&spinner_ready, 1);
  volatile uint64_t n = 0;
  while (!atomic_load(&handled_sig)) n++;  // pure guest code: no syscalls
  return NULL;
}

static void test_pthread_kill_onstack(void) {
  const char *t = "pthread_kill_sa_onstack";
  alt_base = mmap(NULL, alt_size, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  struct sigaction sa = {0};
  sa.sa_sigaction = usr1_handler;
  sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
  CHECK(t, sigaction(SIGUSR1, &sa, NULL) == 0, "sigaction");
  atomic_store(&handled_sig, 0);
  pthread_t p;
  pthread_create(&p, NULL, spinner, NULL);
  while (!atomic_load(&spinner_ready)) sched_yield();
  usleep(10000);
  pid_t target_tid = pthread_gettid_np(p);
  CHECK(t, pthread_kill(p, SIGUSR1) == 0, "pthread_kill");
  pthread_join(p, NULL);
  CHECK(t, atomic_load(&handled_sig) == SIGUSR1, "signal %d", atomic_load(&handled_sig));
  CHECK(t, atomic_load(&handled_code) == SI_TKILL, "si_code %d", atomic_load(&handled_code));
  CHECK(t, atomic_load(&handled_tid) == target_tid, "ran on tid %d, want %d", atomic_load(&handled_tid), target_tid);
  CHECK(t, atomic_load(&on_altstack), "handler did not run on the alternate stack");
  printf("ok %s\n", t);
}

static sigjmp_buf jb;
static void *volatile fault_addr;
static volatile uintptr_t context_addr;
static volatile int fault_code;
static void segv_handler(int sig, siginfo_t *si, void *uc) {
  (void)sig;
  context_addr = ((ucontext_t *)uc)->uc_mcontext.fault_address;
  fault_addr = si->si_addr;
  fault_code = si->si_code;
  siglongjmp(jb, 1);
}

static void test_null_deref_recovery(void) {
  const char *t = "null_deref_siglongjmp";
  struct sigaction sa = {0}, old;
  sa.sa_sigaction = segv_handler;
  sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
  sigaction(SIGSEGV, &sa, &old);
  volatile int *volatile np = (int *)8;
  if (sigsetjmp(jb, 1) == 0) {
    (void)*np;
    CHECK(t, 0, "no fault");
  }
  CHECK(t, fault_addr == (void *)8 && fault_code == SEGV_MAPERR, "si_addr %p si_code %d", fault_addr, fault_code);
  // A write to a read-only page: SEGV_ACCERR with the exact address.
  char *ro = mmap(NULL, 16384, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (sigsetjmp(jb, 1) == 0) {
    ((volatile char *)ro)[100] = 1;
    CHECK(t, 0, "no fault on a read-only page");
  }
  CHECK(t, fault_addr == ro + 100 && fault_code == SEGV_ACCERR, "si_addr %p (want %p) si_code %d", fault_addr, ro + 100,
        fault_code);
  uintptr_t plain = (uintptr_t)(ro + 100);
  uintptr_t tagged = plain | (0xabULL << 56);
  for (int expose = 0; expose < 2; expose++) {
    sa.sa_flags = SA_SIGINFO | SA_ONSTACK | (expose ? SA_EXPOSE_TAGBITS : 0);
    CHECK(t, sigaction(SIGSEGV, &sa, NULL) == 0, "tagged sigaction");
    if (sigsetjmp(jb, 1) == 0) {
      *(volatile char *)tagged = 1;
      CHECK(t, 0, "no tagged fault");
    }
    CHECK(t, fault_code == SEGV_ACCERR && context_addr == plain, "tagged fault context");
    CHECK(t, (uintptr_t)fault_addr == (expose ? tagged : plain), "tagged si_addr");
  }
  // The signal mask was restored by siglongjmp: the next fault is caught too.
  enum { N = 5000 };
  static uint64_t lat[N];
  for (int i = 0; i < N; i++) {
    uint64_t t0 = now_ns();
    if (sigsetjmp(jb, 1) == 0) (void)*np;
    lat[i] = now_ns() - t0;
  }
  report("sigsegv_siglongjmp_roundtrip", lat, N);
  sigaction(SIGSEGV, &old, NULL);
  void *base = (void *)((uintptr_t)ro | (0xabULL << 56));
  CHECK(t, syscall(SYS_mprotect, base, 16384, PROT_READ | PROT_WRITE) == 0, "tagged mprotect");
  *(volatile char *)ro = 42;
  CHECK(t, syscall(SYS_madvise, base, 16384, MADV_DONTNEED) == 0 && *(volatile char *)ro == 0, "tagged discard");
  CHECK(t, syscall(SYS_munmap, base, 16384) == 0, "tagged munmap");
  printf("ok %s\n", t);
}

static volatile uintptr_t scs_outer, scs_nested, scs_resumed;

static void scs_handler(int sig, siginfo_t *info, void *ctx) {
  (void)info;
  mcontext_t *mc = &((ucontext_t *)ctx)->uc_mcontext;
  if (sig == SIGSEGV) {
    scs_nested = mc->regs[18];
    mc->pc += 4;
  } else if (!scs_outer) {
    scs_outer = mc->regs[18];
    // A nested fault sees one shadow return address on the stack.
    __asm__ volatile("str x30, [x18], #8\nmov x0, #16\nldr x0, [x0]\nldr x30, [x18, #-8]!"
                     ::: "x0", "memory");
    mc->regs[18] += 8;
  } else {
    scs_resumed = mc->regs[18];
    mc->regs[18] = scs_outer;
  }
}

static void test_signal_scs(void) {
  const char *t = "signal_scs";
  struct sigaction sa = {0}, usr, segv;
  sa.sa_sigaction = scs_handler;
  sa.sa_flags = SA_SIGINFO;
  scs_outer = scs_nested = scs_resumed = 0;
  CHECK(t, sigaction(SIGUSR1, &sa, &usr) == 0, "install SIGUSR1");
  CHECK(t, sigaction(SIGSEGV, &sa, &segv) == 0, "install SIGSEGV");
  CHECK(t, raise(SIGUSR1) == 0 && raise(SIGUSR1) == 0, "raise");
  sigaction(SIGSEGV, &segv, NULL);
  sigaction(SIGUSR1, &usr, NULL);
  CHECK(t, scs_outer && scs_nested == scs_outer + 8, "nested x18");
  CHECK(t, scs_resumed == scs_outer + 8, "restored x18");
  printf("ok %s\n", t);
}

// Fault -> handler that fixes the pc in the ucontext -> rt_sigreturn resumes
// (ART's implicit null check path). The faulting load is 4 bytes; skip it.
static void skip_handler(int sig, siginfo_t *si, void *ucv) {
  (void)sig;
  (void)si;
  ucontext_t *uc = ucv;
  uc->uc_mcontext.pc += 4;
  uc->uc_mcontext.regs[0] = 0x600d;
}

static void test_sigreturn_resume(void) {
  const char *t = "fault_handler_sigreturn";
  struct sigaction sa = {0}, old;
  sa.sa_sigaction = skip_handler;
  sa.sa_flags = SA_SIGINFO;
  sigaction(SIGSEGV, &sa, &old);
  // x0 carries the pointer in and the result out of `ldr x0, [x0]`.
  uint64_t r;
  __asm__ volatile(
      "mov x0, #16\n"
      "ldr x0, [x0]\n"
      "mov %0, x0\n"
      : "=r"(r)
      :
      : "x0", "memory");
  CHECK(t, r == 0x600d, "resumed with x0=%#llx", (unsigned long long)r);
  enum { N = 5000 };
  static uint64_t lat[N];
  for (int i = 0; i < N; i++) {
    uint64_t t0 = now_ns();
    __asm__ volatile("mov x0, #16\nldr x0, [x0]\n" ::: "x0", "memory");
    lat[i] = now_ns() - t0;
  }
  report("sigsegv_handler_sigreturn_roundtrip", lat, N);
  sigaction(SIGSEGV, &old, NULL);
  printf("ok %s\n", t);
}

static _Atomic int usr2_count;
static void usr2_handler(int sig) {
  (void)sig;
  atomic_fetch_add(&usr2_count, 1);
}

static void test_raise_latency(void) {
  const char *t = "raise";
  signal(SIGUSR2, usr2_handler);
  enum { N = 10000 };
  static uint64_t lat[N];
  for (int i = 0; i < N; i++) {
    uint64_t t0 = now_ns();
    raise(SIGUSR2);
    lat[i] = now_ns() - t0;
  }
  CHECK(t, atomic_load(&usr2_count) == N, "%d handler runs", atomic_load(&usr2_count));
  report("raise_to_handler_return", lat, N);
  printf("ok %s\n", t);
}

// Cross-thread asynchronous delivery latency: tgkill -> handler on a thread
// spinning in guest code.
static _Atomic uint64_t delivered_at;
static void stamp_handler(int sig) {
  (void)sig;
  atomic_store(&delivered_at, now_ns());
}
static _Atomic int stamp_stop;
static void *stamp_spinner(void *arg) {
  (void)arg;
  while (!atomic_load(&stamp_stop)) {
  }
  return NULL;
}

static void test_async_latency(void) {
  const char *t = "async_signal";
  signal(SIGRTMIN + 3, stamp_handler);  // a real-time signal Darwin does not have
  pthread_t p;
  pthread_create(&p, NULL, stamp_spinner, NULL);
  usleep(10000);
  enum { N = 2000 };
  static uint64_t lat[N];
  for (int i = 0; i < N; i++) {
    atomic_store(&delivered_at, 0);
    uint64_t t0 = now_ns();
    pthread_kill(p, SIGRTMIN + 3);
    while (atomic_load(&delivered_at) == 0) {
    }
    lat[i] = atomic_load(&delivered_at) - t0;
  }
  atomic_store(&stamp_stop, 1);
  pthread_join(p, NULL);
  report("tgkill_to_handler_on_spinning_thread", lat, N);
  printf("ok %s\n", t);
}

// Signals landing anywhere in the syscall path (guest code, stub, lean and
// full paths) must leave every register as it was: the handler clobbers
// caller-saved and vector registers, the frame restores them.
static _Atomic uint64_t storm_hits[3];
static void clobber_handler(int sig) {
  atomic_fetch_add(&storm_hits[sig == SIGUSR1 ? 0 : sig == SIGUSR2 ? 1 : 2], 1);
  __asm__ volatile(
      "movi v0.16b, #0x55\n movi v8.16b, #0x55\n movi v16.16b, #0x55\n movi v31.16b, #0x55\n"
      "mov x9, #0x5555\n mov x15, #0x5555\n cmp x9, x9\n" ::
          : "x9", "x15", "v0", "v8", "v16", "v31", "cc");
}

// One syscall with known values in the registers the kernel preserves.
// Returns a bitmask of registers that changed.
static uint64_t storm_iter(uint64_t nr) {
  uint64_t bad;
  __asm__ volatile(
      "mov x19, #0x191\n mov x20, #0x202\n mov x28, #0x282\n"
      "mov x9, #0x090\n mov x15, #0x151\n mov x1, #0\n mov x2, #0\n"
      "fmov d8, x19\n fmov d16, x20\n fmov d31, x28\n dup v0.2d, x9\n"
      "mov x0, #0\n mov x8, %1\n cmp x8, x8\n"  // Z and C set
      "svc #0\n"
      "cset x10, eq\n cset x11, hs\n and x10, x10, x11\n eor %0, x10, #1\n"
      "cmp x19, #0x191\n cset x10, ne\n orr %0, %0, x10, lsl #1\n"
      "cmp x20, #0x202\n cset x10, ne\n orr %0, %0, x10, lsl #2\n"
      "cmp x28, #0x282\n cset x10, ne\n orr %0, %0, x10, lsl #3\n"
      "cmp x9, #0x090\n cset x10, ne\n orr %0, %0, x10, lsl #4\n"
      "cmp x15, #0x151\n cset x10, ne\n orr %0, %0, x10, lsl #5\n"
      "fmov x11, d8\n cmp x11, #0x191\n cset x10, ne\n orr %0, %0, x10, lsl #6\n"
      "fmov x11, d16\n cmp x11, #0x202\n cset x10, ne\n orr %0, %0, x10, lsl #7\n"
      "fmov x11, d31\n cmp x11, #0x282\n cset x10, ne\n orr %0, %0, x10, lsl #8\n"
      "mov x11, v0.d[1]\n cmp x11, #0x090\n cset x10, ne\n orr %0, %0, x10, lsl #9\n"
      : "=&r"(bad)
      : "r"(nr)
      : "x0", "x1", "x2", "x8", "x9", "x10", "x11", "x15", "x19", "x20", "x28", "v0", "v8", "v16", "v31", "cc",
        "memory");
  return bad;
}

static _Atomic int storm_done;
static void *stormer(void *arg) {
  uint64_t *bad = arg;
  // getpid (lean path), sched_getscheduler(0) (full path). Stay alive
  // until the sender has finished and the real-time queue has drained.
  for (uint64_t i = 0; i < 200000 || !atomic_load(&storm_done); i++)
    *bad |= storm_iter(i & 1 ? SYS_getpid : SYS_sched_getscheduler);
  return NULL;
}

static void run_signal_storm(const char *t, int delayed_sender) {
  CHECK(t, signal(SIGUSR2, clobber_handler) != SIG_ERR, "SIGUSR2 handler");
  CHECK(t, signal(SIGRTMIN + 4, clobber_handler) != SIG_ERR, "real-time handler");
  atomic_store(&storm_hits[1], 0);
  atomic_store(&storm_hits[2], 0);
  atomic_store(&storm_done, 0);
  uint64_t bad = 0;
  pthread_t p;
  CHECK(t, pthread_create(&p, NULL, stormer, &bad) == 0, "create");
  // Reproduce sender starvation under host load: the old fixed-lifetime
  // receiver finished before the sender ran, failing even with zero sends.
  if (delayed_sender) usleep(50000);
  enum { N = 256 };
  int sent[2] = {0}, error = 0;
  for (int i = 0; i < 2 * N; i++) {
    int kind = i & 1;
    error = pthread_kill(p, kind ? SIGRTMIN + 4 : SIGUSR2);
    if (error) break;
    sent[kind]++;
    for (volatile int k = 0; k < 500; k++) {
    }
  }
  uint64_t deadline = now_ns() + 30000000000ull;
  while ((atomic_load(&storm_hits[2]) < (uint64_t)sent[1] || !atomic_load(&storm_hits[1])) && now_ns() < deadline)
    sched_yield();
  atomic_store(&storm_done, 1);
  int joined = pthread_join(p, NULL);
  uint64_t standard = atomic_load(&storm_hits[1]), realtime = atomic_load(&storm_hits[2]);
  printf("storm: standard %d sent, %llu handled; real-time %d sent, %llu handled\n",
         sent[0], (unsigned long long)standard, sent[1], (unsigned long long)realtime);
  CHECK(t, !error && !joined, "send error %d, join error %d", error, joined);
  CHECK(t, bad == 0, "registers changed across syscalls (bitmask %#llx)", (unsigned long long)bad);
  // signal(7), Queueing and delivery semantics: standard signals coalesce
  // while pending; every successfully sent real-time signal must arrive.
  CHECK(t, standard >= 1 && standard <= (uint64_t)sent[0], "standard handler runs %llu", (unsigned long long)standard);
  CHECK(t, realtime == (uint64_t)sent[1], "real-time handler runs %llu, expected %d", (unsigned long long)realtime, sent[1]);
  printf("ok %s\n", t);
}

static void test_signal_storm(void) {
  run_signal_storm("signal_storm", 0);
}

static void test_signal_storm_delayed(void) {
  run_signal_storm("signal_storm_delayed", 1);
}

// Force coalescing independently of scheduling, and check that distinct
// standard signals and repeated real-time signals retain their pending state.
// https://man7.org/linux/man-pages/man7/signal.7.html
static void test_signal_pending_storm(void) {
  const char *t = "signal_pending_storm";
  int signals[] = {SIGUSR1, SIGUSR2, SIGRTMIN + 4};
  sigset_t set, old;
  sigemptyset(&set);
  for (int i = 0; i < 3; i++) {
    CHECK(t, signal(signals[i], clobber_handler) != SIG_ERR, "handler %d", signals[i]);
    sigaddset(&set, signals[i]);
  }
  enum { ROUNDS = 32, N = 16 };
  for (int round = 0; round < ROUNDS; round++) {
    for (int i = 0; i < 3; i++) atomic_store(&storm_hits[i], 0);
    CHECK(t, pthread_sigmask(SIG_BLOCK, &set, &old) == 0, "block");
    int error = 0;
    for (int n = 0; n < N; n++)
      for (int i = 0; i < 3; i++) {
        int rc = pthread_kill(pthread_self(), signals[i]);
        if (rc) error = rc;
      }
    sigset_t pending;
    sigemptyset(&pending);
    int rc = sigpending(&pending);
    int present = rc == 0;
    for (int i = 0; i < 3; i++)
      present &= sigismember(&pending, signals[i]) == 1 && atomic_load(&storm_hits[i]) == 0;
    int unblocked = pthread_sigmask(SIG_SETMASK, &old, NULL);
    CHECK(t, !error && present && !unblocked, "round %d: send %d, pending %d, unblock %d", round, error, present, unblocked);
    uint64_t deadline = now_ns() + 30000000000ull;
    while (atomic_load(&storm_hits[2]) < N && now_ns() < deadline) sched_yield();
    CHECK(t, atomic_load(&storm_hits[0]) == 1 && atomic_load(&storm_hits[1]) == 1 && atomic_load(&storm_hits[2]) == N,
          "round %d: handlers %llu/%llu/%llu, expected 1/1/%d", round,
          (unsigned long long)atomic_load(&storm_hits[0]), (unsigned long long)atomic_load(&storm_hits[1]),
          (unsigned long long)atomic_load(&storm_hits[2]), N);
    CHECK(t, sigpending(&pending) == 0, "pending after delivery");
    for (int i = 0; i < 3; i++)
      CHECK(t, sigismember(&pending, signals[i]) == 0, "signal %d still pending", signals[i]);
  }
  printf("ok %s (%d rounds)\n", t, ROUNDS);
}

// Cost of a redirected syscall: lean path (getpid) and full path
// (prctl(PR_GET_DUMPABLE)), both carrying the signal exit check.
static void test_syscall_cost(void) {
  const char *t = "syscall_cost";
  enum { N = 1000000 };
  long nrs[2] = {SYS_getpid, SYS_prctl};
  const char *names[2] = {"svc_getpid_lean", "svc_prctl_get_dumpable_full"};
  for (int k = 0; k < 2; k++) {
    uint64_t t0 = now_ns();
    for (int i = 0; i < N; i++) {
      register long x8 __asm__("x8") = nrs[k];
      register long x0 __asm__("x0") = PR_GET_DUMPABLE;
      __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8) : "memory");
    }
    printf("lat %s %.1fns per call\n", names[k], (double)(now_ns() - t0) / N);
  }
  printf("ok %s\n", t);
}

// ART's SignalCatcher shape: SIGQUIT blocked everywhere, one thread waits.
static void *quit_sender(void *arg) {
  (void)arg;
  usleep(20000);
  kill(getpid(), SIGQUIT);
  return NULL;
}

static void test_sigwait(void) {
  const char *t = "sigwait_sigqueue";
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  sigaddset(&set, SIGRTMIN + 5);
  CHECK(t, pthread_sigmask(SIG_BLOCK, &set, NULL) == 0, "block");
  pthread_t p;
  pthread_create(&p, NULL, quit_sender, NULL);
  int sig = 0;
  CHECK(t, sigwait(&set, &sig) == 0 && sig == SIGQUIT, "sigwait got %d", sig);
  pthread_join(p, NULL);
  // Real-time signals queue, with their values, in order.
  for (int i = 0; i < 3; i++) {
    union sigval v = {.sival_int = 100 + i};
    CHECK(t, sigqueue(getpid(), SIGRTMIN + 5, v) == 0, "sigqueue %d: errno %d", i, errno);
  }
  sigset_t pend;
  sigpending(&pend);
  CHECK(t, sigismember(&pend, SIGRTMIN + 5), "sigpending");
  for (int i = 0; i < 3; i++) {
    siginfo_t si;
    struct timespec ts = {1, 0};
    CHECK(t, sigtimedwait(&set, &si, &ts) == SIGRTMIN + 5, "sigtimedwait %d: errno %d", i, errno);
    CHECK(t, si.si_value.sival_int == 100 + i && si.si_code == SI_QUEUE, "value %d code %d", si.si_value.sival_int,
          si.si_code);
  }
  struct timespec short_ts = {0, 5000000};
  CHECK(t, sigtimedwait(&set, NULL, &short_ts) == -1 && errno == EAGAIN, "empty queue: errno %d", errno);
  pthread_sigmask(SIG_UNBLOCK, &set, NULL);
  printf("ok %s\n", t);
}

// A consumed signal must not leave a host carrier racing the next guest
// fault (ART's implicit null checks use this same sigreturn path). The
// watchdog bounds each round, not the whole run: a lost signal or fault
// stalls one round forever, while a loaded host only slows every round
// (#2768: up to 25 s in all, at most 33 ms per round).
enum { WAIT_FAULT_ROUNDS = 4096, WAIT_FAULT_ROUND_SECONDS = 5 };
static _Atomic int wait_fault_ready, wait_fault_done, wait_fault_count;
extern char wait_fault_pc[], wait_fault_resume[];

static void wait_fault_handler(int sig, siginfo_t *si, void *arg) {
  (void)sig;
  ucontext_t *uc = arg;
  if (uc->uc_mcontext.pc != (uintptr_t)wait_fault_pc || si->si_addr != NULL) _exit(77);
  atomic_fetch_add(&wait_fault_count, 1);
  uc->uc_mcontext.pc = (uintptr_t)wait_fault_resume;
}

static void *wait_then_fault(void *arg) {
  (void)arg;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  for (int i = 1; i <= WAIT_FAULT_ROUNDS; i++) {
    atomic_store(&wait_fault_ready, i);
    int sig;
    if (sigwait(&set, &sig) || sig != SIGQUIT) _exit(78);
    __asm__ volatile("mov x9, #0\n.globl wait_fault_pc\nwait_fault_pc:\nldr x9, [x9]\n"
                     ".globl wait_fault_resume\nwait_fault_resume:" ::: "x9", "memory");
    atomic_store(&wait_fault_done, i);
  }
  return NULL;
}

static void test_sigwait_fault_race(void) {
  const char *t = "sigwait_fault_race";
  alarm(WAIT_FAULT_ROUND_SECONDS);
  struct sigaction sa = {.sa_sigaction = wait_fault_handler, .sa_flags = SA_SIGINFO}, old_action;
  CHECK(t, sigaction(SIGSEGV, &sa, &old_action) == 0, "sigaction");
  sigset_t set, old_mask;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  CHECK(t, pthread_sigmask(SIG_BLOCK, &set, &old_mask) == 0, "block");
  atomic_store(&wait_fault_ready, 0);
  atomic_store(&wait_fault_done, 0);
  atomic_store(&wait_fault_count, 0);
  pthread_t th;
  CHECK(t, pthread_create(&th, NULL, wait_then_fault, NULL) == 0, "create");
  for (int i = 1; i <= WAIT_FAULT_ROUNDS; i++) {
    alarm(WAIT_FAULT_ROUND_SECONDS);
    while (atomic_load(&wait_fault_ready) < i) sched_yield();
    usleep(10);
    CHECK(t, pthread_kill(th, SIGQUIT) == 0, "send");
    while (atomic_load(&wait_fault_done) < i) sched_yield();
  }
  CHECK(t, pthread_join(th, NULL) == 0, "join");
  CHECK(t, atomic_load(&wait_fault_count) == WAIT_FAULT_ROUNDS, "lost a synchronous fault");
  pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
  sigaction(SIGSEGV, &old_action, NULL);
  alarm(0);
  printf("ok %s (%d faults)\n", t, WAIT_FAULT_ROUNDS);
}

static void test_sigwait_bad_info(void) {
  const char *t = "sigwait_bad_info";
  struct sigaction sa = {.sa_handler = usr2_handler}, old_action;
  CHECK(t, sigaction(SIGUSR2, &sa, &old_action) == 0, "sigaction");
  sigset_t set, old_mask;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR2);
  CHECK(t, pthread_sigmask(SIG_BLOCK, &set, &old_mask) == 0, "block");
  atomic_store(&usr2_count, 0);
  CHECK(t, raise(SIGUSR2) == 0, "queue");
  struct timespec poll = {0, 0};
  long r = syscall(SYS_rt_sigtimedwait, &set, (void *)1, &poll, sizeof(set));
  CHECK(t, r == -1 && errno == EFAULT, "bad info: %ld errno %d", r, errno);
  CHECK(t, raise(SIGUSR2) == 0, "queue again");
  CHECK(t, pthread_sigmask(SIG_UNBLOCK, &set, NULL) == 0, "unblock");
  CHECK(t, atomic_load(&usr2_count) == 1, "wait state survived EFAULT");
  pthread_sigmask(SIG_SETMASK, &old_mask, NULL);
  sigaction(SIGUSR2, &old_action, NULL);
  printf("ok %s\n", t);
}

// Thread-directed blocked signals stay with their target, including before wait.
struct directed_wait {
  _Atomic int ready, release;
  pid_t tid;
  int signal, error;
  siginfo_t info;
};
static void *directed_quit_waiter(void *argument) {
  struct directed_wait *wait = argument;
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  sigaddset(&set, SIGUSR1);
  wait->tid = (pid_t)syscall(SYS_gettid);
  atomic_store(&wait->ready, 1);
  while (!atomic_load(&wait->release)) sched_yield();
  struct timespec timeout = {2, 0};
  wait->signal = sigtimedwait(&set, &wait->info, &timeout);
  wait->error = errno;
  return argument;
}
static void test_directed_sigquit_join(void) {
  const char *t = "directed_sigquit_join";
  sigset_t set, old;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  sigaddset(&set, SIGUSR1);
  CHECK(t, pthread_sigmask(SIG_BLOCK, &set, &old) == 0, "block");
  for (int queued = 0; queued < 2; queued++) {
    struct directed_wait target = {0}, competitor = {0};
    pthread_t a, b;
    int create_a = pthread_create(&a, NULL, directed_quit_waiter, &target);
    int create_b = pthread_create(&b, NULL, directed_quit_waiter, &competitor);
    if (create_a || create_b) {
      atomic_store(&target.release, 1);
      atomic_store(&competitor.release, 1);
      if (!create_a) pthread_join(a, NULL);
      if (!create_b) pthread_join(b, NULL);
      pthread_sigmask(SIG_SETMASK, &old, NULL);
      CHECK(t, 0, "create %d/%d", create_a, create_b);
    }
    while (!atomic_load(&target.ready) || !atomic_load(&competitor.ready)) sched_yield();
    atomic_store(&competitor.release, 1);
    if (!queued) {
      atomic_store(&target.release, 1);
      usleep(20000);
    }
    uint64_t start = now_ns();
    int send = pthread_kill(a, SIGQUIT);
    // A signal pending on the target must not become pending on the caller.
    struct timespec poll = {0, 0};
    int caller = sigtimedwait(&set, NULL, &poll), caller_error = errno;
    atomic_store(&target.release, 1);
    void *result = NULL;
    int joined = pthread_join(a, &result);
    uint64_t elapsed = now_ns() - start;
    int stop_competitor = pthread_kill(b, SIGUSR1);
    int joined_competitor = pthread_join(b, NULL);
    int valid = send == 0 && joined == 0 && result == &target &&
        target.signal == SIGQUIT && target.info.si_code == SI_TKILL &&
        target.info.si_pid == getpid() && target.info.si_uid == getuid() &&
        target.tid != competitor.tid && caller == -1 && caller_error == EAGAIN &&
        stop_competitor == 0 && joined_competitor == 0 && competitor.signal == SIGUSR1 &&
        competitor.info.si_code == SI_TKILL && competitor.info.si_pid == getpid();
    if (!valid) {
      pthread_sigmask(SIG_SETMASK, &old, NULL);
      CHECK(t, 0, "phase %d send %d join %d target %d/%d code %d pid %d caller %d/%d competitor %d/%d elapsed %llu",
          queued, send, joined, target.signal, target.error, target.info.si_code,
          target.info.si_pid, caller, caller_error, competitor.signal, competitor.error,
          (unsigned long long)elapsed);
    }
    printf("ok %s %s tid=%d sender=%d join_ns=%llu\n", t,
        queued ? "queued-before-wait" : "after-wait-ready", target.tid,
        target.info.si_pid, (unsigned long long)elapsed);
  }
  pthread_sigmask(SIG_SETMASK, &old, NULL);
}

static _Atomic int sus_hits;
static void sus_handler(int sig) {
  (void)sig;
  atomic_fetch_add(&sus_hits, 1);
}
static void *sus_sender(void *arg) {
  usleep(20000);
  pthread_kill(*(pthread_t *)arg, SIGUSR2);
  return NULL;
}

static void test_sigsuspend(void) {
  const char *t = "sigsuspend";
  signal(SIGUSR2, sus_handler);
  sigset_t block, old, wait_mask;
  sigemptyset(&block);
  sigaddset(&block, SIGUSR2);
  pthread_sigmask(SIG_BLOCK, &block, &old);
  pthread_t self = pthread_self(), p;
  pthread_create(&p, NULL, sus_sender, &self);
  sigemptyset(&wait_mask);
  int r = sigsuspend(&wait_mask);
  CHECK(t, r == -1 && errno == EINTR && atomic_load(&sus_hits) == 1, "r=%d errno=%d hits=%d", r, errno,
        atomic_load(&sus_hits));
  sigset_t now;
  pthread_sigmask(SIG_SETMASK, NULL, &now);
  CHECK(t, sigismember(&now, SIGUSR2), "mask not restored after sigsuspend");
  pthread_join(p, NULL);
  pthread_sigmask(SIG_SETMASK, &old, NULL);
  printf("ok %s\n", t);
}

// SA_RESTART: a read blocked on a pipe survives a handled signal; without
// it, the read fails with EINTR.
static int pipe_fds[2];
static _Atomic int restart_hits;
static void restart_handler(int sig) {
  (void)sig;
  atomic_fetch_add(&restart_hits, 1);
}
static void *reader(void *arg) {
  (void)arg;
  char c;
  ssize_t n = read(pipe_fds[0], &c, 1);
  return (void *)(intptr_t)(n == 1 ? c : -errno);
}

static void test_sa_restart(void) {
  const char *t = "sa_restart";
  for (int restart = 1; restart >= 0; restart--) {
    struct sigaction sa = {0};
    sa.sa_handler = restart_handler;
    sa.sa_flags = restart ? SA_RESTART : 0;
    sigaction(SIGUSR1, &sa, NULL);
    if (pipe(pipe_fds) != 0 && errno == ENOSYS) {
      printf("skip %s: no pipe2 in this layer\n", t);
      return;
    }
    pthread_t p;
    pthread_create(&p, NULL, reader, NULL);
    usleep(20000);
    pthread_kill(p, SIGUSR1);
    usleep(20000);
    CHECK(t, write(pipe_fds[1], "x", 1) == 1, "write");
    void *r;
    pthread_join(p, &r);
    if (restart)
      CHECK(t, (intptr_t)r == 'x', "SA_RESTART read returned %ld", (long)(intptr_t)r);
    else
      CHECK(t, (intptr_t)r == -EINTR, "read without SA_RESTART returned %ld", (long)(intptr_t)r);
    close(pipe_fds[0]);
    close(pipe_fds[1]);
  }
  CHECK(t, atomic_load(&restart_hits) == 2, "%d handler runs", atomic_load(&restart_hits));
  printf("ok %s\n", t);
}
