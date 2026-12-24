// eventfd, timerfd and signalfd passed to another process over a socket are
// the same open files there, and so is the owner of an O_ASYNC file.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

static void send_fd(int sock, int fd) {
  char control[CMSG_SPACE(sizeof(int))] = {0}, byte = 0;
  struct iovec iov = {&byte, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1};
  m.msg_control = control;
  m.msg_controllen = sizeof control;
  struct cmsghdr *c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &fd, sizeof fd);
  CHECK(sendmsg(sock, &m, 0) == 1);
}

static int recv_fd(int sock, int flags) {
  char control[CMSG_SPACE(sizeof(int))], byte;
  struct iovec iov = {&byte, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1};
  m.msg_control = control;
  m.msg_controllen = sizeof control;
  int fd = -1;
  if (recvmsg(sock, &m, flags) == 1 && CMSG_FIRSTHDR(&m))
    memcpy(&fd, CMSG_DATA(CMSG_FIRSTHDR(&m)), sizeof fd);
  return fd;
}

// Runs `peer` in a child, which inherits none of the files: it is made
// before them. Both ends of `pair` pass turns.
static int pair[2];
static pid_t child;
static void start(int (*peer)(int)) {
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
  child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    alarm(10);
    close(pair[0]);
    _exit(peer(pair[1]));
  }
  close(pair[1]);
}

static void turn(int sock) {
  char c = 0;
  write(sock, &c, 1);
}
static void wait_turn(int sock) {
  char c;
  read(sock, &c, 1);
}

static int ended(void) {
  int status = -1;
  close(pair[0]);
  waitpid(child, &status, 0);
  return status;
}

