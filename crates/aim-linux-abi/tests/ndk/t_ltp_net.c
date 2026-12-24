// What LTP's socket, poll, epoll and splice tests found to differ from
// Linux.
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/sendfile.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

static const char* dir;

#define FAILS(call, error) CHECK((call) == -1 && errno == (error))

static void creation(void) {
  int v[2];
  FAILS(socket(AF_INET, 75, 0), EINVAL);
  FAILS(socket(AF_INET, SOCK_STREAM, IPPROTO_UDP), EPROTONOSUPPORT);
  FAILS(socket(AF_INET, SOCK_DGRAM, IPPROTO_TCP), EPROTONOSUPPORT);
  FAILS(socket(AF_INET, SOCK_RAW, 0), EPROTONOSUPPORT);
  FAILS(socket(AF_INET, SOCK_SEQPACKET, 0), ESOCKTNOSUPPORT);
  FAILS(socket(AF_UNIX, SOCK_RDM, 0), ESOCKTNOSUPPORT);
  FAILS(socketpair(AF_INET, SOCK_STREAM, 0, v), EOPNOTSUPP);
  FAILS(socketpair(AF_INET, SOCK_STREAM, IPPROTO_ICMP, v), EPROTONOSUPPORT);
  CHECK(socketpair(AF_UNIX, SOCK_RAW, AF_UNIX, v) == 0);
  close(v[0]);
  close(v[1]);
}

static void arguments(void) {
  int v[2], path = open(dir, O_PATH), t = socket(AF_INET, SOCK_STREAM, 0);
  struct sockaddr_in a;
  struct iovec iov[1025] = {};
  struct msghdr m = {.msg_iov = iov, .msg_iovlen = 1025};
  socklen_t l = -1;
  int on;
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, v) == 0);
  // libnetd_client's wrapper reads the address itself.
  FAILS(syscall(SYS_connect, t, (void*)8, sizeof a), EFAULT);
  FAILS(getsockname(t, (struct sockaddr*)&a, &l), EINVAL);
  FAILS(getpeername(v[0], (struct sockaddr*)&a, &l), EINVAL);
  FAILS(getsockopt(t, SOL_SOCKET, SO_OOBINLINE, &on, &l), EINVAL);
  l = sizeof on;
  FAILS(getsockopt(t, IPPROTO_UDP, 1, &on, &l), EOPNOTSUPP);
  FAILS(setsockopt(v[0], IPPROTO_TCP, 1, &l, sizeof l), EOPNOTSUPP);
  CHECK(getsockopt(v[0], SOL_SOCKET, SO_SNDLOWAT, &on, &l) == 0 && on == 1);
  FAILS(setsockopt(v[0], SOL_SOCKET, SO_SNDLOWAT, &on, l), ENOPROTOOPT);
  FAILS(recvmsg(v[0], &m, 0), EMSGSIZE);
  FAILS(accept(path, NULL, NULL), EBADF);
  close(path);
  close(t);
  close(v[0]);
  close(v[1]);
}

// tcp_sendmsg uses no address, and a read of an empty error queue fails.
static void connected_tcp(void) {
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  struct sockaddr_in other = {.sin_family = 47};
  socklen_t l = sizeof a;
  char c;
  int s = socket(AF_INET, SOCK_STREAM, 0), t = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(bind(s, (struct sockaddr*)&a, l) == 0 && listen(s, 1) == 0);
  CHECK(getsockname(s, (struct sockaddr*)&a, &l) == 0);
  CHECK(connect(t, (struct sockaddr*)&a, l) == 0);
  int r = accept(s, NULL, NULL);
  CHECK(sendto(t, "a", 1, 0, (struct sockaddr*)&other, sizeof other) == 1);
  FAILS(syscall(SYS_sendto, t, "a", 1, 0, (void*)8, sizeof other), EFAULT);
  FAILS(recv(r, &c, 1, MSG_ERRQUEUE), EAGAIN);
  l = -1;
  FAILS(recvfrom(r, &c, 1, 0, (struct sockaddr*)&other, &l), EINVAL);
  CHECK(send(t, "a", 1, 0) == 1);
  CHECK(recv(r, &c, 1, 0) == 1);
  close(r);
  close(s);
  close(t);
}

