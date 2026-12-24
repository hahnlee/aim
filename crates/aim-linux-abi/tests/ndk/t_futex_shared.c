// futex(2) on a word that several processes map shared: FUTEX_WAKE returns
// how many waiters it woke, and a bitset wake reaches only its waiters.
#include <errno.h>
#include <limits.h>
#include <linux/futex.h>
#include <signal.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

#define WAITERS 8
#define MANY 80

static int *word;
static char *name;

static long op(int what, unsigned n, unsigned bits) {
  return syscall(__NR_futex, word, what, n, NULL, NULL, bits);
}

static int sleep_on(int what, unsigned bits) {
  struct timespec left = {5, 0}, *until = &left;
  if (what == FUTEX_WAIT_BITSET) {
    clock_gettime(CLOCK_MONOTONIC, &left);
    left.tv_sec += 5;
  }
  return syscall(__NR_futex, word, what, 0, until, NULL, bits) == 0 ? 0 : 1;
}

static void start(pid_t *p, int n, int what) {
  for (int i = 0; i < n; i++) {
    p[i] = fork();
    if (p[i] == 0) _exit(sleep_on(what, 1u << i % 32));
    CHECK(p[i] > 0);
  }
  // Until all are asleep.
  usleep(300000);
}

static void woken(pid_t *p, int n) {
  for (int i = 0; i < n; i++) {
    int status = -1;
    CHECK(waitpid(p[i], &status, 0) == p[i] && status == 0);
  }
}

static void wake_all_counts(void) {
  pid_t p[WAITERS];
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == 0);
  start(p, WAITERS, FUTEX_WAIT);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == WAITERS);
  woken(p, WAITERS);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == 0);
}

static void wake_some_counts(void) {
  pid_t p[WAITERS];
  start(p, WAITERS, FUTEX_WAIT);
  CHECK(op(FUTEX_WAKE, 1, 0) == 1);
  CHECK(op(FUTEX_WAKE, 3, 0) == 3);
  CHECK(op(FUTEX_WAKE, 100, 0) == WAITERS - 4);
  woken(p, WAITERS);
}

static void bitset_wake_all_counts(void) {
  pid_t p[WAITERS];
  start(p, WAITERS, FUTEX_WAIT_BITSET);
  CHECK(op(FUTEX_WAKE_BITSET, INT_MAX, FUTEX_BITSET_MATCH_ANY) == WAITERS);
  woken(p, WAITERS);
}

static void bitset_wake_selects(void) {
  pid_t p[3];
  start(p, 3, FUTEX_WAIT_BITSET);
  CHECK(op(FUTEX_WAKE_BITSET, INT_MAX, 8) == 0);
  // One waiter, and not the first that waits.
  CHECK(op(FUTEX_WAKE_BITSET, 1, 2) == 1);
  woken(p + 1, 1);
  CHECK(op(FUTEX_WAKE_BITSET, INT_MAX, 1 | 2 | 4) == 2);
  woken(p, 1);
  woken(p + 2, 1);
}

static void many_waiters_are_counted(void) {
  pid_t p[MANY];
  start(p, MANY, FUTEX_WAIT);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == MANY);
  woken(p, MANY);
}

static void killed_waiter_is_not_woken(void) {
  pid_t p[3];
  start(p, 3, FUTEX_WAIT);
  CHECK(kill(p[0], SIGKILL) == 0);
  int status = 0;
  CHECK(waitpid(p[0], &status, 0) == p[0] && WIFSIGNALED(status));
  CHECK(op(FUTEX_WAKE, 1, 0) == 1);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == 1);
  woken(p + 1, 2);
}

static void timed_out_waiter_is_not_woken(void) {
  struct timespec left = {0, 20000000};
  CHECK(syscall(__NR_futex, word, FUTEX_WAIT, 0, &left, NULL, 0) == -1);
  CHECK(errno == ETIMEDOUT);
  CHECK(syscall(__NR_futex, word, FUTEX_WAIT, 1, &left, NULL, 0) == -1);
  CHECK(errno == EAGAIN);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == 0);
}

static int by_value(const void *a, const void *b) {
  return *(const int *)a - *(const int *)b;
}

// The median lateness of 10 ms waits on `w`, in microseconds; -1 for a wait
// that did not time out, or did too early.
static int lateness(int *w) {
  int us[15];
  for (int i = 0; i < 15; i++) {
    struct timespec from, to, left = {0, 10000000};
    clock_gettime(CLOCK_MONOTONIC, &from);
    long r = syscall(__NR_futex, w, FUTEX_WAIT, *w, &left, NULL, 0);
    if (r != -1 || errno != ETIMEDOUT) return -1;
    clock_gettime(CLOCK_MONOTONIC, &to);
    us[i] = (to.tv_sec - from.tv_sec) * 1000000 + (to.tv_nsec - from.tv_nsec) / 1000 - 10000;
    if (us[i] < 0) return -1;
  }
  qsort(us, 15, sizeof(int), by_value);
  return us[7];
}

static void timeouts_are_on_time(void) {
  int us = lateness(word);
  CHECK(us >= 0 && us < 1000);
  // The runtime maps the argument strings shared.
  us = lateness((int *)((uintptr_t)name & ~3UL));
  CHECK(us >= 0 && us < 1000);
}

static long requeue(int cmp) {
  return syscall(__NR_futex, word, FUTEX_CMP_REQUEUE, 1, 2, word + 1, cmp);
}

static void requeue_moves(void) {
  pid_t p[WAITERS];
  start(p, WAITERS, FUTEX_WAIT);
  CHECK(requeue(1) == -1 && errno == EAGAIN);
  CHECK(requeue(0) == 3);
  usleep(20000);
  CHECK(op(FUTEX_WAKE, INT_MAX, 0) == WAITERS - 3);
  CHECK(syscall(__NR_futex, word + 1, FUTEX_WAKE, INT_MAX) == 2);
  woken(p, WAITERS);
}

static void unreadable_word_faults(void) {
  int *none = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(syscall(__NR_futex, none, FUTEX_WAKE, 1) == -1 && errno == EFAULT);
  CHECK(syscall(__NR_futex, word, FUTEX_REQUEUE, 1, 1, none) == -1);
  CHECK(errno == EFAULT);
  // A private key is only the address.
  CHECK(syscall(__NR_futex, none, FUTEX_WAKE_PRIVATE, 1) == 0);
}

int main(int argc, char **argv) {
  (void)argc;
  name = argv[0];
  word = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
  RUN(wake_all_counts);
  RUN(wake_some_counts);
  RUN(bitset_wake_all_counts);
  RUN(bitset_wake_selects);
  RUN(many_waiters_are_counted);
  RUN(killed_waiter_is_not_woken);
  RUN(timed_out_waiter_is_not_woken);
  RUN(timeouts_are_on_time);
  RUN(requeue_moves);
  RUN(unreadable_word_faults);
  DONE();
}
