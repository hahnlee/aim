// AF_UNIX stream/dgram/seqpacket, names, credentials, fd passing, options,
// and AF_INET passthrough. argv[1] is a writable directory.
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stddef.h>
#include <stdlib.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static const char* dir;

static socklen_t path_addr(struct sockaddr_un* a, const char* name) {
  memset(a, 0, sizeof *a);
  a->sun_family = AF_UNIX;
  snprintf(a->sun_path, sizeof a->sun_path, "%s/%s", dir, name);
  unlink(a->sun_path);
  return offsetof(struct sockaddr_un, sun_path) + strlen(a->sun_path) + 1;
}

static socklen_t abstract_addr(struct sockaddr_un* a, const char* name) {
  memset(a, 0, sizeof *a);
  a->sun_family = AF_UNIX;
  memcpy(a->sun_path + 1, name, strlen(name));
  return offsetof(struct sockaddr_un, sun_path) + 1 + strlen(name);
}

static void seqpacket_pair_boundaries(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, sv) == 0);
  int type = 0;
  socklen_t len = sizeof type;
  CHECK(getsockopt(sv[0], SOL_SOCKET, SO_TYPE, &type, &len) == 0 && type == SOCK_SEQPACKET);
  CHECK(send(sv[0], "hello", 5, MSG_EOR) == 5);
  CHECK(write(sv[0], "", 0) == 0);
  CHECK(send(sv[0], "world!", 6, 0) == 6);
  char buf[64];
  CHECK(recv(sv[1], buf, sizeof buf, 0) == 5 && memcmp(buf, "hello", 5) == 0);
  CHECK(recv(sv[1], buf, sizeof buf, 0) == 0);  // the empty message
  // Truncation drops the rest of the message.
  struct iovec iov = {buf, 3};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1};
  CHECK(recvmsg(sv[1], &m, 0) == 3 && (m.msg_flags & MSG_TRUNC));
  CHECK(send(sv[0], "next", 4, 0) == 4);
  CHECK(recv(sv[1], buf, 2, MSG_PEEK) == 2 && memcmp(buf, "ne", 2) == 0);
  CHECK(recv(sv[1], buf, sizeof buf, MSG_TRUNC) == 4);
  CHECK(recv(sv[1], buf, sizeof buf, MSG_DONTWAIT) == -1 && errno == EAGAIN);
  // A large message arrives whole.
  static char big[100000];
  memset(big, 'x', sizeof big);
  CHECK(send(sv[0], big, sizeof big, 0) == sizeof big);
  static char got[200000];
  CHECK(recv(sv[1], got, sizeof got, 0) == sizeof big);
  close(sv[0]);
  CHECK(recv(sv[1], buf, sizeof buf, 0) == 0);  // EOF
  struct pollfd p = {.fd = sv[1], .events = POLLIN};
  CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLHUP));
  close(sv[1]);
}

static void seqpacket_listen_path(void) {
  struct sockaddr_un a;
  socklen_t alen = path_addr(&a, "seq.sock");
  int s = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
  CHECK(s >= 0);
  CHECK(bind(s, (struct sockaddr*)&a, alen) == 0);
  CHECK(listen(s, 4) == 0);
  struct stat st;
  CHECK(stat(a.sun_path, &st) == 0 && S_ISSOCK(st.st_mode));
  int c = socket(AF_UNIX, SOCK_SEQPACKET, 0);
  CHECK(connect(c, (struct sockaddr*)&a, alen) == 0);
  int d = accept4(s, NULL, NULL, SOCK_CLOEXEC);
  CHECK(d >= 0);
  CHECK((fcntl(d, F_GETFL) & O_NONBLOCK) == 0);
  CHECK((fcntl(d, F_GETFD) & FD_CLOEXEC) != 0);
  struct sockaddr_un got;
  socklen_t gl = sizeof got;
  CHECK(getsockname(s, (struct sockaddr*)&got, &gl) == 0 && strcmp(got.sun_path, a.sun_path) == 0);
  gl = sizeof got;
  CHECK(getpeername(c, (struct sockaddr*)&got, &gl) == 0 && strcmp(got.sun_path, a.sun_path) == 0);
  CHECK(send(c, "a", 1, 0) == 1 && send(c, "bc", 2, 0) == 2);
  char buf[8];
  CHECK(recv(d, buf, sizeof buf, 0) == 1 && recv(d, buf, sizeof buf, 0) == 2);
  int type;
  socklen_t tl = sizeof type;
  CHECK(getsockopt(d, SOL_SOCKET, SO_TYPE, &type, &tl) == 0 && type == SOCK_SEQPACKET);
  struct ucred cr;
  socklen_t cl = sizeof cr;
  CHECK(getsockopt(d, SOL_SOCKET, SO_PEERCRED, &cr, &cl) == 0 && cr.pid == getpid());
  CHECK(cr.uid == getuid() && cr.gid == getgid());
  close(c);
  close(d);
  close(s);
  unlink(a.sun_path);
}

static void long_host_path(void) {
  // The guest path is short; the host path behind /data is not.
  char sub[256];
  snprintf(sub, sizeof sub, "%s/a-rather-long-directory-name-to-pass-the-sun-path-limit", dir);
  mkdir(sub, 0755);
  struct sockaddr_un a;
  memset(&a, 0, sizeof a);
  a.sun_family = AF_UNIX;
  snprintf(a.sun_path, sizeof a.sun_path, "%s/s", sub);
  unlink(a.sun_path);
  socklen_t alen = offsetof(struct sockaddr_un, sun_path) + strlen(a.sun_path) + 1;
  int s = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(bind(s, (struct sockaddr*)&a, alen) == 0);
  CHECK(listen(s, 1) == 0);
  int c = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(connect(c, (struct sockaddr*)&a, alen) == 0);
  int d = accept(s, NULL, NULL);
  CHECK(d >= 0 && write(c, "L", 1) == 1);
  char b;
  CHECK(read(d, &b, 1) == 1 && b == 'L');
  struct sockaddr_un got;
  socklen_t gl = sizeof got;
  CHECK(getsockname(s, (struct sockaddr*)&got, &gl) == 0 && strcmp(got.sun_path, a.sun_path) == 0);
  close(c);
  close(d);
  close(s);
  unlink(a.sun_path);
  rmdir(sub);
}