// Leaves the child with the line that failed.
#define MUST(cond)                                                \
  do {                                                            \
    if (!(cond)) {                                                \
      printf("peer:%d: %s (errno %d)\n", __LINE__, #cond, errno); \
      fflush(stdout);                                             \
      return 1;                                                   \
    }                                                             \
  } while (0)

static int event_peer(int sock) {
  uint64_t n;
  struct stat st;
  char link[64] = {0}, path[32];
  int fd = recv_fd(sock, MSG_CMSG_CLOEXEC);
  MUST(fd >= 0 && fcntl(fd, F_GETFD) == FD_CLOEXEC);
  snprintf(path, sizeof path, "/proc/self/fd/%d", fd);
  MUST(readlink(path, link, sizeof link - 1) > 0 && strstr(link, "[eventfd]"));
  MUST(fstat(fd, &st) == 0 && !S_ISSOCK(st.st_mode) && !S_ISFIFO(st.st_mode));
  MUST(read(fd, &n, 8) == 8 && n == 5);
  turn(sock);
  MUST(read(fd, &n, 8) == 8 && n == 7);  // waits for the sender's write
  int ep = epoll_create1(0);
  struct epoll_event ev = {.events = EPOLLIN};
  MUST(epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0);
  MUST(epoll_wait(ep, &ev, 1, 0) == 0);
  turn(sock);
  MUST(epoll_wait(ep, &ev, 1, 5000) == 1 && ev.events == EPOLLIN);
  n = 3;
  MUST(write(fd, &n, 8) == 8);
  turn(sock);
  wait_turn(sock);
  // The sender closed its descriptor.
  MUST(read(fd, &n, 8) == 8 && n == 1);
  MUST(fcntl(fd, F_SETFL, O_NONBLOCK) == 0);
  MUST(read(fd, &n, 8) == -1 && errno == EAGAIN);
  return 0;
}

static void an_eventfd(void) {
  start(event_peer);
  int fd = eventfd(5, 0);
  uint64_t n = 7;
  send_fd(pair[0], fd);
  wait_turn(pair[0]);
  usleep(20000);
  CHECK(write(fd, &n, 8) == 8);
  wait_turn(pair[0]);
  n = 1;
  CHECK(write(fd, &n, 8) == 8);
  wait_turn(pair[0]);
  CHECK(read(fd, &n, 8) == 8 && n == 4);
  n = 1;
  CHECK(write(fd, &n, 8) == 8);
  close(fd);
  turn(pair[0]);
  CHECK(ended() == 0);
}

static int semaphore_peer(int sock) {
  uint64_t n;
  int fd = recv_fd(sock, 0);
  MUST(fcntl(fd, F_GETFD) == 0 && fcntl(fd, F_GETFL) & O_NONBLOCK);
  MUST(read(fd, &n, 8) == 8 && n == 1);
  MUST(read(fd, &n, 8) == 8 && n == 1);
  MUST(read(fd, &n, 8) == -1 && errno == EAGAIN);
  return 0;
}

static void a_semaphore_in_flight(void) {
  start(semaphore_peer);
  int fd = eventfd(2, EFD_SEMAPHORE | EFD_NONBLOCK);
  send_fd(pair[0], fd);
  close(fd);
  CHECK(ended() == 0);
}

static int timer_peer(int sock) {
  uint64_t n;
  struct itimerspec t;
  int fd = recv_fd(sock, 0);
  MUST(timerfd_gettime(fd, &t) == 0);
  MUST(t.it_interval.tv_sec == 100 && t.it_value.tv_sec >= 90);
  struct pollfd p = {.fd = fd, .events = POLLIN};
  MUST(poll(&p, 1, 0) == 0);
  // Set here, it expires for the sender too.
  struct itimerspec soon = {{0, 0}, {0, 20000000}};
  MUST(timerfd_settime(fd, 0, &soon, 0) == 0);
  turn(sock);
  wait_turn(sock);
  // Set by the sender, it expires here.
  MUST(poll(&p, 1, 5000) == 1);
  MUST(read(fd, &n, 8) == 8 && n == 1);
  return 0;
}

static void a_timerfd(void) {
  start(timer_peer);
  int fd = timerfd_create(CLOCK_MONOTONIC, 0);
  struct itimerspec t = {{100, 0}, {100, 0}};
  CHECK(timerfd_settime(fd, 0, &t, 0) == 0);
  send_fd(pair[0], fd);
  wait_turn(pair[0]);
  uint64_t n;
  CHECK(read(fd, &n, 8) == 8 && n == 1);
  struct itimerspec soon = {{0, 0}, {0, 20000000}};
  CHECK(timerfd_settime(fd, 0, &soon, 0) == 0);
  close(fd);
  turn(pair[0]);
  CHECK(ended() == 0);
}

// Nothing but the message has the timer for a while.
static int flight_peer(int sock) {
  uint64_t n;
  struct itimerspec t;
  wait_turn(sock);
  usleep(30000);
  for (int i = 0; i < 2; i++) {
    int fd = recv_fd(sock, 0);
    struct pollfd p = {.fd = fd, .events = POLLIN};
    MUST(fcntl(fd, F_GETFL) & O_NONBLOCK);
    if (i == 0) MUST(read(fd, &n, 8) == 8 && n == 1);
    MUST(read(fd, &n, 8) == -1 && errno == EAGAIN);
    MUST(poll(&p, 1, 0) == 0);
    if (i == 1) MUST(timerfd_gettime(fd, &t) == 0 && t.it_value.tv_sec > 50);
    struct itimerspec soon = {{0, 0}, {0, 20000000}};
    MUST(timerfd_settime(fd, 0, &soon, 0) == 0);
    MUST(poll(&p, 1, 5000) == 1);
    MUST(read(fd, &n, 8) == 8 && n == 1);
  }
  return 0;
}

static void a_timerfd_in_flight(void) {
  start(flight_peer);
  int other[2];
  turn(pair[0]);
  for (int i = 0; i < 2; i++) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    struct itimerspec t = {{0, 0}, {i ? 100 : 0, 1000000}};
    CHECK(timerfd_settime(fd, 0, &t, 0) == 0);
    usleep(5000);
    send_fd(pair[0], fd);
    close(fd);
  }
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, other) == 0);
  close(other[0]);
  close(other[1]);
  CHECK(ended() == 0);
}

// A signalfd reads the signals of the process that reads.
static int signal_peer(int sock) {
  sigset_t set;
  struct signalfd_siginfo si;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  sigaddset(&set, SIGUSR2);
  sigprocmask(SIG_BLOCK, &set, 0);
  int fd = recv_fd(sock, 0);
  MUST(fcntl(fd, F_GETFL) & O_NONBLOCK);
  MUST(read(fd, &si, sizeof si) == -1 && errno == EAGAIN);
  kill(getpid(), SIGUSR2);
  MUST(read(fd, &si, sizeof si) == -1 && errno == EAGAIN);
  kill(getpid(), SIGUSR1);
  struct pollfd p = {.fd = fd, .events = POLLIN};
  MUST(poll(&p, 1, 5000) == 1);
  MUST(read(fd, &si, sizeof si) == sizeof si && si.ssi_signo == SIGUSR1);
  turn(sock);
  wait_turn(sock);
  // The sender changed the mask.
  MUST(read(fd, &si, sizeof si) == sizeof si && si.ssi_signo == SIGUSR2);
  return 0;
}

