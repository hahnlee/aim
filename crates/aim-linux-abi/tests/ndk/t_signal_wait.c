// A signal that arrives as its thread enters a blocking call ends the call:
// its handler makes the call ready, so on Linux the call always returns
// (signal(7): the handler runs before the call blocks, or interrupts it).
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdlib.h>
#include <sys/file.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

static int in, out;  // What the handler makes ready: a byte from `out` to `in`.
static void (*ready)(void);
static atomic_int round_, done;

static void handler(int sig) {
  (void)sig;
  int e = errno;
  ready();
  errno = e;
}

static void put_byte(void) { write(out, "x", 1); }

static void take_bytes(void) {
  static char b[1 << 16];
  read(in, b, sizeof b);
}

static void (*call)(void);
static int rounds = 2000;
static double limit = 1;

static void* caller(void* arg) {
  int rounds = *(int*)arg;
  for (int i = 1; i <= rounds; i++) {
    atomic_store(&round_, i);
    call();
    atomic_store(&done, i);
    while (atomic_load(&round_) == i) sched_yield();
  }
  return NULL;
}

static double now(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec + t.tv_nsec / 1e9;
}

// Signals each round's call at a varying point of its entry; how many calls
// slept through the signal.
static int lost(void (*f)(void), void (*r)(void), int rounds) {
  call = f;
  ready = r;
  atomic_store(&round_, 0);
  atomic_store(&done, 0);
  pthread_t t;
  pthread_create(&t, NULL, caller, &rounds);
  int n = 0;
  for (int i = 1; i <= rounds; i++) {
    while (atomic_load(&round_) != i) {}
    for (volatile int spin = i * 7 % 600; spin > 0; spin--) {}
    pthread_kill(t, SIGUSR1);
    double start = now();
    while (atomic_load(&done) != i) {
      if (now() - start < limit) continue;
      n++;
      do {
        pthread_kill(t, SIGUSR1);
        usleep(1000);
      } while (atomic_load(&done) != i);
    }
    // The handler has run: the call is over, or it is what ended it.
    atomic_store(&round_, -i);
  }
  pthread_join(t, NULL);
  return n;
}

static void ends(void (*f)(void), void (*r)(void), int rounds) {
  int n = lost(f, r, rounds);
  if (n) printf("%d of %d signals lost\n", n, rounds);
  CHECK(n == 0);
}

static void call_read(void) {
  char b;
  while (read(in, &b, 1) != 1) {}
}
static void call_readv(void) {
  char b;
  struct iovec v[2] = {{&b, 0}, {&b, 1}};
  while (readv(in, v, 2) != 1) {}
}
static void call_recv(void) {
  char b;
  while (recv(in, &b, 1, 0) != 1) {}
}
static void take(void) {
  char b;
  while (read(in, &b, 1) != 1) {}
}
static void call_poll(void) {
  struct pollfd p = {in, POLLIN, 0};
  while (poll(&p, 1, -1) != 1) {}
  take();
}
static void call_select(void) {
  fd_set s;
  do {
    FD_ZERO(&s);
    FD_SET(in, &s);
  } while (select(in + 1, &s, NULL, NULL, NULL) != 1);
  take();
}
static int ep;
static void call_epoll(void) {
  struct epoll_event e;
  while (epoll_wait(ep, &e, 1, -1) != 1) {}
  take();
}
static char big[1 << 16];
static void call_write(void) {
  // The pipe is full until the handler empties it.
  while (write(out, big, sizeof big) <= 0) {}
}

static void on_pipe(void (*f)(void)) {
  int p[2];
  CHECK(pipe(p) == 0);
  in = p[0], out = p[1];
  ends(f, put_byte, rounds);
  close(in);
  close(out);
}

static void on_socket(void (*f)(void)) {
  int p[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, p) == 0);
  in = p[0], out = p[1];
  ends(f, put_byte, rounds);
  close(in);
  close(out);
}

static void pipe_epoll(void) {
  int p[2];
  CHECK(pipe(p) == 0);
  in = p[0], out = p[1];
  ep = epoll_create1(0);
  struct epoll_event e = {.events = EPOLLIN};
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, in, &e) == 0);
  ends(call_epoll, put_byte, rounds);
  close(ep);
  close(in);
  close(out);
}

static void pipe_write(void) {
  int p[2];
  CHECK(pipe(p) == 0);
  in = p[0], out = p[1];
  CHECK(write(out, big, sizeof big) == sizeof big);
  ends(call_write, take_bytes, rounds / 4);
  close(in);
  close(out);
}