static void abstract_names(void) {
  struct sockaddr_un a;
  socklen_t alen = abstract_addr(&a, "sysio-test/abstract");
  int s = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(bind(s, (struct sockaddr*)&a, alen) == 0);
  CHECK(listen(s, 1) == 0);
  int s2 = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(bind(s2, (struct sockaddr*)&a, alen) == -1 && errno == EADDRINUSE);
  close(s2);
  int c = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(connect(c, (struct sockaddr*)&a, alen) == 0);
  struct sockaddr_un got;
  socklen_t gl = sizeof got;
  CHECK(getsockname(s, (struct sockaddr*)&got, &gl) == 0 && gl == alen);
  CHECK(got.sun_path[0] == 0 && memcmp(got.sun_path + 1, "sysio-test/abstract", 19) == 0);
  close(c);
  close(s);
  // The name is free again once its socket is closed.
  s = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(bind(s, (struct sockaddr*)&a, alen) == 0);
  close(s);
  struct sockaddr_un none;
  socklen_t nlen = abstract_addr(&none, "sysio-test/nobody");
  c = socket(AF_UNIX, SOCK_STREAM, 0);
  CHECK(connect(c, (struct sockaddr*)&none, nlen) == -1 && errno == ECONNREFUSED);
  close(c);
}

static void dgram_credentials(void) {
  struct sockaddr_un a;
  socklen_t alen = path_addr(&a, "dgram.sock");
  int r = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(bind(r, (struct sockaddr*)&a, alen) == 0);
  int on = 1;
  CHECK(setsockopt(r, SOL_SOCKET, SO_PASSCRED, &on, sizeof on) == 0);
  int w = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
  CHECK(connect(w, (struct sockaddr*)&a, alen) == 0);
  // logd-sized datagrams, as liblog writes them.
  static char msg[4096];
  memset(msg, 'm', sizeof msg);
  struct iovec parts[2] = {{msg, 20}, {msg + 20, sizeof msg - 20}};
  CHECK(writev(w, parts, 2) == sizeof msg);
  CHECK(sendto(w, "tiny", 4, 0, NULL, 0) == 4);
  char buf[8192];
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(sizeof(struct ucred))];
  } ctl;
  struct iovec iov = {buf, sizeof buf};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
  CHECK(recvmsg(r, &m, 0) == sizeof msg);
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  CHECK(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS);
  struct ucred* cr = (struct ucred*)CMSG_DATA(c);
  CHECK(cr->pid == getpid() && cr->uid == getuid() && cr->gid == getgid());
  CHECK(memcmp(buf, msg, sizeof msg) == 0);
  CHECK(recv(r, buf, sizeof buf, 0) == 4 && memcmp(buf, "tiny", 4) == 0);
  // A short readv discards only the tail of the first datagram.
  struct iovec fragments[] = {{"a", 1}, {NULL, 0}, {"bc", 2}, {"d", 1}, {"ef", 2}};
  CHECK(writev(w, fragments, 5) == 6);
  fragments[0].iov_base = "z";
  CHECK(writev(w, fragments, 5) == 6);
  struct iovec short_read[] = {{buf, 1}, {buf + 1, 2}};
  CHECK(readv(r, short_read, 2) == 3 && memcmp(buf, "abc", 3) == 0);
  m.msg_controllen = sizeof ctl;
  CHECK(recvmsg(r, &m, 0) == 6 && memcmp(buf, "zbcdef", 6) == 0);
  c = CMSG_FIRSTHDR(&m);
  CHECK(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS);
  cr = (struct ucred*)CMSG_DATA(c);
  CHECK(cr->pid == getpid() && cr->uid == geteuid() && cr->gid == getegid());
  // A complete ucred needs no trailing alignment padding.
  CHECK(send(w, "c", 1, 0) == 1);
  memset(&ctl, 0xa5, sizeof ctl);
  m.msg_controllen = CMSG_LEN(sizeof *cr);
  CHECK(recvmsg(r, &m, 0) == 1 && !(m.msg_flags & MSG_CTRUNC));
  CHECK(m.msg_controllen == CMSG_LEN(sizeof *cr));
  CHECK((unsigned char)ctl.b[m.msg_controllen] == 0xa5);
  CHECK(send(w, "t", 1, 0) == 1);
  m.msg_controllen = 0;
  CHECK(recvmsg(r, &m, 0) == 1 && (m.msg_flags & MSG_CTRUNC));
  CHECK(m.msg_controllen == 0);
  // Without SO_PASSCRED no credentials are attached.
  on = 0;
  setsockopt(r, SOL_SOCKET, SO_PASSCRED, &on, sizeof on);
  CHECK(send(w, "x", 1, 0) == 1);
  m.msg_controllen = sizeof ctl;
  CHECK(recvmsg(r, &m, 0) == 1 && m.msg_controllen == 0);
  // A bound, unconnected receiver drains queued data before shutdown EOF.
  CHECK(send(w, "y", 1, 0) == 1);
  CHECK(shutdown(r, SHUT_RD) == 0);
  CHECK(recv(r, buf, sizeof buf, 0) == 1 && buf[0] == 'y');
  CHECK(recv(r, buf, sizeof buf, MSG_DONTWAIT) == -1 && errno == EAGAIN);
  CHECK(fcntl(r, F_SETFL, O_NONBLOCK) == 0);
  CHECK(recv(r, buf, sizeof buf, 0) == -1 && errno == EAGAIN);
  CHECK(fcntl(r, F_SETFL, 0) == 0);
  CHECK(recv(r, buf, sizeof buf, 0) == 0);
  close(w);
  close(r);
  unlink(a.sun_path);
}