static void a_signalfd(void) {
  start(signal_peer);
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  int fd = signalfd(-1, &set, SFD_NONBLOCK);
  send_fd(pair[0], fd);
  wait_turn(pair[0]);
  sigaddset(&set, SIGUSR2);
  CHECK(signalfd(fd, &set, 0) == fd);
  turn(pair[0]);
  CHECK(ended() == 0);
  close(fd);
}

// A file passed on again, and to the process itself.
static int relay_peer(int sock) {
  uint64_t n;
  int own[2], fd = recv_fd(sock, 0);
  MUST(socketpair(AF_UNIX, SOCK_DGRAM, 0, own) == 0);
  send_fd(own[0], fd);
  int again = recv_fd(own[1], 0);
  n = 4;
  MUST(write(again, &n, 8) == 8);
  MUST(read(fd, &n, 8) == 8 && n == 4);
  MUST(write(fd, &n, 8) == 8);
  close(fd);
  send_fd(sock, again);
  close(again);
  return 0;
}

static void passed_on(void) {
  start(relay_peer);
  int fd = eventfd(0, 0);
  send_fd(pair[0], fd);
  int back = recv_fd(pair[0], 0);
  uint64_t n;
  CHECK(back >= 0 && back != fd);
  CHECK(read(fd, &n, 8) == 8 && n == 4);
  CHECK(write(fd, &n, 8) == 8 && read(back, &n, 8) == 8 && n == 4);
  CHECK(ended() == 0);
  close(fd);
  close(back);
}

// A socket whose data waits is passed as itself.
static void a_socket_with_data(void) {
  int own[2], data[2];
  char b[32];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, own) == 0);
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, data) == 0);
  CHECK(write(data[0], "sixteen or more bytes", 21) == 21);
  send_fd(own[0], data[1]);
  int fd = recv_fd(own[1], 0);
  CHECK(read(fd, b, sizeof b) == 21 && memcmp(b, "sixteen or more bytes", 21) == 0);
  close(fd);
  for (int i = 0; i < 2; i++) close(own[i]), close(data[i]);
}

static volatile sig_atomic_t got, from, reason;
static void on_io(int sig, siginfo_t *si, void *ctx) {
  got++;
  from = si->si_fd;
  reason = si->si_code;
}

static void hear(int sig) {
  struct sigaction sa = {.sa_sigaction = on_io, .sa_flags = SA_SIGINFO | SA_RESTART};
  sigaction(sig, &sa, 0);
  got = 0;
}

// Waits for `n` signals, and a while longer for one too many.
static int heard(int n) {
  for (int i = 0; i < 200 && got < n; i++) usleep(10000);
  usleep(100000);
  return got;
}

// The receiver has a file that sends its owner, the sender, signals.
static int owned_peer(int sock) {
  for (int i = 0; i < 2; i++) {
    int fd = recv_fd(sock, 0);
    struct f_owner_ex owner;
    MUST(fcntl(fd, F_GETSIG) == SIGRTMIN + 3);
    MUST(fcntl(fd, F_GETOWN_EX, &owner) == 0);
    MUST(owner.type == F_OWNER_TID && owner.pid == getppid());
    MUST(fcntl(fd, F_GETFL) & O_ASYNC);
    turn(sock);
    wait_turn(sock);
    // A change is the sender's too, which has closed it by the second turn.
    MUST(fcntl(fd, F_SETSIG, SIGRTMIN + 4) == 0);
    turn(sock);
    wait_turn(sock);
    MUST(fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) & ~O_ASYNC) == 0);
    turn(sock);
    wait_turn(sock);
    close(fd);
  }
  return 0;
}