static struct sockaddr_un name = {.sun_family = AF_UNIX};
static socklen_t name_len;
static void connect_one(void) {
  out = socket(AF_UNIX, SOCK_STREAM, 0);
  connect(out, (struct sockaddr*)&name, name_len);
}
static void call_accept(void) {
  int fd;
  while ((fd = accept(in, NULL, NULL)) < 0) {}
  close(fd);
  close(out);
}
static void socket_accept(void) {
  in = socket(AF_UNIX, SOCK_STREAM, 0);
  name_len = offsetof(struct sockaddr_un, sun_path) + 1 +
             snprintf(name.sun_path + 1, 32, "signal_wait.%d", getpid());
  CHECK(bind(in, (struct sockaddr*)&name, name_len) == 0);
  CHECK(listen(in, 8) == 0);
  ends(call_accept, connect_one, rounds);
  close(in);
}

// What the handler ends is set up before the round's signal can come.
static pid_t child;
static void start_child(void) {
  if ((child = fork()) == 0)
    for (;;) pause();
}
static void end_child(void) { kill(child, SIGKILL); }
static void call_wait(void) {
  while (waitpid(child, NULL, 0) != child) {}
  start_child();
}
static void child_wait(void) {
  start_child();
  ends(call_wait, end_child, rounds / 20);
  end_child();
  waitpid(child, NULL, 0);
}

static void unlock(void) { flock(out, LOCK_UN); }
static void call_flock(void) {
  while (flock(in, LOCK_EX) != 0) {}
  flock(in, LOCK_UN);
  flock(out, LOCK_EX);
}
static char path[64];
static void file_flock(void) {
  in = open(path, O_RDWR | O_CREAT, 0600);
  out = open(path, O_RDWR);
  CHECK(in >= 0 && out >= 0);
  CHECK(flock(out, LOCK_EX) == 0);
  ends(call_flock, unlock, rounds);
  close(in);
  close(out);
  unlink(path);
}

static void open_end(void) { out = open(path, O_RDWR); }
static void call_open(void) {
  while ((in = open(path, O_RDONLY)) < 0) {}
  close(in);
  close(out);
}
static void fifo_open(void) {
  CHECK(mkfifo(path, 0600) == 0);
  ends(call_open, open_end, rounds);
  unlink(path);
}

// A signal does not fail a call that has no need to wait.
static atomic_int stop;
static void nothing(void) {}
static void* storm(void* arg) {
  while (!atomic_load(&stop)) {
    pthread_kill(*(pthread_t*)arg, SIGUSR1);
    for (volatile int spin = 100000; spin > 0; spin--) {}
  }
  return NULL;
}
static void ready_calls(void) {
  int p[2];
  CHECK(pipe(p) == 0);
  ready = nothing;
  pthread_t self = pthread_self(), t;
  pthread_create(&t, NULL, storm, &self);
  int failed = 0;
  char b = 0;
  for (int i = 0; i < rounds * 5; i++) {
    failed += write(p[1], &b, 1) != 1;
    struct pollfd f = {p[0], POLLIN, 0};
    failed += poll(&f, 1, -1) != 1;
    failed += read(p[0], &b, 1) != 1;
  }
  atomic_store(&stop, 1);
  pthread_join(t, NULL);
  if (failed) printf("%d of %d calls failed\n", failed, rounds * 15);
  CHECK(failed == 0);
  close(p[0]);
  close(p[1]);
}

static void pipe_read(void) { on_pipe(call_read); }
static void pipe_readv(void) { on_pipe(call_readv); }
static void pipe_poll(void) { on_pipe(call_poll); }
static void pipe_select(void) { on_pipe(call_select); }
static void socket_read(void) { on_socket(call_read); }
static void socket_recv(void) { on_socket(call_recv); }
static void socket_poll(void) { on_socket(call_poll); }

int main(int argc, char** argv) {
  if (argc > 1) rounds = atoi(argv[1]);
  if (argc > 2) limit = atof(argv[2]);
  snprintf(path, sizeof path, "/data/local/tmp/signal_wait.%d", getpid());
  struct sigaction sa = {.sa_handler = handler};
  sigaction(SIGUSR1, &sa, NULL);
  RUN(pipe_read);
  RUN(pipe_readv);
  RUN(pipe_poll);
  RUN(pipe_select);
  RUN(pipe_epoll);
  RUN(pipe_write);
  RUN(socket_read);
  RUN(socket_recv);
  RUN(socket_poll);
  RUN(socket_accept);
  RUN(child_wait);
  RUN(file_flock);
  RUN(fifo_open);
  RUN(ready_calls);
  DONE();
}
