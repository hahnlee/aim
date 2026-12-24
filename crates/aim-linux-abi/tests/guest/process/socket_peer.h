// What a change of an AF_UNIX socket in one process does to its peer, and to
// those that wait for it, in another.
#include <netinet/in.h>
#include <sys/un.h>

static volatile sig_atomic_t broken_pipes;
static void count_broken_pipe(int signal) { broken_pipes++; }

static socklen_t abstract_name(struct sockaddr_un* name, const char* text) {
  *name = (struct sockaddr_un){.sun_family = AF_UNIX};
  int length = snprintf(name->sun_path + 1, sizeof(name->sun_path) - 1, "%s-%d", text, getpid());
  return offsetof(struct sockaddr_un, sun_path) + 1 + length;
}

static int bound(int type, const struct sockaddr_un* name, socklen_t length) {
  int fd = socket(AF_UNIX, type | SOCK_CLOEXEC, 0);
  CHECK(bind(fd, (const struct sockaddr*)name, length) == 0, "bind");
  return fd;
}

// Runs `change` on `fd` in a child: at once, or after the caller waits.
static pid_t change_in_child(int fd, void (*change)(int), int later) {
  pid_t child = fork();
  if (child == 0) {
    if (later) usleep(100000);
    change(fd);
    _exit(0);
  }
  return child;
}

static void finish(pid_t child) {
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0, "child's status %#x", status);
}

static void shut_receive(int fd) { CHECK(shutdown(fd, SHUT_RD) == 0, "shutdown"); }

static void disconnect(int fd) {
  struct sockaddr none = {.sa_family = AF_UNSPEC};
  CHECK(connect(fd, &none, sizeof(none)) == 0, "disconnect");
}

static void refused_datagrams(void) {
  struct sockaddr_un name;
  socklen_t length = abstract_name(&name, "shut-receiver");
  int receiver = bound(SOCK_DGRAM, &name, length), sender = socket(AF_UNIX, SOCK_DGRAM, 0);
  int connected = socket(AF_UNIX, SOCK_DGRAM, 0);
  CHECK(connect(connected, (struct sockaddr*)&name, length) == 0, "connect");
  CHECK(sendto(sender, "a", 1, 0, (struct sockaddr*)&name, length) == 1, "send before");
  finish(change_in_child(receiver, shut_receive, 0));
  int before = broken_pipes;
  CHECK(sendto(sender, "b", 1, 0, (struct sockaddr*)&name, length) == -1 && errno == EPIPE,
        "send to a shut receiver: %d", errno);
  CHECK(send(connected, "b", 1, 0) == -1 && errno == EPIPE, "send to a shut peer: %d", errno);
  CHECK(broken_pipes == before, "a datagram raises no SIGPIPE");
  char byte;
  CHECK(recv(receiver, &byte, 1, 0) == 1 && byte == 'a', "the datagram queued before");
  CHECK(recv(receiver, &byte, 1, 0) == 0, "the end");
  // Others are not refused.
  length = abstract_name(&name, "open-receiver");
  int open = bound(SOCK_DGRAM, &name, length);
  CHECK(sendto(sender, "c", 1, 0, (struct sockaddr*)&name, length) == 1, "send to another");
  close(receiver), close(sender), close(connected), close(open);
}

static void refused_connections(int type) {
  struct sockaddr_un name;
  socklen_t length = abstract_name(&name, "shut-listener");
  int listener = bound(type, &name, length);
  CHECK(listen(listener, 4) == 0, "listen");
  int queued = socket(AF_UNIX, type, 0), late = socket(AF_UNIX, type, 0);
  CHECK(connect(queued, (struct sockaddr*)&name, length) == 0, "connect before");
  finish(change_in_child(listener, shut_receive, 0));
  CHECK(connect(late, (struct sockaddr*)&name, length) == -1 && errno == ECONNREFUSED,
        "connect to a shut listener: %d", errno);
  int accepted = accept(listener, NULL, NULL);
  CHECK(accepted >= 0, "the connection queued before");
  CHECK(accept(listener, NULL, NULL) == -1 && errno == EINVAL, "accept: %d", errno);
  close(listener), close(queued), close(late), close(accepted);
}

