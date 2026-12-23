// Guest-side checks of threads, futexes and signals on the Linux syscall
// layer. Built with the NDK for aarch64-linux-android and run under
// linux-run with the image's own linker64 and bionic (tests/threads.rs).
//
// Usage: threads [TEST...]; no argument runs every test. Each test prints
// "ok <name>" or "FAIL <name>: why"; latencies print as "lat <name> ...".
// The process exits 0 when every selected test passed.
#define _GNU_SOURCE
#include <errno.h>
#include <limits.h>
#include <stddef.h>
#include <linux/futex.h>
#include <linux/membarrier.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/uio.h>
#include <sys/socket.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;

#define CHECK(name, cond, ...)                   \
  do {                                           \
    if (!(cond)) {                               \
      printf("FAIL %s: ", name);                 \
      printf(__VA_ARGS__);                       \
      printf("\n");                              \
      failures++;                                \
      return;                                    \
    }                                            \
  } while (0)

// The generic timer, readable at EL0: finer than the guest's
// CLOCK_MONOTONIC on this layer (which has microsecond resolution).
static uint64_t now_ns(void) {
  uint64_t cnt, freq;
  __asm__ volatile("isb\n mrs %0, cntvct_el0" : "=r"(cnt));
  __asm__ volatile("mrs %0, cntfrq_el0" : "=r"(freq));
  return (uint64_t)((__uint128_t)cnt * 1000000000u / freq);
}

static int cmp_u64(const void *a, const void *b) {
  uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
  return x < y ? -1 : x > y;
}

static void report(const char *name, uint64_t *v, int n) {
  qsort(v, (size_t)n, sizeof *v, cmp_u64);
  printf("lat %s p50=%.2fus p99=%.2fus (n=%d)\n", name, v[n / 2] / 1e3, v[n * 99 / 100] / 1e3, n);
}

static long futex(void *uaddr, int op, uint32_t val, const void *ts_or_val2, void *uaddr2, uint32_t val3) {
  return syscall(SYS_futex, uaddr, op, val, ts_or_val2, uaddr2, val3);
}

// ---- threads ------------------------------------------------------------------

static _Atomic uint64_t started_at;
static void *mark_start(void *arg) {
  atomic_store(&started_at, now_ns());
  return arg;
}

static void *return_tid(void *arg) {
  (void)arg;
  return (void *)(intptr_t)gettid();
}

static sem_t detached_done;
static void *detached_fn(void *arg) {
  (void)arg;
  char name[16] = {0};
  prctl(PR_SET_NAME, "detached-t");
  prctl(PR_GET_NAME, name);
  if (strcmp(name, "detached-t") == 0) sem_post(&detached_done);
  return NULL;
}

static void test_create_join_detach(void) {
  const char *t = "create_join_detach";
  enum { N = 64 };
  pthread_t th[N];
  pid_t tids[N];
  for (int i = 0; i < N; i++) CHECK(t, pthread_create(&th[i], NULL, return_tid, NULL) == 0, "create %d", i);
  for (int i = 0; i < N; i++) {
    void *r;
    CHECK(t, pthread_join(th[i], &r) == 0, "join %d", i);
    tids[i] = (pid_t)(intptr_t)r;
    CHECK(t, tids[i] > 0 && tids[i] != getpid(), "tid %d = %d", i, tids[i]);
  }
  for (int i = 0; i < N; i++)
    for (int j = i + 1; j < N; j++) CHECK(t, tids[i] != tids[j], "live threads share tid %d", tids[i]);
  sem_init(&detached_done, 0, 0);
  pthread_attr_t a;
  pthread_attr_init(&a);
  pthread_attr_setdetachstate(&a, PTHREAD_CREATE_DETACHED);
  for (int i = 0; i < 16; i++) CHECK(t, pthread_create(&th[i], &a, detached_fn, NULL) == 0, "detached create");
  for (int i = 0; i < 16; i++) {
    struct timespec dl;
    clock_gettime(CLOCK_REALTIME, &dl);
    dl.tv_sec += 5;
    CHECK(t, sem_timedwait(&detached_done, &dl) == 0, "detached thread %d did not finish (errno %d)", i, errno);
  }
  printf("ok %s\n", t);

  enum { M = 2000 };
  static uint64_t start[M], total[M];
  for (int i = 0; i < M; i++) {
    pthread_t p;
    uint64_t t0 = now_ns();
    pthread_create(&p, NULL, mark_start, NULL);
    pthread_join(p, NULL);
    total[i] = now_ns() - t0;
    start[i] = atomic_load(&started_at) - t0;
  }
  report("pthread_create->running", start, M);
  report("pthread_create+join", total, M);
}