static void dgram_rights_and_credentials(void) {
  int sv[2], on = 1;
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sv) == 0);
  CHECK(setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on) == 0);
  int fd = open("/dev/null", O_RDONLY);
  CHECK(fd >= 0);
  int fds[5] = {fd, fd, fd, fd, fd};
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(sizeof fds) + CMSG_SPACE(sizeof(struct ucred))];
  } ctl = {0};
  char byte = 'x';
  struct iovec iov = {&byte, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl,
                     .msg_controllen = CMSG_SPACE(sizeof fds)};
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof fds);
  memcpy(CMSG_DATA(c), fds, sizeof fds);
  CHECK(sendmsg(sv[0], &m, 0) == 1);
  close(fd);
  m.msg_controllen = sizeof ctl;
  CHECK(recvmsg(sv[1], &m, MSG_CMSG_CLOEXEC) == 1 && !(m.msg_flags & MSG_CTRUNC));
  int rights = 0, credentials = 0;
  for (c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c)) {
    CHECK(c->cmsg_level == SOL_SOCKET);
    if (c->cmsg_type == SCM_RIGHTS) {
      CHECK(c->cmsg_len == CMSG_LEN(sizeof fds));
      memcpy(fds, CMSG_DATA(c), sizeof fds);
      for (int i = 0; i < 5; ++i) {
        CHECK(fcntl(fds[i], F_GETFD) == FD_CLOEXEC);
        CHECK(close(fds[i]) == 0);
      }
      rights++;
    } else {
      CHECK(c->cmsg_type == SCM_CREDENTIALS && c->cmsg_len == CMSG_LEN(sizeof(struct ucred)));
      struct ucred* cr = (struct ucred*)CMSG_DATA(c);
      CHECK(cr->pid == getpid() && cr->uid == geteuid() && cr->gid == getegid());
      credentials++;
    }
  }
  CHECK(rights == 1 && credentials == 1);
  close(sv[0]);
  close(sv[1]);
}

static void on_alarm(int sig) { (void)sig; }

static int fill(int fd) {
  char data[4096] = {0};
  int n = 0;
  while (n < 4096 && send(fd, data, sizeof data, MSG_DONTWAIT) == sizeof data) n++;
  return n;
}

// A send to a full receiver waits for room, or fails with EAGAIN.
static void dgram_full_receiver(void) {
  int sv[2];
  char data[4096] = {0};
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, sv) == 0);
  int n = fill(sv[0]);
  CHECK(n > 0 && n < 4096 && errno == EAGAIN);
  CHECK(fcntl(sv[0], F_SETFL, O_NONBLOCK) == 0);
  CHECK(send(sv[0], data, sizeof data, 0) == -1 && errno == EAGAIN);
  CHECK(write(sv[0], data, sizeof data) == -1 && errno == EAGAIN);
  CHECK(fcntl(sv[0], F_SETFL, 0) == 0);
  struct timeval timeout = {.tv_usec = 30000};
  CHECK(setsockopt(sv[0], SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) == 0);
  CHECK(send(sv[0], data, sizeof data, 0) == -1 && errno == EAGAIN);
  CHECK(write(sv[0], data, sizeof data) == -1 && errno == EAGAIN);
  timeout.tv_usec = 0;
  CHECK(setsockopt(sv[0], SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof timeout) == 0);
  struct sigaction sa = {.sa_handler = on_alarm};
  CHECK(sigaction(SIGALRM, &sa, NULL) == 0);
  // It repeats: the first may come before the wait has begun.
  struct itimerval timer = {{.tv_usec = 20000}, {.tv_usec = 20000}}, off = {0};
  CHECK(setitimer(ITIMER_REAL, &timer, NULL) == 0);
  CHECK(write(sv[0], data, sizeof data) == -1 && errno == EINTR);
  CHECK(setitimer(ITIMER_REAL, &off, NULL) == 0);
  // Room made by the receiver ends each wait, and nothing is lost.
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    for (int i = 0; i < n + 2; i++) {
      if (i < 2) usleep(20000);
      if (recv(sv[1], data, sizeof data, 0) != sizeof data) _exit(1);
    }
    _exit(recv(sv[1], data, sizeof data, MSG_DONTWAIT) == -1 && errno == EAGAIN ? 0 : 2);
  }
  CHECK(write(sv[0], data, sizeof data) == sizeof data);
  CHECK(send(sv[0], data, sizeof data, 0) == sizeof data);
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  // The receiver's close ends the wait too.
  CHECK(fill(sv[0]) == n);
  child = fork();
  CHECK(child >= 0);
  if (!child) {
    close(sv[0]);
    usleep(20000);
    _exit(0);
  }
  close(sv[1]);
  CHECK(write(sv[0], data, sizeof data) == -1 && errno == ECONNREFUSED);
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  close(sv[0]);
}

static void scm_rights(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
  int pfd[2];
  CHECK(pipe(pfd) == 0);
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(2 * sizeof(int))];
  } ctl;
  memset(&ctl, 0, sizeof ctl);
  struct iovec iov = {"F", 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(2 * sizeof(int));
  memcpy(CMSG_DATA(c), pfd, sizeof pfd);
  CHECK(sendmsg(sv[0], &m, 0) == 1);
  char b;
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(2 * sizeof(int))];
  } in;
  struct iovec riov = {&b, 1};
  struct msghdr rm = {.msg_iov = &riov, .msg_iovlen = 1, .msg_control = &in, .msg_controllen = sizeof in};
  CHECK(recvmsg(sv[1], &rm, MSG_CMSG_CLOEXEC) == 1 && b == 'F');
  c = CMSG_FIRSTHDR(&rm);
  CHECK(c && c->cmsg_type == SCM_RIGHTS && c->cmsg_len == CMSG_LEN(2 * sizeof(int)));
  int got[2];
  memcpy(got, CMSG_DATA(c), sizeof got);
  CHECK((fcntl(got[0], F_GETFD) & FD_CLOEXEC) != 0);
  CHECK(write(got[1], "z", 1) == 1);
  CHECK(read(pfd[0], &b, 1) == 1 && b == 'z');
  close(got[0]);
  close(got[1]);
  close(pfd[0]);
  close(pfd[1]);
  // A SEQPACKET socket passed over a socket keeps its boundaries.
  int q[2];
  CHECK(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, q) == 0);
  memset(&ctl, 0, sizeof ctl);
  m.msg_control = &ctl;
  m.msg_controllen = CMSG_SPACE(sizeof(int));
  c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof(int));
  memcpy(CMSG_DATA(c), &q[1], sizeof(int));
  CHECK(sendmsg(sv[0], &m, 0) == 1);
  close(q[1]);
  rm.msg_controllen = sizeof in;
  CHECK(recvmsg(sv[1], &rm, 0) == 1);
  int moved;
  memcpy(&moved, CMSG_DATA(CMSG_FIRSTHDR(&rm)), sizeof moved);
  CHECK(send(q[0], "one", 3, 0) == 3 && send(q[0], "two", 3, 0) == 3);
  char buf[8];
  CHECK(recv(moved, buf, sizeof buf, 0) == 3 && recv(moved, buf, sizeof buf, 0) == 3);
  close(moved);
  close(q[0]);
  close(sv[0]);
  close(sv[1]);
}

