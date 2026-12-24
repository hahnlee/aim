// poll(2), select(2) and epoll_wait(2) with nothing ready: they end at their
// timeout, not before it and not by a timer's leeway after it.
#include <errno.h>
#include <poll.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

#define ROUNDS 15

static int in, out, ep;

static int by_poll(struct timespec *t) {
  struct pollfd p = {in, POLLIN, 0};
  return ppoll(&p, 1, t, NULL);
}

static int by_select(struct timespec *t) {
  fd_set set;
  FD_ZERO(&set);
  FD_SET(in, &set);
  return pselect(in + 1, &set, NULL, NULL, t, NULL);
}

static int by_epoll(struct timespec *t) {
  struct epoll_event e;
  return epoll_wait(ep, &e, 1, t->tv_nsec / 1000000);
}

static int by_value(const void *a, const void *b) {
  return *(const int *)a - *(const int *)b;
}

// The median lateness in microseconds; -1 for a wait that ended early.
static int lateness(int (*wait)(struct timespec *), int us) {
  int late[ROUNDS];
  for (int i = 0; i < ROUNDS; i++) {
    struct timespec from, to, t = {0, us * 1000};
    clock_gettime(CLOCK_MONOTONIC, &from);
    if (wait(&t) != 0) return -1;
    clock_gettime(CLOCK_MONOTONIC, &to);
    late[i] = (to.tv_sec - from.tv_sec) * 1000000 + (to.tv_nsec - from.tv_nsec) / 1000 - us;
    if (late[i] < 0) return -1;
  }
  qsort(late, ROUNDS, sizeof(int), by_value);
  return late[ROUNDS / 2];
}

// A busy Mac wakes every thread late for a while: measured again then.
#define ON_TIME(wait, us)                                   \
  do {                                                      \
    int late = lateness(wait, us);                          \
    for (int again = 0; late >= 450 && again < 20; again++) { \
      usleep(50000);                                        \
      late = lateness(wait, us);                            \
    }                                                       \
    CHECK(late >= 0 && late < 450);                         \
  } while (0)

static void poll_ends_on_time(void) {
  ON_TIME(by_poll, 300);
  ON_TIME(by_poll, 2000);
  ON_TIME(by_poll, 10000);
}

static void select_ends_on_time(void) {
  ON_TIME(by_select, 300);
  ON_TIME(by_select, 2000);
  ON_TIME(by_select, 10000);
}

static void epoll_ends_on_time(void) {
  ON_TIME(by_epoll, 2000);
  ON_TIME(by_epoll, 10000);
}

static void data_ends_them_first(void) {
  struct timespec brief = {0, 900000}, t = brief;
  CHECK(write(out, "x", 1) == 1);
  CHECK(by_poll(&t) == 1);
  t = brief;
  CHECK(by_select(&t) == 1);
  t.tv_nsec = 5000000;
  CHECK(by_epoll(&t) == 1);
}

int main(void) {
  int p[2];
  if (pipe(p) != 0) return 1;
  in = p[0];
  out = p[1];
  ep = epoll_create1(0);
  struct epoll_event e = {.events = EPOLLIN};
  if (epoll_ctl(ep, EPOLL_CTL_ADD, in, &e) != 0) return 1;
  RUN(poll_ends_on_time);
  RUN(select_ends_on_time);
  RUN(epoll_ends_on_time);
  RUN(data_ends_them_first);
  DONE();
}