static void refused_writes(int type) {
  int s[2], raised = type == SOCK_STREAM;
  CHECK(socketpair(AF_UNIX, type, 0, s) == 0, "pair");
  finish(change_in_child(s[1], shut_receive, 0));
  int before = broken_pipes;
  CHECK(write(s[0], "x", 1) == -1 && errno == EPIPE, "write to a shut peer: %d", errno);
  CHECK(send(s[0], "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE, "send to a shut peer");
  CHECK(broken_pipes == before + raised, "SIGPIPE for a stream's write alone");
  struct pollfd p = {s[0], POLLIN | POLLRDHUP, 0};
  CHECK(poll(&p, 1, 0) == 0, "events %#x of the half shut", p.revents);
  CHECK(write(s[1], "y", 1) == 1, "the other direction");
  char byte;
  CHECK(read(s[0], &byte, 1) == 1 && byte == 'y', "the other direction's");
  CHECK(shutdown(s[1], SHUT_WR) == 0, "shut the rest");
  CHECK(poll(&p, 1, 0) == 1 && p.revents == (POLLIN | POLLRDHUP | POLLHUP), "events %#x", p.revents);
  close(s[0]), close(s[1]);

  // A writer that waits for room.
  CHECK(socketpair(AF_UNIX, type, 0, s) == 0, "pair");
  static char data[4096];
  if (type == SOCK_STREAM) {
    while (send(s[0], data, sizeof(data), MSG_DONTWAIT) > 0) {}
    CHECK(errno == EAGAIN, "a send without waiting: %d", errno);
  }
  pid_t child = change_in_child(s[1], shut_receive, 1);
  before = broken_pipes;
  ssize_t n;
  while ((n = write(s[0], data, sizeof(data))) > 0) {}
  CHECK(n == -1 && errno == EPIPE && broken_pipes == before + raised, "blocked write: %d", errno);
  finish(child);
  close(s[0]), close(s[1]);
}

// The peer that is disconnected from, with datagrams of it unread.
static void reset_datagrams(void) {
  for (int polls = 0; polls < 2; polls++) {
    int s[2];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, s) == 0, "pair");
    CHECK(send(s[0], "x", 1, 0) == 1, "send");
    pid_t child = change_in_child(s[1], disconnect, 1);
    if (polls) {
      struct pollfd p = {s[0], POLLIN, 0};
      CHECK(poll(&p, 1, 5000) == 1 && p.revents == POLLERR, "events %#x", p.revents);
    }
    char byte;
    CHECK(recv(s[0], &byte, 1, 0) == -1 && errno == ECONNRESET, "receive: %d", errno);
    CHECK(recv(s[0], &byte, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN, "once: %d", errno);
    finish(child);
    close(s[0]), close(s[1]);
  }
  // Nothing was lost.
  int s[2];
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, s) == 0, "pair");
  finish(change_in_child(s[1], disconnect, 0));
  CHECK(send(s[0], "x", 1, 0) == 1, "send to the disconnected: %d", errno);
  close(s[0]), close(s[1]);
}

// Waits of one process that another's shutdown of the same socket ends.
static void ended_waits(void) {
  struct sockaddr_un name;
  socklen_t length = abstract_name(&name, "waited-for");
  char byte;
  int fd = bound(SOCK_DGRAM, &name, length);
  pid_t child = change_in_child(fd, shut_receive, 1);
  CHECK(recv(fd, &byte, 1, 0) == 0, "receive");
  finish(child);
  close(fd);

  fd = bound(SOCK_STREAM, &name, length);
  CHECK(listen(fd, 1) == 0, "listen");
  child = change_in_child(fd, shut_receive, 1);
  CHECK(accept(fd, NULL, NULL) == -1 && errno == EINVAL, "accept: %d", errno);
  finish(child);
  close(fd);

  fd = bound(SOCK_DGRAM, &name, length);
  child = change_in_child(fd, shut_receive, 1);
  struct pollfd p = {fd, POLLIN, 0};
  CHECK(poll(&p, 1, 5000) == 1 && p.revents == POLLIN, "poll: %#x", p.revents);
  finish(child);
  close(fd);

  fd = bound(SOCK_DGRAM, &name, length);
  int epoll = epoll_create1(0);
  struct epoll_event event = {.events = EPOLLIN | EPOLLRDHUP | EPOLLET};
  CHECK(epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event) == 0, "watch");
  child = change_in_child(fd, shut_receive, 1);
  CHECK(epoll_wait(epoll, &event, 1, 5000) == 1 && event.events == (EPOLLIN | EPOLLRDHUP),
        "epoll: %#x", event.events);
  finish(child);
  close(epoll), close(fd);
}

static void tcp_pair(int s[2]) {
  struct sockaddr_in name = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  socklen_t length = sizeof(name);
  int listener = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(bind(listener, (struct sockaddr*)&name, length) == 0 && listen(listener, 1) == 0 &&
            getsockname(listener, (struct sockaddr*)&name, &length) == 0,
        "listen");
  s[0] = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(connect(s[0], (struct sockaddr*)&name, length) == 0, "connect");
  s[1] = accept(listener, NULL, NULL);
  close(listener);
}

static void connected_pair(int family, int type, int s[2]) {
  if (family == AF_INET) return tcp_pair(s);
  CHECK(socketpair(family, type, 0, s) == 0, "pair");
}

static void shut_both(int fd) { CHECK(shutdown(fd, SHUT_RDWR) == 0, "shutdown"); }

static unsigned epolled(int fd) {
  int epoll = epoll_create1(0);
  struct epoll_event event = {.events = EPOLLIN | EPOLLRDHUP};
  CHECK(epoll_ctl(epoll, EPOLL_CTL_ADD, fd, &event) == 0, "watch");
  int n = epoll_wait(epoll, &event, 1, 0);
  close(epoll);
  return n == 1 ? event.events : 0;
}