static void send_fd(int sock, int fd) {
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(sizeof(int))];
  } ctl = {0};
  struct iovec iov = {"F", 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  c->cmsg_level = SOL_SOCKET;
  c->cmsg_type = SCM_RIGHTS;
  c->cmsg_len = CMSG_LEN(sizeof fd);
  memcpy(CMSG_DATA(c), &fd, sizeof fd);
  CHECK(sendmsg(sock, &m, 0) == 1);
}

static int receive_fd(int sock, int flags) {
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(sizeof(int))];
  } ctl;
  char b;
  struct iovec iov = {&b, 1};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
  if (recvmsg(sock, &m, flags) != 1 || !CMSG_FIRSTHDR(&m)) return -1;
  int fd;
  memcpy(&fd, CMSG_DATA(CMSG_FIRSTHDR(&m)), sizeof fd);
  return fd;
}

// A pidfd passes over a socket and keeps referring to its process, in the
// same process and in another.
static void pidfd_rights(void) {
  int sv[2], hold[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0 && pipe(hold) == 0);
  pid_t child = fork();
  if (child == 0) {
    char b;
    close(hold[1]);
    read(hold[0], &b, 1);
    _exit(7);
  }
  close(hold[0]);
  int pidfd = syscall(SYS_pidfd_open, child, 0);
  CHECK(pidfd >= 0);
  send_fd(sv[0], pidfd);
  int here = receive_fd(sv[1], MSG_CMSG_CLOEXEC);
  CHECK(here >= 0 && fcntl(here, F_GETFD) == FD_CLOEXEC);
  CHECK(syscall(SYS_pidfd_send_signal, here, 0, NULL, 0) == 0);
  struct pollfd p = {here, POLLIN, 0};
  CHECK(poll(&p, 1, 0) == 0);

  pid_t other = fork();
  if (other == 0) {
    close(hold[1]);
    close(pidfd);
    close(here);
    int fd = receive_fd(sv[1], 0);
    if (fd < 0) _exit(1);
    struct pollfd q = {fd, POLLIN, 0};
    if (poll(&q, 1, 0) != 0) _exit(2);
    if (syscall(SYS_pidfd_send_signal, fd, 0, NULL, 0) != 0) _exit(3);
    if (write(sv[1], "r", 1) != 1) _exit(4);
    if (poll(&q, 1, 5000) != 1 || !(q.revents & POLLIN)) _exit(5);
    _exit(0);
  }
  send_fd(sv[0], pidfd);
  char b;
  CHECK(read(sv[0], &b, 1) == 1 && b == 'r');
  close(hold[1]);
  CHECK(poll(&p, 1, 5000) == 1 && (p.revents & POLLIN));
  siginfo_t info = {0};
  CHECK(waitid(P_PIDFD, here, &info, WEXITED) == 0 && info.si_pid == child && info.si_status == 7);
  int status = -1;
  CHECK(waitpid(other, &status, 0) == other && WIFEXITED(status) && WEXITSTATUS(status) == 0);
  // One whose process is gone still passes, and reports it.
  send_fd(sv[0], pidfd);
  int late = receive_fd(sv[1], 0);
  p.fd = late;
  CHECK(late >= 0 && poll(&p, 1, 0) == 1 && (p.revents & POLLIN));
  CHECK(syscall(SYS_pidfd_send_signal, late, 0, NULL, 0) == -1 && errno == ESRCH);
  close(late);
  close(here);
  close(pidfd);
  close(sv[0]);
  close(sv[1]);
}

