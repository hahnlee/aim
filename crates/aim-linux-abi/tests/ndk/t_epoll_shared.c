// The poll of an epoll (ep_eventpoll_poll) looks at its interests again, so
// what was consumed since they fired is not reported: for an epoll shared
// between processes, and for one watched edge-triggered.
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static void watch(int ep, int fd, uint32_t events) {
  struct epoll_event ev = {.events = events, .data.fd = fd};
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0);
}

static int waits(int ep, int ms) {
  struct epoll_event out[4];
  return epoll_wait(ep, out, 4, ms);
}

static int polls(int fd) {
  struct pollfd p = {.fd = fd, .events = POLLIN};
  return poll(&p, 1, 0);
}

static int selects(int fd) {
  fd_set r;
  FD_ZERO(&r);
  FD_SET(fd, &r);
  struct timeval now = {0, 0};
  return select(fd + 1, &r, NULL, NULL, &now);
}

static void raise_event(int efd) {
  uint64_t v = 1;
  CHECK(write(efd, &v, 8) == 8);
}

static int take_event(int efd) {
  uint64_t v;
  return read(efd, &v, 8) == 8;
}

// A process that shares the epolls, and consumes `efd` through `inner` each
// time it is asked to.
struct peer {
  pid_t pid;
  int ask[2], done[2];
};

static void consumer(struct peer *p, int inner, int efd, int files) {
  CHECK(pipe(p->ask) == 0 && pipe(p->done) == 0);
  p->pid = syscall(__NR_clone, files | SIGCHLD, 0, 0, 0, 0);
  if (p->pid == 0) {
    char c;
    while (read(p->ask[0], &c, 1) == 1 && c == 'c') {
      c = waits(inner, 1000) == 1 && take_event(efd);
      write(p->done[1], &c, 1);
    }
    _exit(0);
  }
  CHECK(p->pid > 0);
}

static void consume(struct peer *p) {
  char c = 'c';
  CHECK(write(p->ask[1], &c, 1) == 1 && read(p->done[0], &c, 1) == 1 && c == 1);
}

static void end(struct peer *p) {
  int status = -1;
  CHECK(write(p->ask[1], "q", 1) == 1);
  CHECK(waitpid(p->pid, &status, 0) == p->pid && status == 0);
  for (int i = 0; i < 2; i++) {
    close(p->ask[i]);
    close(p->done[i]);
  }
}

// `inner` and the epolls over it, made before the peer (`shared`) or after.
static void consumed_elsewhere(int files, int shared, uint32_t inner_events) {
  int efd = eventfd(0, EFD_NONBLOCK), inner = epoll_create1(0);
  int middle = -1, outer = -1;
  watch(inner, efd, inner_events);
  struct peer p;
  if (!shared) consumer(&p, inner, efd, files);
  middle = epoll_create1(0);
  outer = epoll_create1(0);
  watch(middle, inner, EPOLLIN);
  watch(outer, middle, EPOLLIN);
  if (shared) consumer(&p, inner, efd, files);
  for (int round = 0; round < 3; round++) {
    // Ready: every look says so, and leaves it so.
    raise_event(efd);
    for (int i = 0; i < 2; i++) {
      CHECK(polls(inner) == 1 && selects(inner) == 1);
      CHECK(polls(middle) == 1 && polls(outer) == 1);
      CHECK(waits(outer, 0) == 1 && waits(middle, 0) == 1);
    }
    consume(&p);
    CHECK(waits(outer, 0) == 0);
    CHECK(waits(middle, 0) == 0);
    CHECK(polls(inner) == 0 && selects(inner) == 0);
    CHECK(polls(middle) == 0 && polls(outer) == 0);
    // The poll first.
    raise_event(efd);
    consume(&p);
    CHECK(polls(inner) == 0);
    CHECK(polls(outer) == 0);
    CHECK(waits(outer, 20) == 0);
    CHECK(waits(inner, 0) == 0);
  }
  end(&p);
  close(outer);
  close(middle);
  close(inner);
  close(efd);
}

static void consumed_by_a_fork_child(void) {
  consumed_elsewhere(0, 0, EPOLLIN);
  consumed_elsewhere(0, 1, EPOLLIN);
  consumed_elsewhere(0, 0, EPOLLIN | EPOLLET);
  consumed_elsewhere(0, 1, EPOLLIN | EPOLLET);
}