// What a connection holds at its shutdown is still read before the end.
static void queued_before_shutdown(int family, int type) {
  for (int both = 0; both < 2; both++) {
    short half = POLLIN | POLLRDHUP, events = both ? half | POLLHUP : half;
    int s[2];
    connected_pair(family, type, s);
    CHECK(write(s[0], "abc", 3) == 3, "write");
    struct pollfd p = {s[1], POLLIN | POLLRDHUP, 0};
    CHECK(poll(&p, 1, 5000) == 1 && p.revents == POLLIN, "events %#x", p.revents);
    finish(change_in_child(s[1], both ? shut_both : shut_receive, 0));
    CHECK(poll(&p, 1, 0) == 1 && p.revents == events, "events %#x, queued", p.revents);
    CHECK(epolled(s[1]) == (unsigned)events, "epoll events %#x, queued", epolled(s[1]));
    char bytes[8];
    CHECK(recv(s[1], bytes, 8, MSG_PEEK) == 3, "peek");
    CHECK(read(s[1], bytes, 8) == 3 && memcmp(bytes, "abc", 3) == 0, "read");
    CHECK(read(s[1], bytes, 8) == 0, "the end: %d", errno);
    CHECK(recv(s[1], bytes, 8, MSG_DONTWAIT) == 0, "without waiting: %d", errno);
    CHECK(recv(s[1], bytes, 8, MSG_WAITALL) == 0, "waiting for all: %d", errno);
    CHECK(poll(&p, 1, 0) == 1 && p.revents == events, "events %#x, empty", p.revents);
    CHECK(epolled(s[1]) == (unsigned)events, "epoll events %#x, empty", epolled(s[1]));
    if (!both) {
      CHECK(write(s[1], "y", 1) == 1 && read(s[0], bytes, 8) == 1, "the other direction");
      CHECK(shutdown(s[1], SHUT_WR) == 0, "shut the rest");
      CHECK(poll(&p, 1, 0) == 1 && p.revents == (half | POLLHUP), "events %#x", p.revents);
      CHECK(epolled(s[1]) == (EPOLLIN | EPOLLRDHUP | EPOLLHUP), "epoll of both");
    }
    CHECK(read(s[0], bytes, 8) == 0, "the peer's end: %d", errno);
    close(s[0]), close(s[1]);
  }
  if (type != SOCK_STREAM) return;

  // A receive that waits for more than is queued.
  int s[2];
  connected_pair(family, type, s);
  CHECK(write(s[0], "abc", 3) == 3, "write");
  pid_t child = change_in_child(s[1], shut_receive, 1);
  char bytes[8];
  CHECK(recv(s[1], bytes, 8, MSG_WAITALL) == 3, "cut short: %d", errno);
  CHECK(recv(s[1], bytes, 8, MSG_WAITALL) == 0, "the end: %d", errno);
  finish(child);
  close(s[0]), close(s[1]);

  // One that may not wait, or starts after the shutdown, takes what is queued.
  for (int how = 0; how < 3; how++) {
    connected_pair(family, type, s);
    CHECK(write(s[0], "abc", 3) == 3, "write");
    struct pollfd p = {s[1], POLLIN, 0};
    CHECK(poll(&p, 1, 5000) == 1, "queued");
    if (how == 1) CHECK(fcntl(s[1], F_SETFL, O_NONBLOCK) == 0, "O_NONBLOCK");
    if (how == 2) CHECK(shutdown(s[1], SHUT_RD) == 0, "shutdown");
    int flags = MSG_WAITALL | (how == 0 ? MSG_DONTWAIT : 0);
    CHECK(recv(s[1], bytes, 8, flags) == 3, "what is queued, %d: %d", how, errno);
    close(s[0]), close(s[1]);
  }

  // Shut for sending first.
  connected_pair(family, type, s);
  CHECK(write(s[0], "abc", 3) == 3 && shutdown(s[1], SHUT_WR) == 0, "write");
  struct pollfd p = {s[1], POLLIN | POLLRDHUP, 0};
  CHECK(poll(&p, 1, 5000) == 1 && p.revents == POLLIN, "events %#x", p.revents);
  CHECK(shutdown(s[1], SHUT_RD) == 0, "shutdown");
  CHECK(poll(&p, 1, 0) == 1 && p.revents == (POLLIN | POLLRDHUP | POLLHUP), "events %#x", p.revents);
  CHECK(read(s[1], bytes, 8) == 3 && read(s[1], bytes, 8) == 0, "read");
  close(s[0]), close(s[1]);
}

static void socket_peer_change(void) {
  struct sigaction broken = {.sa_handler = count_broken_pipe};
  sigaction(SIGPIPE, &broken, NULL);
  refused_datagrams();
  refused_connections(SOCK_STREAM);
  refused_connections(SOCK_SEQPACKET);
  refused_writes(SOCK_STREAM);
  refused_writes(SOCK_SEQPACKET);
  queued_before_shutdown(AF_UNIX, SOCK_STREAM);
  queued_before_shutdown(AF_UNIX, SOCK_SEQPACKET);
  queued_before_shutdown(AF_INET, SOCK_STREAM);
  reset_datagrams();
  ended_waits();
  puts("ok socket_peer_change");
}