// ---- mutex and condition variable -----------------------------------------------

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static long counter;
static int queue_len, produced, consumed;
enum { ITER = 100000, WORKERS = 4, ITEMS = 20000 };

static void *incrementer(void *arg) {
  for (int i = 0; i < ITER; i++) {
    pthread_mutex_lock(arg);
    counter++;
    pthread_mutex_unlock(arg);
  }
  return NULL;
}

static void *consumer(void *arg) {
  (void)arg;
  for (;;) {
    pthread_mutex_lock(&mu);
    while (queue_len == 0 && consumed < ITEMS) pthread_cond_wait(&cv, &mu);
    if (consumed >= ITEMS) {
      pthread_mutex_unlock(&mu);
      return NULL;
    }
    queue_len--;
    if (++consumed == ITEMS) pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
  }
}

static void run_incrementers(pthread_mutex_t *m) {
  pthread_t th[WORKERS];
  counter = 0;
  for (int i = 0; i < WORKERS; i++) pthread_create(&th[i], NULL, incrementer, m);
  for (int i = 0; i < WORKERS; i++) pthread_join(th[i], NULL);
}

static void test_mutex_condvar(void) {
  const char *t = "mutex_condvar";
  uint64_t t0 = now_ns();
  run_incrementers(&mu);
  uint64_t dt = now_ns() - t0;
  CHECK(t, counter == (long)WORKERS * ITER, "counter %ld", counter);
  printf("lat mutex_contended_4x%d total=%.1fms per_op=%.0fns\n", ITER, dt / 1e6, (double)dt / (WORKERS * ITER));

  pthread_mutexattr_t ma;
  pthread_mutexattr_init(&ma);
  pthread_mutexattr_setprotocol(&ma, PTHREAD_PRIO_INHERIT);
  pthread_mutex_t pi;
  pthread_mutex_init(&pi, &ma);
  t0 = now_ns();
  run_incrementers(&pi);
  dt = now_ns() - t0;
  CHECK(t, counter == (long)WORKERS * ITER, "PI counter %ld", counter);
  printf("lat pi_mutex_contended_4x%d total=%.1fms per_op=%.0fns\n", ITER, dt / 1e6, (double)dt / (WORKERS * ITER));

  pthread_t th[WORKERS];
  for (int i = 0; i < WORKERS; i++) pthread_create(&th[i], NULL, consumer, NULL);
  for (int i = 0; i < ITEMS; i++) {
    pthread_mutex_lock(&mu);
    queue_len++;
    produced++;
    pthread_cond_signal(&cv);
    pthread_mutex_unlock(&mu);
    if (i % 64 == 0) sched_yield();
  }
  for (int i = 0; i < WORKERS; i++) pthread_join(th[i], NULL);
  CHECK(t, consumed == ITEMS && queue_len == 0, "consumed %d queue %d", consumed, queue_len);

  // Timed wait on a condition nobody signals. Check the absolute deadline:
  // scheduling can delay either entry to the wait or its return.
  struct timespec dl, ended;
  clock_gettime(CLOCK_REALTIME, &dl);
  dl.tv_nsec += 20 * 1000000;
  if (dl.tv_nsec >= 1000000000) dl.tv_sec++, dl.tv_nsec -= 1000000000;
  pthread_mutex_lock(&mu);
  t0 = now_ns();
  int r = pthread_cond_timedwait(&cv, &mu, &dl);
  dt = now_ns() - t0;
  clock_gettime(CLOCK_REALTIME, &ended);
  pthread_mutex_unlock(&mu);
  CHECK(t, r == ETIMEDOUT, "timedwait returned %d", r);
  CHECK(t, ended.tv_sec > dl.tv_sec || (ended.tv_sec == dl.tv_sec && ended.tv_nsec >= dl.tv_nsec),
        "timed wait returned before its deadline");
  printf("lat cond_timedwait_20ms elapsed=%.2fms\n", dt / 1e6);
  printf("ok %s\n", t);
}

// ---- raw futex ---------------------------------------------------------------------

static _Atomic uint32_t fa, fb;
static _Atomic int woke_from;