static void consumed_with_a_shared_table(void) {
  consumed_elsewhere(CLONE_FILES, 1, EPOLLIN);
  consumed_elsewhere(CLONE_FILES, 1, EPOLLIN | EPOLLET);
}

// An edge-triggered interest in an epoll reports each new event once, and
// none that is gone.
static void edges_of_an_epoll(uint32_t inner_events, struct peer *p, int inner, int efd) {
  int outer = epoll_create1(0);
  watch(inner, efd, inner_events);
  watch(outer, inner, EPOLLIN | EPOLLET);
  CHECK(waits(outer, 0) == 0);
  for (int round = 0; round < 3; round++) {
    raise_event(efd);
    CHECK(waits(outer, 0) == 1);
    CHECK(waits(outer, 0) == 0);
    CHECK(waits(inner, 0) == 1);
    CHECK(take_event(efd));
    raise_event(efd);
    CHECK(waits(outer, 0) == 1);
    CHECK(waits(outer, 0) == 0);
    CHECK(waits(inner, 0) == 1);
    CHECK(take_event(efd));
    // Gone before the look.
    raise_event(efd);
    CHECK(take_event(efd));
    CHECK(waits(outer, 0) == 0);
    raise_event(efd);
    CHECK(polls(outer) == 1);
    CHECK(take_event(efd));
    CHECK(polls(outer) == 0);
    CHECK(waits(outer, 0) == 0);
    if (p) {
      raise_event(efd);
      consume(p);
      CHECK(waits(outer, 0) == 0);
    }
  }
  close(outer);
}

static void edge_triggered_epoll(void) {
  for (int et = 0; et < 2; et++) {
    int efd = eventfd(0, EFD_NONBLOCK), inner = epoll_create1(0);
    edges_of_an_epoll(et ? EPOLLIN | EPOLLET : EPOLLIN, NULL, inner, efd);
    close(inner);
    close(efd);
  }
}

static void edge_triggered_shared_epoll(void) {
  int efd = eventfd(0, EFD_NONBLOCK), inner = epoll_create1(0);
  struct peer p;
  consumer(&p, inner, efd, 0);
  edges_of_an_epoll(EPOLLIN, &p, inner, efd);
  end(&p);
  close(inner);
  close(efd);
}

// Looks and waits from both processes at once on one tree neither blocks
// the other for good nor loses an event.
static void looks_at_once(int files) {
  int efd = eventfd(0, EFD_NONBLOCK | EFD_SEMAPHORE), inner = epoll_create1(0);
  int outer = epoll_create1(0), counts[2];
  CHECK(pipe(counts) == 0);
  watch(inner, efd, EPOLLIN);
  watch(outer, inner, EPOLLIN);
  enum { EVENTS = 400 };
  pid_t p[3];
  for (int i = 0; i < 3; i++) {
    p[i] = syscall(__NR_clone, files | SIGCHLD, 0, 0, 0, 0);
    if (p[i] == 0) {
      int taken = 0;
      while (waits(i ? outer : inner, 300) == 1) {
        polls(i == 1 ? inner : outer);
        if (waits(inner, 0) == 1) taken += take_event(efd);
      }
      write(counts[1], &taken, sizeof taken);
      _exit(0);
    }
    CHECK(p[i] > 0);
  }
  for (int i = 0; i < EVENTS; i++) {
    raise_event(efd);
    if (i % 4 == 0) {
      polls(outer);
      usleep(200);
    }
  }
  int all = 0;
  for (int i = 0; i < 3; i++) {
    int taken = 0, status = -1;
    CHECK(read(counts[0], &taken, sizeof taken) == sizeof taken);
    CHECK(waitpid(p[i], &status, 0) == p[i] && status == 0);
    all += taken;
  }
  CHECK(all == EVENTS);
  CHECK(polls(inner) == 0 && polls(outer) == 0);
  close(outer);
  close(inner);
  close(efd);
  close(counts[0]);
  close(counts[1]);
}

static void looks_of_fork_children(void) { looks_at_once(0); }
static void looks_with_a_shared_table(void) { looks_at_once(CLONE_FILES); }

int main(void) {
  RUN(consumed_by_a_fork_child);
  RUN(consumed_with_a_shared_table);
  RUN(edge_triggered_epoll);
  RUN(edge_triggered_shared_epoll);
  RUN(looks_of_fork_children);
  RUN(looks_with_a_shared_table);
  DONE();
}
