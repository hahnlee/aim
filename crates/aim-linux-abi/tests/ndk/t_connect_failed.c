// A TCP socket whose connection failed: the connect that reports the error
// leaves it unconnected (`__inet_stream_connect`), for each of its holders;
// until then it is shut both ways. And receives of no bytes.
#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static struct sockaddr_in there;
static socklen_t size = sizeof there;

static int to(int fd) { return connect(fd, (struct sockaddr*)&there, size); }

static short polled(int fd, int ms) {
  struct pollfd p = {fd, POLLIN | POLLOUT | POLLRDHUP, 0};
  return poll(&p, 1, ms) == 1 ? p.revents : 0;
}

static int bound(void) {
  int fd = socket(AF_INET, SOCK_STREAM, 0);
  there.sin_family = AF_INET;
  there.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  there.sin_port = 0;
  if (bind(fd, (struct sockaddr*)&there, size) || getsockname(fd, (struct sockaddr*)&there, &size)) {
    return -1;
  }
  return fd;
}

static int unconnected(int fd) {
  char c;
  struct epoll_event e = {.events = EPOLLIN | EPOLLRDHUP}, out = {0};
  int ep = epoll_create1(0);
  epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e);
  int n = epoll_wait(ep, &out, 1, 1000);
  close(ep);
  return polled(fd, 0) == (POLLOUT | POLLHUP) && n == 1 && out.events == EPOLLHUP &&
         recv(fd, &c, 1, 0) == -1 && errno == ENOTCONN && read(fd, &c, 1) == -1 &&
         errno == ENOTCONN && send(fd, "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE;
}

static void refused(void) {
  char c;
  int status;
  int fd = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(to(fd) == -1 && errno == ECONNREFUSED);
  CHECK(unconnected(fd));
  if (fork() == 0) {
    _exit(!unconnected(fd));
  }
  CHECK(wait(&status) > 0 && status == 0);
  // Shut for receiving, it reads as ended.
  CHECK(shutdown(fd, SHUT_RD) == -1 && errno == ENOTCONN);
  CHECK(recv(fd, &c, 1, 0) == 0);
  close(fd);
}

// A later connect reports the failure, not a connection.
static void refused_later(void) {
  int fd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
  CHECK(to(fd) == -1 && errno == EINPROGRESS);
  CHECK((polled(fd, 5000) & (POLLIN | POLLERR | POLLHUP)) == (POLLIN | POLLERR | POLLHUP));
  CHECK(to(fd) == -1 && errno == ECONNREFUSED);
  CHECK(unconnected(fd));
  close(fd);
}

// SO_ERROR takes the error alone.
static void error_taken(void) {
  char c;
  int fd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
  CHECK(to(fd) == -1 && errno == EINPROGRESS);
  CHECK(polled(fd, 5000) & POLLERR);
  int error = 0;
  socklen_t n = sizeof error;
  CHECK(getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &n) == 0 && error == ECONNREFUSED);
  CHECK(recv(fd, &c, 1, 0) == 0);
  CHECK(to(fd) == -1 && errno == ECONNABORTED);
  CHECK(unconnected(fd));
  close(fd);
}

// A receive of no bytes waits for data; a read of none does not.
static void connected(void) {
  char c;
  int l = bound();
  CHECK(l >= 0 && listen(l, 1) == 0);
  int fd = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
  CHECK(to(fd) == -1 && errno == EINPROGRESS);
  CHECK(polled(fd, 5000) == POLLOUT);
  CHECK(to(fd) == 0);
  CHECK(to(fd) == -1 && errno == EISCONN);
  int peer = accept(l, NULL, NULL);
  CHECK(recv(fd, &c, 0, 0) == -1 && errno == EAGAIN);
  CHECK(read(fd, &c, 0) == 0);
  CHECK(write(peer, "ab", 2) == 2);
  CHECK(polled(fd, 5000) & POLLIN);
  CHECK(recv(fd, &c, 0, 0) == 0);
  CHECK(recv(fd, &c, 1, 0) == 1 && c == 'a');
  close(peer);
  close(fd);
  close(l);
  int s[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
  CHECK(recv(s[0], &c, 0, MSG_DONTWAIT) == -1 && errno == EAGAIN);
  CHECK(read(s[0], &c, 0) == 0);
}

int main(void) {
  alarm(20);
  close(bound());
  RUN(refused);
  RUN(refused_later);
  RUN(error_taken);
  RUN(connected);
  DONE();
}