static void *futex_waiter(void *arg) {
  (void)arg;
  long r = futex(&fa, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
  if (r == 0) atomic_fetch_add(&woke_from, 1);
  return (void *)r;
}

static _Atomic uint32_t ping, pong;
static void *ponger(void *arg) {
  int n = (int)(intptr_t)arg;
  for (int i = 1; i <= n; i++) {
    while (atomic_load(&ping) != (uint32_t)i) futex(&ping, FUTEX_WAIT_PRIVATE, (uint32_t)i - 1, NULL, NULL, 0);
    atomic_store(&pong, (uint32_t)i);
    futex(&pong, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
  }
  return NULL;
}

struct epoll_peer {
  int ep;
  atomic_int entered;
  int result;
};

static void *wait_for_edge(void *arg) {
  struct epoll_peer *peer = arg;
  struct epoll_event event;
  atomic_store(&peer->entered, 1);
  int n = epoll_wait(peer->ep, &event, 1, 3000);
  peer->result = n == 1 && event.data.u64 == 42 && (event.events & EPOLLIN);
  return NULL;
}

static void test_barrier_epoll(void) {
  const char *t = "barrier_epoll";
  struct epoll_peer peer = {.ep = epoll_create1(0)};
  int fd = eventfd(0, EFD_NONBLOCK);
  struct epoll_event event = {.events = EPOLLIN | EPOLLONESHOT, .data.u64 = 42};
  CHECK(t, fd >= 0 && epoll_ctl(peer.ep, EPOLL_CTL_ADD, fd, &event) == 0, "setup");
  CHECK(t, syscall(SYS_membarrier, MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED, 0, 0) == 0, "register");
  pthread_t waiter;
  CHECK(t, pthread_create(&waiter, NULL, wait_for_edge, &peer) == 0, "thread");
  while (!atomic_load(&peer.entered)) sched_yield();
  usleep(10000);
  int failed = 0;
  for (int i = 0; i < 32; i++)
    failed |= syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0) != 0;
  uint64_t one = 1;
  failed |= write(fd, &one, sizeof(one)) != sizeof(one);
  pthread_join(waiter, NULL);
  int again = epoll_wait(peer.ep, &event, 1, 0);
  close(fd);
  close(peer.ep);
  CHECK(t, !failed && peer.result && again == 0, "one-shot delivery across barriers");
}

static void *tagged_child(void *arg) {
  (void)arg;
  long inherited = prctl(PR_GET_TAGGED_ADDR_CTRL, 0L, 0L, 0L, 0L);
  if (prctl(PR_SET_TAGGED_ADDR_CTRL, 0L, 0L, 0L, 0L)) return NULL;
  return (void *)inherited;
}

static void test_tagged_io(void) {
  const char *t = "tagged_io";
  long old = prctl(PR_GET_TAGGED_ADDR_CTRL, 0L, 0L, 0L, 0L);
  CHECK(t, old == 0 || old == 1, "get");
  CHECK(t, prctl(PR_SET_TAGGED_ADDR_CTRL, 2L, 0L, 0L, 0L) == -1 && errno == EINVAL, "MTE");
  CHECK(t, prctl(PR_GET_TAGGED_ADDR_CTRL, 1L, 0L, 0L, 0L) == -1 && errno == EINVAL, "reserved");
  CHECK(t, prctl(PR_SET_TAGGED_ADDR_CTRL, PR_TAGGED_ADDR_ENABLE, 0L, 0L, 0L) == 0, "enable");
  pthread_t child;
  void *result;
  CHECK(t, pthread_create(&child, NULL, tagged_child, NULL) == 0, "create");
  CHECK(t, pthread_join(child, &result) == 0 && result == (void *)1, "inherit");
  CHECK(t, prctl(PR_GET_TAGGED_ADDR_CTRL, 0L, 0L, 0L, 0L) == 1, "isolated");
  int fd[2];
  CHECK(t, pipe(fd) == 0, "pipe");
  char buf[] = "ok";
  void *ptr = (void *)((uintptr_t)buf | (0xabULL << 56));
  struct iovec v = {ptr, 2};
  void *vec = (void *)((uintptr_t)&v | (0xcdULL << 56));
  CHECK(t, syscall(SYS_write, fd[1], ptr, 2) == 2, "write");
  CHECK(t, syscall(SYS_writev, fd[1], vec, 1) == 2, "writev");
  close(fd[1]);
  buf[0] = 0;
  CHECK(t, syscall(SYS_read, fd[0], ptr, 2) == 2 && !strcmp(buf, "ok"), "read");
  buf[0] = 0;
  CHECK(t, syscall(SYS_readv, fd[0], vec, 1) == 2 && !strcmp(buf, "ok"), "readv");
  close(fd[0]);
  CHECK(t, socketpair(AF_UNIX, SOCK_STREAM, 0, fd) == 0, "socketpair");
  CHECK(t, syscall(SYS_sendto, fd[0], ptr, 2, 0, NULL, 0) == 2, "sendto");
  close(fd[0]);
  buf[0] = 0;
  CHECK(t, syscall(SYS_recvfrom, fd[1], ptr, 2, 0, NULL, NULL) == 2 && !strcmp(buf, "ok"), "recvfrom");
  close(fd[1]);
  char *page = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(t, page != MAP_FAILED, "map");
  buf[0] = 42;
  CHECK(t, syscall(SYS_mincore, page, 16384, ptr) == 0 && (unsigned char)buf[0] <= 1, "mincore");
  munmap(page, 16384);
  CHECK(t, prctl(PR_SET_TAGGED_ADDR_CTRL, old, 0L, 0L, 0L) == 0, "restore");
  printf("ok %s\n", t);
}

static void test_futex(void) {
  const char *t = "futex";
  // Stale value, zero timeout, bitset zero.
  uint32_t w = 1;
  CHECK(t, futex(&w, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0) == -1 && errno == EAGAIN, "stale value: errno %d", errno);
  struct timespec zero = {0, 0};
  CHECK(t, futex(&w, FUTEX_WAIT_PRIVATE, 1, &zero, NULL, 0) == -1 && errno == ETIMEDOUT, "zero timeout: errno %d", errno);
  CHECK(t, futex(&w, FUTEX_WAIT_BITSET_PRIVATE, 1, NULL, NULL, 0) == -1 && errno == EINVAL, "bitset 0: errno %d", errno);
  CHECK(t, futex(&w, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0) == 0, "wake with no waiters");

  // CMP_REQUEUE: wake 1, move 3, then wake exactly those 3 on the target.
  enum { NW = 4 };
  pthread_t th[NW];
  atomic_store(&fa, 0);
  atomic_store(&woke_from, 0);
  for (int i = 0; i < NW; i++) pthread_create(&th[i], NULL, futex_waiter, NULL);
  usleep(50000);
  // Expedited barriers must neither wake the waiters nor consume their next wake.
  CHECK(t, syscall(SYS_membarrier, MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED, 0, 0) == 0,
        "register private barrier: errno %d", errno);
  for (int i = 0; i < 32; i++)
    CHECK(t, syscall(SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0) == 0,
          "private barrier: errno %d", errno);
  CHECK(t, futex(&fa, FUTEX_CMP_REQUEUE_PRIVATE, 1, (void *)(intptr_t)3, &fb, 1) == -1 && errno == EAGAIN,
        "CMP_REQUEUE with a stale value: errno %d", errno);
  long r = futex(&fa, FUTEX_CMP_REQUEUE_PRIVATE, 1, (void *)(intptr_t)3, &fb, 0);
  CHECK(t, r == 4, "CMP_REQUEUE returned %ld, want 4 (1 woken + 3 moved)", r);
  usleep(20000);
  CHECK(t, atomic_load(&woke_from) == 1, "%d woke after requeue", atomic_load(&woke_from));
  CHECK(t, futex(&fa, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0) == 0, "nobody left on the source word");
  r = futex(&fb, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0);
  CHECK(t, r == 3, "wake on the requeue target returned %ld", r);
  for (int i = 0; i < NW; i++) pthread_join(th[i], NULL);
  CHECK(t, atomic_load(&woke_from) == NW, "%d of %d woke", atomic_load(&woke_from), NW);

  // Timeouts: relative (FUTEX_WAIT) and absolute (WAIT_BITSET, both clocks).
  struct timespec rel = {0, 20 * 1000000};
  uint64_t t0 = now_ns();
  r = futex(&w, FUTEX_WAIT_PRIVATE, 1, &rel, NULL, 0);
  uint64_t dt = now_ns() - t0;
  CHECK(t, r == -1 && errno == ETIMEDOUT && dt >= 20000000, "20 ms relative wait: r=%ld errno=%d %.2f ms", r,
        errno, dt / 1e6);
  printf("lat futex_wait_20ms_relative late=%.0fus\n", (dt - 20000000.0) / 1e3);
  struct timespec abs, ended;
  clock_gettime(CLOCK_REALTIME, &abs);
  abs.tv_nsec += 10000000;
  if (abs.tv_nsec >= 1000000000) abs.tv_sec++, abs.tv_nsec -= 1000000000;
  t0 = now_ns();
  r = futex(&w, FUTEX_WAIT_BITSET_PRIVATE | FUTEX_CLOCK_REALTIME, 1, &abs, NULL, FUTEX_BITSET_MATCH_ANY);
  int error = errno;
  dt = now_ns() - t0;
  clock_gettime(CLOCK_REALTIME, &ended);
  CHECK(t, r == -1 && error == ETIMEDOUT, "10 ms absolute realtime: r=%ld errno=%d", r, error);
  CHECK(t, ended.tv_sec > abs.tv_sec || (ended.tv_sec == abs.tv_sec && ended.tv_nsec >= abs.tv_nsec),
        "absolute realtime wait returned before its deadline");
  printf("lat futex_wait_10ms_absolute_realtime elapsed=%.2fms\n", dt / 1e6);

  // Latency: uncontended wake syscall, and a two-thread ping-pong.
  enum { N = 20000 };
  static uint64_t lat[N];
  for (int i = 0; i < N; i++) {
    t0 = now_ns();
    futex(&w, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
    lat[i] = now_ns() - t0;
  }
  report("futex_wake_no_waiters", lat, N);
  pthread_mutex_t m = PTHREAD_MUTEX_INITIALIZER;
  for (int i = 0; i < N; i++) {
    t0 = now_ns();
    pthread_mutex_lock(&m);
    pthread_mutex_unlock(&m);
    lat[i] = now_ns() - t0;
  }
  report("mutex_lock_unlock_uncontended", lat, N);
  enum { P = 5000 };
  atomic_store(&ping, 0);
  atomic_store(&pong, 0);
  pthread_t p;
  pthread_create(&p, NULL, ponger, (void *)(intptr_t)P);
  for (int i = 1; i <= P; i++) {
    t0 = now_ns();
    atomic_store(&ping, (uint32_t)i);
    futex(&ping, FUTEX_WAKE_PRIVATE, 1, NULL, NULL, 0);
    while (atomic_load(&pong) != (uint32_t)i) futex(&pong, FUTEX_WAIT_PRIVATE, (uint32_t)i - 1, NULL, NULL, 0);
    lat[i - 1] = now_ns() - t0;
  }
  pthread_join(p, NULL);
  report("futex_pingpong_roundtrip", lat, P);
  printf("ok %s\n", t);
}

// Shared futex on a MAP_SHARED mapping between two threads (the shared
// flavour, as system properties use).
static void *shared_waker(void *arg) {
  usleep(20000);
  atomic_store((_Atomic uint32_t *)arg, 1);
  futex(arg, FUTEX_WAKE, 1, NULL, NULL, 0);
  return NULL;
}

static void test_shared_futex(void) {
  const char *t = "shared_futex";
  _Atomic uint32_t *w = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  CHECK(t, w != MAP_FAILED, "mmap");
  pthread_t p;
  pthread_create(&p, NULL, shared_waker, (void *)w);
  long r = 0;
  while (atomic_load(w) == 0 && r == 0) r = futex((void *)w, FUTEX_WAIT, 0, NULL, NULL, 0);
  pthread_join(p, NULL);
  CHECK(t, atomic_load(w) == 1, "woken with value %u (r=%ld errno=%d)", atomic_load(w), r, errno);
  munmap((void *)w, 16384);
  printf("ok %s\n", t);
}

// ---- signals ---------------------------------------------------------------------

static _Atomic int handled_sig, handled_code, on_altstack;
static _Atomic pid_t handled_tid;
static char *alt_base;
static size_t alt_size = 64 * 1024;

#include "threads/signals.h"

static void test_nanosleep(void) {
  const char *t = "nanosleep";
  enum { N = 20 };
  static uint64_t late[N];
  for (int i = 0; i < N; i++) {
    struct timespec ts = {0, 5000000};
    uint64_t t0 = now_ns();
    CHECK(t, nanosleep(&ts, NULL) == 0, "nanosleep");
    uint64_t dt = now_ns() - t0;
    CHECK(t, dt >= 5000000, "woke early after %.3f ms", dt / 1e6);
    late[i] = dt - 5000000;
  }
  report("nanosleep_5ms_lateness", late, N);
  printf("ok %s\n", t);
}

static void test_identity(void) {
  const char *t = "identity";
  CHECK(t, gettid() == getpid(), "main thread tid %d != pid %d", gettid(), getpid());
  char name[16] = {0};
  prctl(PR_SET_NAME, "main-thread-name-too-long");
  prctl(PR_GET_NAME, name);
  CHECK(t, strcmp(name, "main-thread-nam") == 0, "PR_GET_NAME: %s", name);
  cpu_set_t cs;
  CHECK(t, sched_getaffinity(0, sizeof cs, &cs) == 0 && CPU_COUNT(&cs) > 0, "affinity");
  CHECK(t, setpriority(PRIO_PROCESS, 0, 5) == 0 && getpriority(PRIO_PROCESS, 0) == 5, "priority");
  CHECK(t, sched_get_priority_max(SCHED_FIFO) == 99, "priority max");
  printf("ok %s\n", t);
}

// A robust mutex word held by a thread that exits: the kernel (here, the
// layer) marks it FUTEX_OWNER_DIED and wakes a waiter.
struct robust_head {
  void *list;
  long futex_offset;
  void *list_op_pending;
};
struct robust_entry {
  void *next;
  _Atomic uint32_t futex;
};
static struct robust_entry robust_lock;
static _Atomic int robust_ready;
static void *robust_owner(void *arg) {
  (void)arg;
  static __thread struct robust_head head;
  head.list = &robust_lock;
  head.futex_offset = offsetof(struct robust_entry, futex);
  head.list_op_pending = NULL;
  robust_lock.next = &head;
  atomic_store(&robust_lock.futex, (uint32_t)gettid());
  if (syscall(SYS_set_robust_list, &head, sizeof head) != 0) return (void *)1;
  atomic_store(&robust_ready, 1);
  usleep(20000);
  return NULL;  // exits holding the lock
}

static void test_robust_list(void) {
  const char *t = "robust_list";
  pthread_t p;
  pthread_create(&p, NULL, robust_owner, NULL);
  while (!atomic_load(&robust_ready)) sched_yield();
  uint32_t v = atomic_load(&robust_lock.futex);
  // Announce a waiter, then sleep until the owner dies.
  atomic_store(&robust_lock.futex, v | FUTEX_WAITERS);
  struct timespec ts = {2, 0};
  while (!(atomic_load(&robust_lock.futex) & FUTEX_OWNER_DIED)) {
    long r = futex(&robust_lock.futex, FUTEX_WAIT, v | FUTEX_WAITERS, &ts, NULL, 0);
    CHECK(t, r == 0 || errno == EAGAIN || errno == EINTR, "wait: errno %d", errno);
  }
  pthread_join(p, NULL);
  uint32_t now = atomic_load(&robust_lock.futex);
  CHECK(t, now == (FUTEX_OWNER_DIED | FUTEX_WAITERS), "futex word %#x", now);
  printf("ok %s\n", t);
}

// ART's stack-overflow shape: a thread runs into its guard page and the
// SIGSEGV handler, on the thread's alternate stack, recovers.
static sigjmp_buf overflow_jb;
static _Atomic int overflow_on_alt;
static char *overflow_alt;
static void overflow_handler(int sig, siginfo_t *si, void *uc) {
  (void)sig;
  (void)si;
  (void)uc;
  char probe;
  atomic_store(&overflow_on_alt, &probe >= overflow_alt && &probe < overflow_alt + 65536);
  siglongjmp(overflow_jb, 1);
}
static int recurse(volatile char *p, int depth) {
  volatile char buf[1024];
  buf[0] = (char)depth;
  if (depth < 0) return 0;  // never: the guard page ends the recursion
  return p[0] + recurse(buf, depth + 1) + buf[1023];
}
static void *overflower(void *arg) {
  (void)arg;
  overflow_alt = mmap(NULL, 65536, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  stack_t ss = {.ss_sp = overflow_alt, .ss_size = 65536};
  sigaltstack(&ss, NULL);
  if (sigsetjmp(overflow_jb, 1) == 0) {
    char c = 0;
    recurse(&c, 0);
    return (void *)1;
  }
  return NULL;
}

static void test_stack_overflow(void) {
  const char *t = "stack_overflow";
  struct sigaction sa = {0}, old;
  sa.sa_sigaction = overflow_handler;
  sa.sa_flags = SA_SIGINFO | SA_ONSTACK;
  sigaction(SIGSEGV, &sa, &old);
  pthread_attr_t a;
  pthread_attr_init(&a);
  pthread_attr_setstacksize(&a, 256 * 1024);
  pthread_t p;
  pthread_create(&p, &a, overflower, NULL);
  void *r;
  pthread_join(p, &r);
  sigaction(SIGSEGV, &old, NULL);
  CHECK(t, r == NULL, "recursion did not fault");
  CHECK(t, atomic_load(&overflow_on_alt), "handler not on the alternate stack");
  printf("ok %s\n", t);
}

// The main thread leaves with pthread_exit; the process lives on until the
// last thread ends, and exits 0.
static void *late_worker(void *arg) {
  (void)arg;
  usleep(50000);
  printf("worker done\n");
  return NULL;
}
static void main_exit(void) {
  pthread_t p;
  pthread_create(&p, NULL, late_worker, NULL);
  pthread_exit(NULL);
}

// ART's SignalCatcher: SIGQUIT blocked, one thread waits for it, and it
// comes from another process (the harness).
static void wait_external_sigquit(void) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGQUIT);
  pthread_sigmask(SIG_BLOCK, &set, NULL);
  printf("ready\n");
  int sig = 0;
  sigwait(&set, &sig);
  printf("got %d\n", sig);
  exit(0);
}

// SIGTERM while every thread waits in a futex, from another process (the
// harness), the process itself or its timer: with the default action it ends
// the process at once (signal(7)); a handler runs, and an ignored one changes
// nothing. Blocked in every thread, it stays pending until unblocked. The
// standalone guest is its namespace's init, which ignores its own: "self"
// and "alarm" run in a child and report how it ended, "init_self" in init.
static _Atomic uint32_t term_word;

static void on_term(int sig) {
  (void)sig;
  atomic_store(&term_word, 1);
  futex(&term_word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0);
}

static void *term_waiter(void *arg) {
  static _Atomic uint32_t never;
  (void)arg;
  for (;;) futex(&never, FUTEX_WAIT_PRIVATE, 0, NULL, NULL, 0);
  return NULL;
}

static void wait_sigterm(const char *mode) {
  if (strcmp(mode, "self") == 0 || strcmp(mode, "alarm") == 0) {
    pid_t child = fork();
    if (child > 0) {
      int status = 0;
      waitpid(child, &status, 0);
      printf("signaled %d\n", WIFSIGNALED(status) ? WTERMSIG(status) : 0);
      exit(0);
    }
  }
  sigset_t term;
  sigemptyset(&term);
  sigaddset(&term, SIGTERM);
  if (strcmp(mode, "handled") == 0) {
    struct sigaction sa = {.sa_handler = on_term};
    sigaction(SIGTERM, &sa, NULL);
  } else if (strcmp(mode, "ignored") == 0) {
    signal(SIGTERM, SIG_IGN);
  } else if (strcmp(mode, "blocked") == 0) {
    pthread_sigmask(SIG_BLOCK, &term, NULL);
  }
  atomic_store(&term_word, 2);
  pthread_t t;
  pthread_create(&t, NULL, term_waiter, NULL);
  printf("ready\n");
  if (strcmp(mode, "self") == 0 || strcmp(mode, "init_self") == 0) {
    kill(getpid(), SIGTERM);
  } else if (strcmp(mode, "alarm") == 0) {
    signal(SIGALRM, SIG_DFL);
    alarm(1);
  } else if (strcmp(mode, "blocked") == 0) {
    sigset_t pending;
    do sigpending(&pending);
    while (!sigismember(&pending, SIGTERM));
    usleep(200000);
    printf("pending\n");
    pthread_sigmask(SIG_UNBLOCK, &term, NULL);
  }
  struct timespec wait = {strcmp(mode, "ignored") == 0 || strcmp(mode, "init_self") == 0 ? 1 : 5, 0};
  while (atomic_load(&term_word) == 2 &&
         !(futex(&term_word, FUTEX_WAIT_PRIVATE, 2, &wait, NULL, 0) == -1 && errno == ETIMEDOUT)) {
  }
  printf("%s\n", atomic_load(&term_word) == 1 ? "handled" : "survived");
  exit(0);
}

// tgkill of a default-fatal SIGTERM to a thread that blocks it, while
// another thread does not: it stays pending on that thread (Linux's
// complete_signal kills only through a thread that wants the signal).
static sem_t tgkill_ready, tgkill_go;
static int tgkill_pending, tgkill_got;

static void *tgkill_blocker(void *arg) {
  pid_t *tid = arg;
  sigset_t term;
  sigemptyset(&term);
  sigaddset(&term, SIGTERM);
  pthread_sigmask(SIG_BLOCK, &term, NULL);
  *tid = gettid();
  sem_post(&tgkill_ready);
  sem_wait(&tgkill_go);
  sigset_t pending;
  sigpending(&pending);
  tgkill_pending = sigismember(&pending, SIGTERM);
  sigwait(&term, &tgkill_got);
  return NULL;
}

static void test_tgkill_blocked(void) {
  const char *t = "tgkill_blocked";
  pid_t tid = 0;
  pthread_t th;
  sem_init(&tgkill_ready, 0, 0);
  sem_init(&tgkill_go, 0, 0);
  pthread_create(&th, NULL, tgkill_blocker, &tid);
  sem_wait(&tgkill_ready);
  CHECK(t, syscall(SYS_tgkill, getpid(), tid, SIGTERM) == 0, "tgkill: errno %d", errno);
  usleep(100000);
  sigset_t pending;
  sigpending(&pending);
  int mine = sigismember(&pending, SIGTERM);
  sem_post(&tgkill_go);
  pthread_join(th, NULL);
  CHECK(t, !mine, "pending on the thread that does not block it");
  CHECK(t, tgkill_pending && tgkill_got == SIGTERM, "blocker: pending %d, got %d", tgkill_pending, tgkill_got);
  printf("ok %s\n", t);
}

// abort() dies of SIGABRT; run as its own process by the harness. The
// debuggerd handler the linker installs is reset first: it needs
// crash_dump, which this root does not have. The standalone guest is its
// namespace's init, which ignores the SIGABRT it raises itself, so abort()
// falls back to _exit(127) there ("init_abort"); "abort" aborts in a child
// and reports how it ended.
static void test_abort(const char *mode) {
  if (strcmp(mode, "abort") == 0) {
    pid_t child = fork();
    if (child > 0) {
      int status = 0;
      waitpid(child, &status, 0);
      if (WIFSIGNALED(status)) printf("signaled %d\n", WTERMSIG(status));
      else printf("exited %d\n", WEXITSTATUS(status));
      exit(0);
    }
  }
  signal(SIGABRT, SIG_DFL);
  abort();
}

// An unhandled null dereference kills the process with SIGSEGV (the
// debuggerd handler is reset, as for abort).
static void segv_default(void) {
  signal(SIGSEGV, SIG_DFL);
  volatile int *volatile np = (int *)8;
  (void)*np;
}

struct test {
  const char *name;
  void (*fn)(void);
};
static const struct test tests[] = {
    {"identity", test_identity},
    {"syscall_cost", test_syscall_cost},
    {"create_join_detach", test_create_join_detach},
    {"mutex_condvar", test_mutex_condvar},
    {"barrier_epoll", test_barrier_epoll},
    {"tagged_io", test_tagged_io},
    {"futex", test_futex},
    {"shared_futex", test_shared_futex},
    {"pthread_kill_sa_onstack", test_pthread_kill_onstack},
    {"null_deref_siglongjmp", test_null_deref_recovery},
    {"signal_scs", test_signal_scs},
    {"fault_handler_sigreturn", test_sigreturn_resume},
    {"raise", test_raise_latency},
    {"async_signal", test_async_latency},
    {"signal_storm", test_signal_storm},
    {"signal_storm_delayed", test_signal_storm_delayed},
    {"signal_pending_storm", test_signal_pending_storm},
    {"sigwait_sigqueue", test_sigwait},
    {"sigwait_fault_race", test_sigwait_fault_race},
    {"sigwait_bad_info", test_sigwait_bad_info},
    {"directed_sigquit_join", test_directed_sigquit_join},
    {"tgkill_blocked", test_tgkill_blocked},
    {"sigsuspend", test_sigsuspend},
    {"sa_restart", test_sa_restart},
    {"nanosleep", test_nanosleep},
    {"robust_list", test_robust_list},
    {"stack_overflow", test_stack_overflow},
};

int main(int argc, char **argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc == 2 && (strcmp(argv[1], "abort") == 0 || strcmp(argv[1], "init_abort") == 0))
    test_abort(argv[1]);
  if (argc == 2 && strcmp(argv[1], "main_exit") == 0) main_exit();
  if (argc == 2 && strcmp(argv[1], "segv_default") == 0) segv_default();
  if (argc == 2 && strcmp(argv[1], "external_sigquit") == 0) wait_external_sigquit();
  if (argc == 3 && strcmp(argv[1], "sigterm") == 0) wait_sigterm(argv[2]);
  for (size_t i = 0; i < sizeof tests / sizeof tests[0]; i++) {
    int run = argc == 1;
    for (int a = 1; a < argc; a++) run |= strcmp(argv[a], tests[i].name) == 0;
    if (run) tests[i].fn();
  }
  printf("%s (%d failures)\n", failures ? "FAILED" : "ALL PASSED", failures);
  return failures != 0;
}
