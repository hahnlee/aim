// A pidfd opened on a zombie hangs up (pidfd_poll's EPOLLHUP) once another
// process, its parent, reaps it.
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

// The zombie's parent, which ends it after a byte, or 100 ms after an 'l'.
struct parent {
  pid_t pid, zombie;
  int ask;
};

enum end { WAIT4, WAITID, EXIT, KILLED, ENDS };

static void make(struct parent *p, enum end end) {
  int ask[2], tell[2];
  CHECK(pipe(ask) == 0 && pipe(tell) == 0);
  p->pid = fork();
  if (p->pid == 0) {
    siginfo_t si;
    char c;
    close(ask[1]);
    pid_t z = fork();
    if (z == 0) _exit(3);
    waitid(P_PID, z, &si, WEXITED | WNOWAIT);
    write(tell[1], &z, sizeof z);
    if (read(ask[0], &c, 1) != 1) _exit(1);
    if (c == 'l') usleep(100000);
    if (end == KILLED) kill(getpid(), SIGKILL);
    if (end == EXIT) _exit(0);
    if (end == WAIT4) waitpid(z, NULL, 0);
    if (end == WAITID) waitid(P_PID, z, &si, WEXITED);
    read(ask[0], &c, 1);
    _exit(0);
  }
  CHECK(p->pid > 0);
  CHECK(read(tell[0], &p->zombie, sizeof p->zombie) == sizeof p->zombie);
  close(ask[0]);
  close(tell[0]);
  close(tell[1]);
  p->ask = ask[1];
}

static void done(struct parent *p) {
  close(p->ask);
  waitpid(p->pid, NULL, 0);
}

static int revents_of(int fd, int events, int ms) {
  struct pollfd p = {.fd = fd, .events = events};
  int n = poll(&p, 1, ms);
  return n == 1 ? p.revents : n;
}

static int watching(int fd, unsigned events) {
  int ep = epoll_create1(0);
  struct epoll_event ev = {.events = events};
  return epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0 ? ep : -1;
}

static int events_of(int ep, int ms) {
  struct epoll_event ev;
  int n = epoll_wait(ep, &ev, 1, ms);
  return n == 1 ? (int)ev.events : n;
}

static void hangs_up(int fd) {
  int none = watching(fd, 0), edge = watching(fd, EPOLLIN | EPOLLET);
  int level = watching(fd, EPOLLIN), once = watching(fd, EPOLLONESHOT);
  CHECK(revents_of(fd, 0, 0) == 0 && revents_of(fd, POLLIN, 0) == POLLIN);
  CHECK(events_of(none, 20) == 0 && events_of(once, 0) == 0);
  CHECK(events_of(edge, 0) == EPOLLIN && events_of(edge, 20) == 0);
  CHECK(events_of(level, 0) == EPOLLIN);
  close(level);
  close(once);
  close(edge);
  close(none);
}

// Each of the waits in turn sleeps until the end.
static void reaped_by(enum end end) {
  for (int how = 0; how < 4; how++) {
    struct parent p;
    make(&p, end);
    int fd = syscall(__NR_pidfd_open, p.zombie, 0);
    CHECK(fd >= 0);
    hangs_up(fd);
    int none = watching(fd, 0), edge = watching(fd, EPOLLIN | EPOLLET);
    int once = watching(fd, EPOLLONESHOT);
    CHECK(events_of(edge, 0) == EPOLLIN);
    CHECK(write(p.ask, "l", 1) == 1);
    switch (how) {
      case 0:
        CHECK(revents_of(fd, 0, 5000) == POLLHUP);
        break;
      case 1:
        CHECK(events_of(none, 5000) == EPOLLHUP);
        break;
      case 2:
        CHECK(events_of(edge, 5000) == (EPOLLIN | EPOLLHUP));
        break;
      case 3:
        CHECK(events_of(once, 5000) == EPOLLHUP);
    }
    CHECK(revents_of(fd, 0, 0) == POLLHUP);
    CHECK(revents_of(fd, POLLIN, 0) == (POLLIN | POLLHUP));
    CHECK(events_of(none, 0) == EPOLLHUP && events_of(none, 0) == EPOLLHUP);
    CHECK(events_of(edge, 0) == (how == 2 ? 0 : EPOLLIN | EPOLLHUP));
    CHECK(events_of(edge, 0) == 0);
    CHECK(events_of(once, 0) == (how == 3 ? 0 : EPOLLHUP));
    close(once);
    close(edge);
    close(none);
    close(fd);
    done(&p);
  }
}

static void reaped_by_wait4(void) { reaped_by(WAIT4); }
static void reaped_by_waitid(void) { reaped_by(WAITID); }
static void parent_exits(void) { reaped_by(EXIT); }
static void parent_killed(void) { reaped_by(KILLED); }

// Several watch it, one of them through a copy of the pidfd.
static void several_watchers(void) {
  struct parent p;
  make(&p, WAIT4);
  int fd = syscall(__NR_pidfd_open, p.zombie, 0), ready[2];
  CHECK(fd >= 0 && pipe(ready) == 0);
  pid_t w[3];
  for (int i = 0; i < 3; i++) {
    w[i] = fork();
    if (w[i] == 0) {
      int mine = i == 0 ? fd : syscall(__NR_pidfd_open, p.zombie, 0);
      if (i == 1) close(syscall(__NR_pidfd_open, p.zombie, 0));
      write(ready[1], "r", 1);
      _exit(revents_of(mine, 0, 5000) == POLLHUP ? 0 : 1);
    }
    CHECK(w[i] > 0);
  }
  char c;
  for (int i = 0; i < 3; i++) CHECK(read(ready[0], &c, 1) == 1);
  CHECK(write(p.ask, "l", 1) == 1);
  CHECK(revents_of(fd, 0, 5000) == POLLHUP);
  for (int i = 0; i < 3; i++) {
    int status = -1;
    CHECK(waitpid(w[i], &status, 0) == w[i] && status == 0);
  }
  close(ready[0]);
  close(ready[1]);
  close(fd);
  done(&p);
}

int main(void) {
  RUN(reaped_by_wait4);
  RUN(reaped_by_waitid);
  RUN(parent_exits);
  RUN(parent_killed);
  RUN(several_watchers);
  DONE();
}