// A peer that closes with unread data resets the connection: what it sent is
// read first on a stream, then ECONNRESET once, then end of file
// (unix_release_sock, unix_stream_read_generic, __skb_try_recv_datagram).
static void close_with_unread_data(void) {
  const int types[] = {SOCK_STREAM, SOCK_SEQPACKET};
  char buf[4096] = {0};
  for (int t = 0; t < 2; t++) {
    // Small and large, by close, by exit of a process that holds the end.
    for (int mode = 0; mode < 4; mode++) {
      int sv[2];
      CHECK(socketpair(AF_UNIX, types[t], 0, sv) == 0);
      if (mode == 3) {
        int size = 100000;
        CHECK(setsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &size, sizeof size) == 0);
      }
      CHECK(write(sv[1], "back", 4) == 4);
      CHECK(write(sv[0], buf, mode == 0 ? 32 : 3000) == (mode == 0 ? 32 : 3000));
      if (mode == 2) {
        pid_t child = fork();
        if (child == 0) {
          close(sv[0]);
          for (;;) pause();
        }
        close(sv[1]);
        int status;
        CHECK(kill(child, SIGKILL) == 0 && waitpid(child, &status, 0) == child);
      } else {
        close(sv[1]);
      }
      int ep = epoll_create1(0);
      struct epoll_event ev = {.events = EPOLLIN | EPOLLOUT};
      CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, sv[0], &ev) == 0);
      CHECK(epoll_wait(ep, &ev, 1, 0) == 1 && (ev.events & EPOLLERR) && (ev.events & EPOLLHUP));
      struct pollfd p = {sv[0], POLLIN, 0};
      CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLERR) && (p.revents & POLLIN) && (p.revents & POLLHUP));
      p = (struct pollfd){sv[0], 0, 0};
      CHECK(poll(&p, 1, 0) == 1 && p.revents == (POLLERR | POLLHUP));
      if (types[t] == SOCK_STREAM) CHECK(read(sv[0], buf, sizeof buf) == 4);
      if (mode == 1) {
        int error = 0;
        socklen_t len = sizeof error;
        CHECK(getsockopt(sv[0], SOL_SOCKET, SO_ERROR, &error, &len) == 0 && error == ECONNRESET);
      } else {
        CHECK(read(sv[0], buf, sizeof buf) == -1 && errno == ECONNRESET);
      }
      if (types[t] == SOCK_SEQPACKET) CHECK(read(sv[0], buf, sizeof buf) == 4);
      CHECK(read(sv[0], buf, sizeof buf) == 0);
      CHECK(poll(&p, 1, 0) == 1 && p.revents == POLLHUP);
      CHECK(send(sv[0], "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE);
      close(ep);
      close(sv[0]);
    }
    // One that read everything, or whose own data is unread here, does not.
    int sv[2];
    CHECK(socketpair(AF_UNIX, types[t], 0, sv) == 0);
    CHECK(write(sv[0], buf, 3000) == 3000 && read(sv[1], buf, sizeof buf) == 3000);
    CHECK(write(sv[1], "back", 4) == 4);
    close(sv[1]);
    struct pollfd p = {sv[0], 0, 0};
    CHECK(poll(&p, 1, 0) == 1 && p.revents == POLLHUP);
    CHECK(read(sv[0], buf, sizeof buf) == 4 && read(sv[0], buf, sizeof buf) == 0);
    close(sv[0]);
  }
}

static void stream_passcred_and_shutdown(void) {
  int sv[2];
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
  int on = 1;
  CHECK(setsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &on, sizeof on) == 0);
  int v = 0;
  socklen_t vl = sizeof v;
  CHECK(getsockopt(sv[1], SOL_SOCKET, SO_PASSCRED, &v, &vl) == 0 && v == 1);
  CHECK(write(sv[0], "abc", 3) == 3);
  char buf[8];
  union {
    struct cmsghdr h;
    char b[CMSG_SPACE(sizeof(struct ucred))];
  } ctl;
  struct iovec iov = {buf, sizeof buf};
  struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
  CHECK(recvmsg(sv[1], &m, 0) == 3);
  struct cmsghdr* c = CMSG_FIRSTHDR(&m);
  CHECK(c && c->cmsg_type == SCM_CREDENTIALS && ((struct ucred*)CMSG_DATA(c))->pid == getpid());
  CHECK(shutdown(sv[0], SHUT_WR) == 0);
  CHECK(read(sv[1], buf, sizeof buf) == 0);
  CHECK(send(sv[1], "q", 1, MSG_NOSIGNAL) == 1);
  close(sv[1]);
  CHECK(send(sv[0], "q", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE);
  close(sv[0]);
}

static volatile sig_atomic_t pipes;
static void on_pipe(int sig) { (void)sig; pipes++; }

// A shutdown recorded on a socket not connected yet fails later sends.
// Only a stream socket's raise SIGPIPE.
static void send_after_shutdown(void) {
  void (*old)(int) = signal(SIGPIPE, on_pipe);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  socklen_t al = sizeof a;
  int r = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0), s = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(bind(r, (struct sockaddr*)&a, sizeof a) == 0 && getsockname(r, (struct sockaddr*)&a, &al) == 0);
  CHECK(shutdown(s, SHUT_WR) == -1 && errno == ENOTCONN);
  CHECK(sendto(s, "x", 1, 0, (struct sockaddr*)&a, sizeof a) == -1 && errno == EPIPE);
  CHECK(send(s, "x", 1, 0) == -1 && errno == EDESTADDRREQ);
  CHECK(connect(s, (struct sockaddr*)&a, sizeof a) == 0);
  CHECK(write(s, "x", 1) == -1 && errno == EPIPE);
  close(s);
  // Shut while connected.
  s = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(connect(s, (struct sockaddr*)&a, sizeof a) == 0 && shutdown(s, SHUT_WR) == 0);
  CHECK(send(s, "x", 1, 0) == -1 && errno == EPIPE);
  close(s);
  close(r);

  struct sockaddr_un u;
  socklen_t ul = path_addr(&u, "shut");
  r = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  s = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(bind(r, (struct sockaddr*)&u, ul) == 0 && shutdown(s, SHUT_WR) == 0);
  CHECK(send(s, "x", 1, 0) == -1 && errno == ENOTCONN);
  CHECK(sendto(s, "x", 1, 0, (struct sockaddr*)&u, ul) == -1 && errno == EPIPE);
  close(s);
  close(r);
  int sv[2];
  int types[] = {SOCK_DGRAM, SOCK_SEQPACKET};
  for (int i = 0; i < 2; i++) {
    CHECK(socketpair(AF_UNIX, types[i] | SOCK_CLOEXEC, 0, sv) == 0 && shutdown(sv[0], SHUT_WR) == 0);
    CHECK(send(sv[0], "x", 1, 0) == -1 && errno == EPIPE);
    close(sv[0]);
    close(sv[1]);
  }
  CHECK(socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, sv) == 0 && shutdown(sv[0], SHUT_RD) == 0);
  CHECK(send(sv[1], "x", 1, 0) == -1 && errno == EPIPE);
  close(sv[0]);
  close(sv[1]);
  CHECK(pipes == 0);

  // A TCP socket shut before it connects.
  int l = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  a.sin_port = 0;
  CHECK(bind(l, (struct sockaddr*)&a, sizeof a) == 0 && listen(l, 1) == 0);
  CHECK(getsockname(l, (struct sockaddr*)&a, &al) == 0);
  s = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  CHECK(shutdown(s, SHUT_WR) == -1 && errno == ENOTCONN);
  CHECK(connect(s, (struct sockaddr*)&a, sizeof a) == 0);
  CHECK(send(s, "x", 1, MSG_NOSIGNAL) == -1 && errno == EPIPE && pipes == 0);
  CHECK(write(s, "x", 1) == -1 && errno == EPIPE && pipes == 1);
  close(s);
  close(l);
  signal(SIGPIPE, old);
}

