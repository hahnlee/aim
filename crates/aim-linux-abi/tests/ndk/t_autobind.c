// The abstract names Linux gives AF_UNIX sockets that have none (unix(7),
// "Autobind feature"): at a bind of the family alone, and before a connect
// or a datagram send of a socket with SO_PASSCRED.
#include <errno.h>
#include <stddef.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include "check.h"

#define FAMILY sizeof(sa_family_t)
#define NAMED (FAMILY + 6)

static socklen_t name_of(int s, struct sockaddr_un *a) {
  socklen_t len = sizeof *a;
  memset(a, 0, sizeof *a);
  return getsockname(s, (struct sockaddr *)a, &len) == 0 ? len : 0;
}

// Whether `s` has a name of NUL and five hexadecimal digits.
static int named(int s) {
  struct sockaddr_un a;
  return name_of(s, &a) == NAMED && a.sun_path[0] == 0 &&
         strspn(a.sun_path + 1, "0123456789abcdef") == 5;
}

static int unnamed(int s) {
  struct sockaddr_un a;
  return name_of(s, &a) == FAMILY;
}

static int autobind(int s) {
  struct sockaddr_un a = {.sun_family = AF_UNIX};
  return bind(s, (struct sockaddr *)&a, FAMILY);
}

static int passcred(int type) {
  int s = socket(AF_UNIX, type, 0), on = 1;
  if (setsockopt(s, SOL_SOCKET, SO_PASSCRED, &on, sizeof on) != 0 || !unnamed(s)) return -1;
  return s;
}

static void binds(void) {
  int types[] = {SOCK_STREAM, SOCK_DGRAM, SOCK_SEQPACKET};
  for (int i = 0; i < 3; i++) {
    int s = socket(AF_UNIX, types[i], 0), other = socket(AF_UNIX, types[i], 0);
    struct sockaddr_un a, b;
    CHECK(unnamed(s));
    CHECK(autobind(s) == 0 && named(s));
    CHECK(autobind(other) == 0 && named(other));
    name_of(s, &a);
    name_of(other, &b);
    CHECK(memcmp(&a, &b, NAMED) != 0);
    // A socket that has a name keeps it, and takes no other.
    CHECK(autobind(s) == 0);
    name_of(s, &b);
    CHECK(memcmp(&a, &b, NAMED) == 0);
    CHECK(bind(s, (struct sockaddr *)&a, NAMED) == -1 && errno == EINVAL);
    close(s);
    close(other);
  }
}

static void listens(void) {
  int s = socket(AF_UNIX, SOCK_STREAM, 0), c = socket(AF_UNIX, SOCK_STREAM, 0);
  struct sockaddr_un a;
  CHECK(autobind(s) == 0);
  CHECK(listen(s, 1) == 0);
  name_of(s, &a);
  CHECK(connect(c, (struct sockaddr *)&a, NAMED) == 0);
  CHECK(unnamed(c));
  int peer = accept(s, NULL, NULL);
  char b = 'x';
  CHECK(write(c, &b, 1) == 1 && read(peer, &b, 1) == 1);
  close(peer);
  close(c);
  close(s);
}

// The receiver answers a datagram's sender.
static void datagram_answers(void) {
  int server = socket(AF_UNIX, SOCK_DGRAM, 0);
  struct sockaddr_un a, from;
  CHECK(autobind(server) == 0);
  name_of(server, &a);
  for (int connected = 0; connected < 2; connected++) {
    int c = passcred(SOCK_DGRAM);
    char b = 'x';
    if (connected) {
      CHECK(connect(c, (struct sockaddr *)&a, NAMED) == 0);
      CHECK(named(c));
      CHECK(send(c, &b, 1, 0) == 1);
    } else {
      CHECK(sendto(c, &b, 1, 0, (struct sockaddr *)&a, NAMED) == 1);
      CHECK(named(c));
    }
    socklen_t len = sizeof from;
    CHECK(recvfrom(server, &b, 1, 0, (struct sockaddr *)&from, &len) == 1);
    CHECK(len == NAMED && from.sun_path[0] == 0);
    CHECK(sendto(server, "y", 1, 0, (struct sockaddr *)&from, len) == 1);
    CHECK(recv(c, &b, 1, 0) == 1 && b == 'y');
    close(c);
  }
  close(server);
}

static void stream_connect(void) {
  int s = socket(AF_UNIX, SOCK_STREAM, 0), c = passcred(SOCK_STREAM);
  struct sockaddr_un a, from;
  CHECK(autobind(s) == 0 && listen(s, 1) == 0);
  name_of(s, &a);
  CHECK(connect(c, (struct sockaddr *)&a, NAMED) == 0);
  CHECK(named(c));
  socklen_t len = sizeof from;
  int peer = accept(s, (struct sockaddr *)&from, &len);
  CHECK(peer >= 0 && len == NAMED && from.sun_path[0] == 0);
  close(peer);
  close(c);
  close(s);
}

int main(void) {
  RUN(binds);
  RUN(listens);
  RUN(datagram_answers);
  RUN(stream_connect);
  DONE();
}