static void recvmmsg_timeout(void) {
  int v[2];
  char data[2];
  struct iovec iov[2] = {{data, 1}, {data + 1, 1}};
  struct mmsghdr m[2] = {{.msg_hdr = {.msg_iov = iov, .msg_iovlen = 1}},
                         {.msg_hdr = {.msg_iov = iov + 1, .msg_iovlen = 1}}};
  struct timespec t = {-1, 0};
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, v) == 0);
  FAILS(recvmmsg(v[0], m, 2, 0, &t), EINVAL);
  t = (struct timespec){1, 1000000001};
  FAILS(recvmmsg(v[0], m, 2, 0, &t), EINVAL);
  FAILS(syscall(SYS_recvmmsg, v[0], m, 2, 0, (void*)8), EFAULT);
  // The timeout ends the call after the first message.
  CHECK(send(v[1], "a", 1, 0) == 1);
  t = (struct timespec){0, 0};
  CHECK(recvmmsg(v[0], m, 2, 0, &t) == 1 && t.tv_sec == 0 && t.tv_nsec == 0);
  CHECK(send(v[1], "a", 1, 0) == 1 && send(v[1], "b", 1, 0) == 1);
  t = (struct timespec){9, 0};
  CHECK(recvmmsg(v[0], m, 2, 0, &t) == 2 && t.tv_sec == 8);
  close(v[0]);
  close(v[1]);
}

// A port below 1024 takes CAP_NET_BIND_SERVICE.
static void privileged_port(void) {
  FORK_OR_SKIP(p);
  if (p == 0) {
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_port = htons(463)};
    if (setuid(10123)) _exit(1);
    int s = socket(AF_INET, SOCK_STREAM, 0);
    _exit(bind(s, (struct sockaddr*)&a, sizeof a) == -1 && errno == EACCES ? 0 : 2);
  }
  int status;
  CHECK(waitpid(p, &status, 0) == p && status == 0);
}

static void exhausted_descriptors(void) {
  struct rlimit old, low;
  CHECK(getrlimit(RLIMIT_NOFILE, &old) == 0);
  low = old;
  low.rlim_cur = 64;
  CHECK(setrlimit(RLIMIT_NOFILE, &low) == 0);
  int fds[64], n = 0;
  while (n < 64 && (fds[n] = dup(1)) >= 0) n++;
  int error = errno, ep = epoll_create1(0), epoll_error = errno;
  while (n > 0) close(fds[--n]);
  setrlimit(RLIMIT_NOFILE, &old);
  CHECK(error == EMFILE && ep == -1 && epoll_error == EMFILE);
}

static void files_without_poll(void) {
  char path[256];
  snprintf(path, sizeof path, "%s/plain", dir);
  int file = open(path, O_RDWR | O_CREAT, 0600), memory = memfd_create("m", 0);
  int ep = epoll_create1(0);
  struct pollfd p = {file, POLLIN | POLLOUT | POLLPRI, 0};
  CHECK(poll(&p, 1, 0) == 1 && p.revents == (POLLIN | POLLOUT));
  struct epoll_event e = {.events = EPOLLIN};
  FAILS(epoll_ctl(ep, EPOLL_CTL_ADD, memory, &e), EPERM);
  close(ep);
  close(file);
  close(memory);
  unlink(path);
}

// Every ready file has its turn when there is no room for all.
static void epoll_turns(void) {
  enum { FILES = 5, ROUNDS = 4 };
  int fds[FILES][2], count[FILES] = {}, ep = epoll_create1(0);
  for (int i = 0; i < FILES; i++) {
    struct epoll_event e = {.events = EPOLLIN, .data.u32 = i};
    CHECK(pipe(fds[i]) == 0 && write(fds[i][1], "a", 1) == 1);
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fds[i][0], &e) == 0);
  }
  for (int i = 0; i < FILES * ROUNDS / 2; i++) {
    struct epoll_event e[2];
    CHECK(epoll_wait(ep, e, 2, 0) == 2);
    count[e[0].data.u32]++;
    count[e[1].data.u32]++;
  }
  for (int i = 0; i < FILES; i++) {
    CHECK(count[i] == ROUNDS);
    close(fds[i][0]);
    close(fds[i][1]);
  }
  close(ep);
}

static void handler(int signal) {}