struct waiter {
  int ep, result;
  struct epoll_event event;
};

static void* epoll_waiter(void* arg) {
  struct waiter* w = arg;
  w->result = epoll_wait(w->ep, &w->event, 1, 2000);
  return NULL;
}

// A shutdown recorded on a socket not connected wakes an epoll_wait already
// blocked on it (sk_state_change).
static void shutdown_wakes_epoll(void) {
  struct { int domain, type; uint32_t events, want; } kinds[] = {
      {AF_INET, SOCK_DGRAM, EPOLLIN, EPOLLIN | EPOLLHUP},
      {AF_UNIX, SOCK_DGRAM, EPOLLIN | EPOLLET, EPOLLIN | EPOLLHUP},
      {AF_INET, SOCK_STREAM, EPOLLIN | EPOLLET, EPOLLIN | EPOLLHUP},
      {AF_UNIX, SOCK_STREAM, EPOLLIN | EPOLLET, EPOLLIN | EPOLLHUP},
  };
  for (int i = 0; i < 4; i++) {
    int s = socket(kinds[i].domain, kinds[i].type | SOCK_CLOEXEC, 0), ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event e = {.events = kinds[i].events, .data.fd = s};
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, s, &e) == 0);
    // The hangup a stream socket has from the start.
    CHECK(epoll_wait(ep, &e, 1, 0) == (kinds[i].type == SOCK_STREAM));
    struct waiter w = {.ep = ep};
    pthread_t t;
    CHECK(pthread_create(&t, NULL, epoll_waiter, &w) == 0);
    usleep(50000);
    CHECK(shutdown(s, SHUT_RDWR) == (kinds[i].domain == AF_UNIX ? 0 : -1));
    CHECK(pthread_join(t, NULL) == 0);
    CHECK(w.result == 1 && w.event.data.fd == s && w.event.events == kinds[i].want);
    close(ep);
    close(s);
  }
}

enum { RECV, READ, RECVMSG, POLL, SELECT, POLL_FOREVER };
struct blocked {
  int how, fd, result;
  short revents;
};

static void* block(void* arg) {
  struct blocked* b = arg;
  char byte;
  struct iovec v = {&byte, 1};
  struct msghdr m = {.msg_iov = &v, .msg_iovlen = 1};
  struct pollfd p = {b->fd, POLLIN, 0};
  struct timeval tv = {5, 0};
  fd_set set;
  FD_ZERO(&set);
  FD_SET(b->fd, &set);
  switch (b->how) {
    case RECV: b->result = (int)recv(b->fd, &byte, 1, 0); break;
    case READ: b->result = (int)read(b->fd, &byte, 1); break;
    case RECVMSG: b->result = (int)recvmsg(b->fd, &m, 0); break;
    case SELECT: b->result = select(b->fd + 1, &set, NULL, NULL, &tv); break;
    default: b->result = poll(&p, 1, b->how == POLL ? 5000 : -1);
  }
  b->revents = p.revents;
  return NULL;
}

static long ms_since(const struct timespec* t) {
  struct timespec now;
  clock_gettime(CLOCK_MONOTONIC, &now);
  return (now.tv_sec - t->tv_sec) * 1000 + (now.tv_nsec - t->tv_nsec) / 1000000;
}

// It wakes a receive, which is at end of file, and a poll too. A send
// shutdown ends neither, nor does another socket's.
static void shutdown_wakes_receive_and_poll(void) {
  int domains[] = {AF_INET, AF_UNIX};
  for (int i = 0; i < 2; i++) {
    for (int how = RECV; how <= POLL_FOREVER; how++) {
      int s = socket(domains[i], SOCK_DGRAM | SOCK_CLOEXEC, 0), other = socket(domains[i], SOCK_DGRAM | SOCK_CLOEXEC, 0);
      struct timeval tv = {5, 0};
      CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0);
      struct blocked b = {.how = how, .fd = s, .result = -2};
      pthread_t t;
      struct timespec start;
      CHECK(pthread_create(&t, NULL, block, &b) == 0);
      usleep(20000);
      shutdown(other, SHUT_RDWR);
      shutdown(s, SHUT_WR);
      usleep(20000);
      CHECK(__atomic_load_n(&b.result, __ATOMIC_SEQ_CST) == -2);
      clock_gettime(CLOCK_MONOTONIC, &start);
      shutdown(s, SHUT_RD);
      CHECK(pthread_join(t, NULL) == 0 && ms_since(&start) < 1000);
      CHECK(b.result == (how >= POLL));
      CHECK(how != POLL || b.revents == (POLLIN | POLLHUP));
      close(s);
      close(other);
    }
  }
}

static void* accepter(void* arg) {
  struct blocked* b = arg;
  b->result = accept(b->fd, NULL, NULL) < 0 ? -errno : 1;
  return NULL;
}

