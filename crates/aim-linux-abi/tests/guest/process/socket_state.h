// What Linux keeps in the `struct sock`, seen by every holder of the socket:
// a fork child, an execed program and a receiver of SCM_RIGHTS.
#include <netinet/in.h>
#include <netinet/tcp.h>

enum { TCP, PORT_ZERO, PASSCRED, SHUT, GONE, SOCKETS };

static int int_option(int fd, int level, int option) {
  int value = -1;
  socklen_t size = sizeof(value);
  CHECK(getsockopt(fd, level, option, &value, &size) == 0, "option %d:%d", level, option);
  return value;
}

static void set_option(int fd, int level, int option, int value) {
  CHECK(setsockopt(fd, level, option, &value, sizeof(value)) == 0, "option %d:%d", level, option);
}

static int readable(int fd) {
  struct pollfd p = {fd, POLLIN, 0};
  CHECK(poll(&p, 1, 0) >= 0, "poll");
  return (p.revents & POLLIN) != 0;
}

static void check_device(int fd, const char* expected) {
  char device[16] = "?";
  socklen_t size = sizeof(device);
  CHECK(getsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, device, &size) == 0, "bound device");
  CHECK(strcmp(device, expected) == 0, "bound to %s, not %s", device, expected);
}

// Another holder of the sockets: finds what their creator set and changes it.
static void change_socket_state(const int* s) {
  CHECK(int_option(s[TCP], SOL_SOCKET, SO_MARK) == 7, "mark");
  CHECK(int_option(s[TCP], IPPROTO_TCP, TCP_USER_TIMEOUT) == 5000, "user timeout");
  check_device(s[TCP], "lo");
  struct sockaddr_in peer;
  socklen_t size = sizeof(peer);
  CHECK(getpeername(s[PORT_ZERO], (struct sockaddr*)&peer, &size) == 0 && peer.sin_port == 0,
        "peer port %d", ntohs(peer.sin_port));
  CHECK(int_option(s[PASSCRED], SOL_SOCKET, SO_PASSCRED) == 1, "passcred");
  CHECK(readable(s[SHUT]), "the shutdown before");
  char byte;
  CHECK(recv(s[GONE], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN, "the peer that closed");

  set_option(s[TCP], SOL_SOCKET, SO_MARK, 9);
  CHECK(setsockopt(s[TCP], SOL_SOCKET, SO_BINDTODEVICE, "", 0) == 0, "unbind");
  set_option(s[PASSCRED], SOL_SOCKET, SO_PASSCRED, 0);
  CHECK(shutdown(s[PASSCRED], SHUT_RD) == 0, "shutdown");
}

// argv: "socketstate" and the descriptors.
static void exec_socket_state(char** argv) {
  int s[SOCKETS];
  for (int i = 0; i < SOCKETS; i++) s[i] = atoi(argv[i + 1]);
  change_socket_state(s);
  exit(0);
}

static void receive_socket_state(int channel) {
  char byte, control[CMSG_SPACE(SOCKETS * sizeof(int))];
  struct iovec iov = {&byte, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
  CHECK(recvmsg(channel, &m, 0) == 1, "receive the sockets");
  int s[SOCKETS];
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  CHECK(c != NULL && c->cmsg_len == CMSG_LEN(sizeof(s)), "the sockets' message");
  memcpy(s, CMSG_DATA(c), sizeof(s));
  change_socket_state(s);
}

static void send_sockets(int channel, const int* s) {
  char byte = 1, control[CMSG_SPACE(SOCKETS * sizeof(int))] = {0};
  struct iovec iov = {&byte, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(SOCKETS * sizeof(int));
  memcpy(CMSG_DATA(c), s, SOCKETS * sizeof(int));
  CHECK(sendmsg(channel, &m, 0) == 1, "send the sockets");
}

static void socket_state_shared(void) {
  enum { FORK, EXEC, RIGHTS, WAYS };
  for (int way = FORK; way < WAYS; way++) {
    int channel[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, channel) == 0, "channel");
    pid_t child = -1;
    if (way == RIGHTS && (child = fork()) == 0) {
      receive_socket_state(channel[1]);
      _exit(0);
    }
    int s[SOCKETS], gone[2];
    s[TCP] = socket(AF_INET, SOCK_STREAM, 0);
    set_option(s[TCP], SOL_SOCKET, SO_MARK, 7);
    set_option(s[TCP], IPPROTO_TCP, TCP_USER_TIMEOUT, 5000);
    CHECK(setsockopt(s[TCP], SOL_SOCKET, SO_BINDTODEVICE, "lo", 3) == 0, "bind to lo");
    s[PORT_ZERO] = socket(AF_INET, SOCK_DGRAM, 0);
    struct sockaddr_in zero = {.sin_family = AF_INET, .sin_addr = {htonl(INADDR_LOOPBACK)}};
    CHECK(connect(s[PORT_ZERO], (struct sockaddr*)&zero, sizeof(zero)) == 0, "connect to port 0");
    s[PASSCRED] = socket(AF_UNIX, SOCK_STREAM, 0);
    set_option(s[PASSCRED], SOL_SOCKET, SO_PASSCRED, 1);
    s[SHUT] = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(shutdown(s[SHUT], SHUT_RD) == 0, "shutdown");
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, gone) == 0, "datagram pair");
    s[GONE] = gone[0];
    close(gone[1]);
    if (way == RIGHTS) {
      send_sockets(channel[0], s);
    } else if ((child = fork()) == 0) {
      if (way == FORK) {
        change_socket_state(s);
        _exit(0);
      }
      char fds[SOCKETS][12], *argv[SOCKETS + 2] = {"socketstate"};
      for (int i = 0; i < SOCKETS; i++) {
        snprintf(fds[i], sizeof(fds[i]), "%d", s[i]);
        argv[i + 1] = fds[i];
      }
      execve(self_path, argv, NULL);
      _exit(127);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && status == 0, "holder %d: status %#x", way, status);
    CHECK(int_option(s[TCP], SOL_SOCKET, SO_MARK) == 9, "holder %d's mark", way);
    check_device(s[TCP], "");
    CHECK(int_option(s[PASSCRED], SOL_SOCKET, SO_PASSCRED) == 0, "holder %d's passcred", way);
    CHECK(readable(s[PASSCRED]), "holder %d's shutdown", way);
    CHECK(send(s[GONE], "x", 1, MSG_DONTWAIT | MSG_NOSIGNAL) == -1 && errno == ECONNREFUSED,
          "send to the peer holder %d found gone", way);
    for (int i = 0; i < SOCKETS; i++) close(s[i]);
    close(channel[0]);
    close(channel[1]);
  }
  puts("ok socket_state_shared");
}