// The wait's own mask, not the thread's, decides which signals end it.
static void epoll_masks(void) {
  sigset_t one, none, old;
  sigemptyset(&none);
  sigemptyset(&one);
  sigaddset(&one, SIGUSR1);
  struct sigaction action = {.sa_handler = handler};
  sigaction(SIGUSR1, &action, NULL);
  int v[2], ep = epoll_create1(0);
  struct epoll_event e = {.events = EPOLLIN};
  CHECK(pipe(v) == 0 && epoll_ctl(ep, EPOLL_CTL_ADD, v[0], &e) == 0);
  for (int blocked = 0; blocked < 2; blocked++) {
    // Sent before the wait and during it.
    for (int before = 0; before < 2; before++) {
      if (before && !blocked) sigprocmask(SIG_BLOCK, &one, &old);
      pid_t parent = getpid();
      FORK_OR_SKIP(p);
      if (p == 0) {
        if (!before) usleep(50000);
        kill(parent, SIGUSR1);
        usleep(50000);
        write(v[1], "a", 1);
        _exit(0);
      }
      if (before && !blocked) usleep(20000);
      int n = epoll_pwait(ep, &e, 1, 3000, blocked ? &one : &none);
      int error = errno;
      if (before && !blocked) sigprocmask(SIG_SETMASK, &old, NULL);
      CHECK(waitpid(p, NULL, 0) == p);
      errno = error;
      if (blocked)
        CHECK(n == 1);
      else
        CHECK(n == -1 && errno == EINTR);
      char c;
      CHECK(read(v[0], &c, 1) == 1);
    }
  }
  close(ep);
  close(v[0]);
  close(v[1]);
}

// A stream holds a write of Linux's default size with nobody reading.
static void stream_buffer(void) {
  static char data[65536];
  int v[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, v) == 0);
  CHECK(write(v[0], data, sizeof data) == sizeof data);
  close(v[0]);
  close(v[1]);
}

static void splices(void) {
  char path[256];
  snprintf(path, sizeof path, "%s/spliced", dir);
  int file = open(path, O_RDWR | O_CREAT | O_APPEND, 0600), v[2], at = open(dir, O_RDONLY);
  int other = open(path, O_RDWR);
  loff_t zero = 0;
  CHECK(pipe(v) == 0 && write(v[1], "abc", 3) == 3 && write(file, "abc", 3) == 3);
  FAILS(splice(v[0], NULL, file, NULL, 1, 0), EINVAL);
  FAILS(splice(file, NULL, other, NULL, 1, 0), EINVAL);
  FAILS(splice(v[0], &zero, other, NULL, 1, 0), ESPIPE);
  FAILS(splice(other, NULL, v[1], &zero, 1, 0), ESPIPE);
  FAILS(splice(at, NULL, v[1], NULL, 1, 0), EINVAL);
  int maps = open("/proc/self/maps", O_RDONLY);
  FAILS(splice(v[0], NULL, maps, NULL, 1, 0), EBADF);
  close(maps);
  CHECK(splice(v[0], NULL, other, NULL, 3, 0) == 3);
  // sendfile writes the offset back whatever it sent.
  off_t* offset = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  FAILS(sendfile(v[1], other, offset, 0), EFAULT);
  munmap(offset, 4096);
  close(file);
  close(other);
  close(at);
  close(v[0]);
  close(v[1]);
  unlink(path);
}

// A process's state is its main thread's.
static void process_state(void) {
  FORK_OR_SKIP(p);
  if (p == 0) {
    for (;;) pause();
  }
  char path[64], line[256], state = 0;
  snprintf(path, sizeof path, "/proc/%d/stat", p);
  for (int i = 0; i < 100 && state != 'S'; i++, usleep(10000)) {
    FILE* f = fopen(path, "re");
    CHECK(f && fgets(line, sizeof line, f));
    fclose(f);
    state = strrchr(line, ')')[2];
  }
  CHECK(state == 'S');
  kill(p, SIGKILL);
  CHECK(waitpid(p, NULL, 0) == p);
}

int main(int argc, char** argv) {
  dir = argc > 1 ? argv[1] : ".";
  RUN(creation);
  RUN(arguments);
  RUN(connected_tcp);
  RUN(recvmmsg_timeout);
  RUN(privileged_port);
  RUN(exhausted_descriptors);
  RUN(files_without_poll);
  RUN(epoll_turns);
  RUN(epoll_masks);
  RUN(stream_buffer);
  RUN(splices);
  RUN(process_state);
  DONE();
}