// A receive shutdown disconnects a TCP listener (inet_shutdown): accept
// fails with EINVAL, connects are refused and the queue is reset. An
// AF_UNIX one stays a listener whose accept ends once its queue is empty.
static void shutdown_ends_accept(void) {
  for (int unix_ = 0; unix_ < 2; unix_++) {
    struct sockaddr_storage a = {0};
    socklen_t al;
    if (unix_) al = path_addr((struct sockaddr_un*)&a, "stop");
    else *(struct sockaddr_in*)&a = (struct sockaddr_in){.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}, al = sizeof(struct sockaddr_in);
    int l = socket(a.ss_family, SOCK_STREAM | SOCK_CLOEXEC, 0), c = socket(a.ss_family, SOCK_STREAM | SOCK_CLOEXEC, 0);
    CHECK(bind(l, (struct sockaddr*)&a, al) == 0 && listen(l, 4) == 0);
    if (!unix_) CHECK(getsockname(l, (struct sockaddr*)&a, &al) == 0);
    int ep = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event e = {.events = EPOLLIN};
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, l, &e) == 0);
    struct blocked b = {.fd = l, .result = -2}, p = {.how = POLL, .fd = l, .result = -2};
    struct waiter w = {.ep = ep};
    pthread_t t[3];
    CHECK(shutdown(l, SHUT_WR) == 0);
    CHECK(pthread_create(&t[0], NULL, accepter, &b) == 0);
    CHECK(pthread_create(&t[1], NULL, block, &p) == 0);
    CHECK(pthread_create(&t[2], NULL, epoll_waiter, &w) == 0);
    usleep(50000);
    CHECK(__atomic_load_n(&b.result, __ATOMIC_SEQ_CST) == -2 && __atomic_load_n(&p.result, __ATOMIC_SEQ_CST) == -2);
    struct timespec start;
    clock_gettime(CLOCK_MONOTONIC, &start);
    CHECK(shutdown(l, SHUT_RDWR) == 0);
    for (int i = 0; i < 3; i++) CHECK(pthread_join(t[i], NULL) == 0);
    CHECK(ms_since(&start) < 1000 && b.result == -EINVAL);
    CHECK(p.result == 1 && p.revents == (unix_ ? POLLIN | POLLHUP : POLLHUP));
    CHECK(w.result == 1 && w.event.events == (unix_ ? EPOLLIN | EPOLLHUP : EPOLLHUP));
    CHECK(accept(l, NULL, NULL) == -1 && errno == EINVAL);
    CHECK(fcntl(l, F_SETFL, O_NONBLOCK) == 0);
    CHECK(accept(l, NULL, NULL) == -1 && errno == (unix_ ? EAGAIN : EINVAL));
    int on = -1;
    socklen_t ol = sizeof on;
    CHECK(getsockopt(l, SOL_SOCKET, SO_ACCEPTCONN, &on, &ol) == 0 && on == unix_);
    if (!unix_) {
      CHECK(connect(c, (struct sockaddr*)&a, al) == -1 && errno == ECONNREFUSED);
      CHECK(shutdown(l, SHUT_RDWR) == -1 && errno == ENOTCONN);
    }
    close(ep);
    close(c);
    close(l);

    // A connection queued already.
    l = socket(a.ss_family, SOCK_STREAM | SOCK_CLOEXEC, 0), c = socket(a.ss_family, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (unix_) al = path_addr((struct sockaddr_un*)&a, "stop2");
    else ((struct sockaddr_in*)&a)->sin_port = 0;
    CHECK(bind(l, (struct sockaddr*)&a, al) == 0 && listen(l, 4) == 0);
    CHECK(getsockname(l, (struct sockaddr*)&a, &al) == 0 && connect(c, (struct sockaddr*)&a, al) == 0);
    usleep(20000);
    CHECK(shutdown(l, SHUT_RD) == 0);
    int s = accept(l, NULL, NULL);
    char byte;
    if (unix_) CHECK(s >= 0 && write(s, "x", 1) == 1 && read(c, &byte, 1) == 1);
    else CHECK(s == -1 && errno == EINVAL && read(c, &byte, 1) == -1 && errno == ECONNRESET);
    if (s >= 0) close(s);
    close(c);
    close(l);
  }
}

static void options(void) {
  int s = socket(AF_UNIX, SOCK_STREAM, 0);
  int sz = 65536;
  CHECK(setsockopt(s, SOL_SOCKET, SO_SNDBUF, &sz, sizeof sz) == 0);
  CHECK(setsockopt(s, SOL_SOCKET, SO_RCVBUF, &sz, sizeof sz) == 0);
  int got = 0;
  socklen_t gl = sizeof got;
  CHECK(getsockopt(s, SOL_SOCKET, SO_RCVBUF, &got, &gl) == 0 && got >= sz);
  struct timeval tv = {1, 500000};
  CHECK(setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) == 0);
  struct timeval tg;
  gl = sizeof tg;
  CHECK(getsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tg, &gl) == 0 && tg.tv_sec == 1 && tg.tv_usec == 500000);
  int on = 1;
  CHECK(setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on) == 0);
  int dom = 0;
  gl = sizeof dom;
  CHECK(getsockopt(s, SOL_SOCKET, SO_DOMAIN, &dom, &gl) == 0 && dom == AF_UNIX);
  int err = -1;
  gl = sizeof err;
  CHECK(getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &gl) == 0 && err == 0);
  close(s);
  CHECK(socket(AF_BLUETOOTH, SOCK_RAW, 0) == -1 && errno == EAFNOSUPPORT);
  int one = 1;
  CHECK(setsockopt(0, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one) == -1);
}