static void owner_and_peer(void) {
  hear(SIGRTMIN + 3);
  hear(SIGRTMIN + 4);
  start(owned_peer);
  for (int i = 0; i < 2; i++) {
    int fds[2];
    CHECK((i ? pipe(fds) : socketpair(AF_UNIX, SOCK_STREAM, 0, fds)) == 0);
    struct f_owner_ex owner = {F_OWNER_TID, gettid()};
    CHECK(fcntl(fds[0], F_SETOWN_EX, &owner) == 0);
    CHECK(fcntl(fds[0], F_SETSIG, SIGRTMIN + 3) == 0);
    CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0);
    send_fd(pair[0], fds[0]);
    wait_turn(pair[0]);
    got = 0;
    CHECK(write(fds[1], "a", 1) == 1);
    CHECK(heard(1) == 1 && from == fds[0] && reason == POLL_IN);
    turn(pair[0]);
    wait_turn(pair[0]);
    CHECK(fcntl(fds[0], F_GETSIG) == SIGRTMIN + 4);
    // Only the receiver has it now.
    int was = fds[0];
    close(fds[0]);
    got = 0;
    CHECK(write(fds[1], "b", 1) == 1);
    CHECK(heard(1) == 1 && from == was && reason == POLL_IN);
    turn(pair[0]);
    wait_turn(pair[0]);
    got = 0;
    CHECK(write(fds[1], "c", 1) == 1);
    CHECK(heard(0) == 0);
    turn(pair[0]);
    close(fds[1]);
  }
  CHECK(ended() == 0);
}

// Not in the first process: a namespace's init takes no such signal from
// another one here.
static void an_owner(void) {
  int status = -1, before = failures;
  fflush(stdout);
  pid_t pid = fork();
  if (pid == 0) {
    owner_and_peer();
    fflush(stdout);
    _exit(failures != before);
  }
  waitpid(pid, &status, 0);
  CHECK(status == 0);
}

// Received by the process that sent it, a file still signals once, as long
// as one of its descriptors is open.
static void an_owner_here(void) {
  int own[2], fds[2];
  hear(SIGRTMIN + 3);
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, own) == 0 && pipe(fds) == 0);
  CHECK(fcntl(fds[0], F_SETOWN, getpid()) == 0);
  CHECK(fcntl(fds[0], F_SETSIG, SIGRTMIN + 3) == 0);
  CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0);
  send_fd(own[0], fds[0]);
  int fd = recv_fd(own[1], 0);
  CHECK(fcntl(fd, F_GETSIG) == SIGRTMIN + 3);
  CHECK(write(fds[1], "a", 1) == 1);
  CHECK(heard(1) == 1);
  close(fds[0]);
  CHECK(write(fds[1], "b", 1) == 1);
  CHECK(heard(2) == 2);
  close(fd);
  close(fds[1]);
  close(own[0]);
  close(own[1]);
}

// In flight, with an eventfd, whose owner no signal goes to.
static void an_owner_in_flight(void) {
  int own[2], fds[2], event = eventfd(5, 0);
  uint64_t n;
  hear(SIGRTMIN + 3);
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, own) == 0 && pipe(fds) == 0);
  CHECK(fcntl(fds[0], F_SETOWN, getpid()) == 0);
  CHECK(fcntl(fds[0], F_SETSIG, SIGRTMIN + 3) == 0);
  CHECK(fcntl(fds[0], F_SETFL, O_ASYNC) == 0);
  CHECK(fcntl(event, F_SETSIG, SIGRTMIN + 5) == 0);
  send_fd(own[0], fds[0]);
  send_fd(own[0], event);
  int low = event;
  close(fds[0]);
  close(event);
  int fd = recv_fd(own[1], 0);
  event = recv_fd(own[1], 0);
  // Nothing else of theirs has taken a number.
  CHECK(fd == low && event == fds[0]);
  CHECK(fcntl(event, F_GETSIG) == SIGRTMIN + 5);
  CHECK(read(event, &n, 8) == 8 && n == 5);
  CHECK(write(fds[1], "a", 1) == 1);
  CHECK(heard(1) == 1);
  close(fd);
  close(event);
  close(fds[1]);
  close(own[0]);
  close(own[1]);
}

int main(void) {
  RUN(an_eventfd);
  RUN(a_semaphore_in_flight);
  RUN(a_timerfd);
  RUN(a_timerfd_in_flight);
  RUN(a_signalfd);
  RUN(passed_on);
  RUN(a_socket_with_data);
  RUN(an_owner);
  RUN(an_owner_here);
  RUN(an_owner_in_flight);
  DONE();
}