static void inet_loopback(void) {
  socklen_t gl;
  int s = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  CHECK(s >= 0);
  int on = 1;
  CHECK(setsockopt(s, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on) == 0);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  CHECK(bind(s, (struct sockaddr*)&a, sizeof a) == 0);
  socklen_t al = sizeof a;
  CHECK(getsockname(s, (struct sockaddr*)&a, &al) == 0 && a.sin_family == AF_INET && a.sin_port != 0);
  CHECK(listen(s, 1) == 0);
  int c = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(connect(c, (struct sockaddr*)&a, sizeof a) == 0);
  CHECK(setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &on, sizeof on) == 0);
  // tcp(7): TCP_USER_TIMEOUT reads back as set, in milliseconds.
  unsigned ut = 0;
  socklen_t utl = sizeof ut;
  CHECK(getsockopt(c, IPPROTO_TCP, TCP_USER_TIMEOUT, &ut, &utl) == 0 && ut == 0);
  ut = 1500;
  CHECK(setsockopt(c, IPPROTO_TCP, TCP_USER_TIMEOUT, &ut, sizeof ut) == 0);
  ut = 0;
  CHECK(getsockopt(c, IPPROTO_TCP, TCP_USER_TIMEOUT, &ut, &utl) == 0 && ut == 1500);
  int neg = -1;
  CHECK(setsockopt(c, IPPROTO_TCP, TCP_USER_TIMEOUT, &neg, sizeof neg) == -1 && errno == EINVAL);
  struct sockaddr_in peer;
  socklen_t pl = sizeof peer;
  int d = accept(s, (struct sockaddr*)&peer, &pl);
  CHECK(d >= 0 && pl == sizeof peer && peer.sin_family == AF_INET && peer.sin_addr.s_addr == htonl(INADDR_LOOPBACK));
  CHECK(write(c, "tcp", 3) == 3);
  char buf[4];
  CHECK(read(d, buf, 3) == 3 && memcmp(buf, "tcp", 3) == 0);
  close(c);
  close(d);
  close(s);
  int u = socket(AF_INET6, SOCK_DGRAM, 0);
  CHECK(u >= 0);
  // libcore's DatagramSocket clears IP_MULTICAST_ALL, an IPv4-level
  // option Linux takes on an IPv6 socket too (ip(7)).
  int all = -1;
  gl = sizeof all;
  CHECK(getsockopt(u, IPPROTO_IP, IP_MULTICAST_ALL, &all, &gl) == 0 && all == 1);
  int off = 0, two = 2;
  CHECK(setsockopt(u, IPPROTO_IP, IP_MULTICAST_ALL, &off, sizeof off) == 0);
  CHECK(getsockopt(u, IPPROTO_IP, IP_MULTICAST_ALL, &all, &gl) == 0 && all == 0);
  CHECK(setsockopt(u, IPPROTO_IP, IP_MULTICAST_ALL, &two, sizeof two) == -1 && errno == EINVAL);
  struct sockaddr_in6 a6 = {.sin6_family = AF_INET6, .sin6_addr = IN6ADDR_LOOPBACK_INIT};
  CHECK(bind(u, (struct sockaddr*)&a6, sizeof a6) == 0);
  socklen_t l6 = sizeof a6;
  CHECK(getsockname(u, (struct sockaddr*)&a6, &l6) == 0 && a6.sin6_family == AF_INET6);
  CHECK(sendto(u, "u6", 2, 0, (struct sockaddr*)&a6, sizeof a6) == 2);
  struct sockaddr_in6 from;
  socklen_t fl = sizeof from;
  CHECK(recvfrom(u, buf, sizeof buf, 0, (struct sockaddr*)&from, &fl) == 2 && from.sin6_family == AF_INET6);
  close(u);
  // Datagram sockets that all set SO_REUSEADDR share a port (socket(7)).
  int d1 = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0), d2 = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(setsockopt(d1, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on) == 0);
  CHECK(setsockopt(d2, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on) == 0);
  struct sockaddr_in any = {.sin_family = AF_INET};
  CHECK(bind(d1, (struct sockaddr*)&any, sizeof any) == 0);
  al = sizeof any;
  CHECK(getsockname(d1, (struct sockaddr*)&any, &al) == 0 && any.sin_port != 0);
  CHECK(bind(d2, (struct sockaddr*)&any, sizeof any) == 0);
  close(d1);
  close(d2);
}

// connect(2) of a stream socket that is connecting: EALREADY while it
// still is, then the connection reported once (0, inet_stream_connect's
// SS_CONNECTING), then EISCONN. A blocking connect interrupted by a signal
// is restarted or retried this way.
static void inet_connect_again(void) {
  int s = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  CHECK(s >= 0);
  struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  CHECK(bind(s, (struct sockaddr*)&a, sizeof a) == 0);
  socklen_t al = sizeof a;
  CHECK(getsockname(s, (struct sockaddr*)&a, &al) == 0);
  CHECK(listen(s, 4) == 0);
  int c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
  CHECK(c >= 0);
  int r = connect(c, (struct sockaddr*)&a, sizeof a);
  CHECK(r == 0 || errno == EINPROGRESS);
  if (r == 0) {
    CHECK(connect(c, (struct sockaddr*)&a, sizeof a) == -1 && errno == EISCONN);
  } else {
    struct pollfd p = {.fd = c, .events = POLLOUT};
    CHECK(poll(&p, 1, 5000) == 1 && (p.revents & POLLOUT));
    CHECK(connect(c, (struct sockaddr*)&a, sizeof a) == 0);
    CHECK(connect(c, (struct sockaddr*)&a, sizeof a) == -1 && errno == EISCONN);
  }
  // A blocking socket's repeated connect waits for the connection.
  int b = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
  CHECK(b >= 0);
  r = connect(b, (struct sockaddr*)&a, sizeof a);
  CHECK(r == 0 || errno == EINPROGRESS);
  CHECK(fcntl(b, F_SETFL, fcntl(b, F_GETFL) & ~O_NONBLOCK) == 0);
  CHECK(r == 0 || connect(b, (struct sockaddr*)&a, sizeof a) == 0);
  int d = accept(s, NULL, NULL);
  CHECK(d >= 0);
  int e = accept(s, NULL, NULL);
  CHECK(e >= 0);
  CHECK(write(b, "b", 1) == 1);
  close(c);
  close(b);
  close(d);
  close(e);
  close(s);
}

int main(int argc, char** argv) {
  dir = argc > 1 ? argv[1] : "/data/local/tmp";
  RUN(seqpacket_pair_boundaries);
  RUN(seqpacket_listen_path);
  RUN(long_host_path);
  RUN(abstract_names);
  RUN(dgram_credentials);
  RUN(dgram_rights_and_credentials);
  RUN(dgram_full_receiver);
  RUN(scm_rights);
  RUN(pidfd_rights);
  RUN(close_with_unread_data);
  RUN(stream_passcred_and_shutdown);
  RUN(send_after_shutdown);
  RUN(shutdown_wakes_epoll);
  RUN(shutdown_wakes_receive_and_poll);
  RUN(shutdown_ends_accept);
  RUN(options);
  RUN(inet_loopback);
  RUN(inet_connect_again);
  DONE();
}
