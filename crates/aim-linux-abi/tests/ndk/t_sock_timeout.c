// The waits of accept (SO_RCVTIMEO) and connect (SO_SNDTIMEO).
#include <arpa/inet.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static int listener(int family, struct sockaddr_storage *address, socklen_t *length) {
  struct sockaddr_in *in = (struct sockaddr_in *)address;
  in->sin_family = family;
  in->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  // An AF_UNIX one is given an abstract name.
  *length = family == AF_UNIX ? sizeof(sa_family_t) : sizeof *in;
  int s = socket(family, SOCK_STREAM, 0);
  if (bind(s, (struct sockaddr *)address, *length) || listen(s, 8)) return -1;
  *length = sizeof *address;
  return getsockname(s, (struct sockaddr *)address, length) ? -1 : s;
}

static int limit(int s, int option, int ms) {
  struct timeval timeout = {.tv_usec = ms * 1000};
  return setsockopt(s, SOL_SOCKET, option, &timeout, sizeof timeout);
}

static void on_alarm(int signal) { (void)signal; }

static void alarm_in(int ms) {
  struct itimerval timer = {.it_value.tv_usec = ms * 1000};
  setitimer(ITIMER_REAL, &timer, NULL);
}

static void accept_ends(int family) {
  struct sockaddr_storage address = {0};
  socklen_t length;
  int s = listener(family, &address, &length);
  CHECK(s >= 0);
  CHECK(limit(s, SO_RCVTIMEO, 50) == 0);
  long start = now_ms();
  CHECK(accept(s, NULL, NULL) == -1 && errno == EAGAIN);
  long took = now_ms() - start;
  CHECK(took >= 49 && took < 1000);
  // One queued, and one that comes in time.
  int client = socket(family, SOCK_STREAM, 0);
  CHECK(connect(client, (struct sockaddr *)&address, length) == 0);
  int accepted = accept(s, NULL, NULL);
  CHECK(accepted >= 0);
  close(accepted), close(client);
  CHECK(limit(s, SO_RCVTIMEO, 900) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (child == 0) {
    usleep(20000);
    client = socket(family, SOCK_STREAM, 0);
    _exit(connect(client, (struct sockaddr *)&address, length) != 0);
  }
  accepted = accept(s, NULL, NULL);
  CHECK(accepted >= 0);
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  close(accepted);
  // A timed one is not restarted, SA_RESTART or not.
  struct sigaction action = {.sa_handler = on_alarm, .sa_flags = SA_RESTART};
  CHECK(sigaction(SIGALRM, &action, NULL) == 0);
  alarm_in(30);
  start = now_ms();
  CHECK(accept(s, NULL, NULL) == -1 && errno == EINTR);
  CHECK(now_ms() - start < 800);
  close(s);
}

static void accept_ends_inet(void) { accept_ends(AF_INET); }
static void accept_ends_unix(void) { accept_ends(AF_UNIX); }

static void *accept_once(void *s) {
  int accepted = accept(*(int *)s, NULL, NULL);
  if (accepted < 0) return (void *)(long)errno;
  close(accepted);
  return NULL;
}

// One connection wakes all that wait for it; those without it end in time.
static void accepts_share_a_connection(void) {
  struct sockaddr_storage address = {0};
  socklen_t length;
  int s = listener(AF_INET, &address, &length);
  CHECK(s >= 0);
  CHECK(limit(s, SO_RCVTIMEO, 60) == 0);
  for (int round = 0; round < 5; round++) {
    pthread_t threads[8];
    for (int i = 0; i < 8; i++) CHECK(!pthread_create(&threads[i], NULL, accept_once, &s));
    usleep(20000);
    int client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(connect(client, (struct sockaddr *)&address, length) == 0);
    int took = 0;
    for (int i = 0; i < 8; i++) {
      void *error;
      CHECK(pthread_join(threads[i], &error) == 0);
      took += error == NULL;
      CHECK(error == NULL || (long)error == EAGAIN);
    }
    CHECK(took == 1);
    close(client);
  }
  close(s);
}

static void connect_in_time(void) {
  struct sockaddr_storage address = {0};
  socklen_t length;
  int s = listener(AF_INET, &address, &length);
  CHECK(s >= 0);
  int client = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(limit(client, SO_SNDTIMEO, 500) == 0);
  CHECK(connect(client, (struct sockaddr *)&address, length) == 0);
  CHECK(connect(client, (struct sockaddr *)&address, length) == -1 && errno == EISCONN);
  // The socket still blocks.
  CHECK(limit(client, SO_RCVTIMEO, 30) == 0);
  long start = now_ms();
  char byte;
  CHECK(read(client, &byte, 1) == -1 && errno == EAGAIN);
  CHECK(now_ms() - start >= 29);
  close(client), close(s);
  client = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(limit(client, SO_SNDTIMEO, 500) == 0);
  CHECK(connect(client, (struct sockaddr *)&address, length) == -1 && errno == ECONNREFUSED);
  close(client);
}

// A full AF_UNIX listener lets connects wait, and refuses once it is closed.
static void connect_to_full_listener(void) {
  struct sockaddr_storage address = {0};
  socklen_t length;
  int s = listener(AF_UNIX, &address, &length);
  CHECK(s >= 0);
  CHECK(listen(s, 1) == 0);
  int clients[3];
  for (int i = 0; i < 3; i++) clients[i] = socket(AF_UNIX, SOCK_STREAM, 0);
  for (int i = 0; i < 2; i++) CHECK(!connect(clients[i], (struct sockaddr *)&address, length));
  int client = clients[2];
  CHECK(limit(client, SO_SNDTIMEO, 50) == 0);
  long start = now_ms();
  CHECK(connect(client, (struct sockaddr *)&address, length) == -1 && errno == EAGAIN);
  CHECK(now_ms() - start >= 49);
  CHECK(fcntl(client, F_SETFL, O_NONBLOCK) == 0);
  CHECK(connect(client, (struct sockaddr *)&address, length) == -1 && errno == EAGAIN);
  CHECK(fcntl(client, F_SETFL, 0) == 0);
  struct sigaction action = {.sa_handler = on_alarm, .sa_flags = SA_RESTART};
  CHECK(sigaction(SIGALRM, &action, NULL) == 0);
  CHECK(limit(client, SO_SNDTIMEO, 900) == 0);
  alarm_in(30);
  CHECK(connect(client, (struct sockaddr *)&address, length) == -1 && errno == EINTR);
  CHECK(limit(client, SO_SNDTIMEO, 0) == 0);
  for (int closed = 0; closed < 2; closed++) {
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
      usleep(30000);
      if (closed == 0) close(accept(s, NULL, NULL));
      usleep(100000);
      _exit(0);
    }
    // Then only the child holds the listener.
    if (closed == 1) close(s), client = socket(AF_UNIX, SOCK_STREAM, 0);
    int r = connect(client, (struct sockaddr *)&address, length);
    CHECK(closed ? r == -1 && errno == ECONNREFUSED : r == 0);
    CHECK(waitpid(child, NULL, 0) == child);
  }
  for (int i = 0; i < 3; i++) close(clients[i]);
  close(client);
}

// Whenever a signal comes, it ends the wait for a full listener.
static void a_signal_ends_any_connect(void) {
  struct sockaddr_storage address = {0};
  socklen_t length;
  int s = listener(AF_UNIX, &address, &length);
  CHECK(s >= 0);
  CHECK(listen(s, 1) == 0);
  int clients[3];
  for (int i = 0; i < 3; i++) clients[i] = socket(AF_UNIX, SOCK_STREAM, 0);
  for (int i = 0; i < 2; i++) CHECK(!connect(clients[i], (struct sockaddr *)&address, length));
  int missed = 0;
  for (int round = 0; round < 200; round++) {
    // A timed wait is not restarted, SA_RESTART or not.
    int timed = round % 2;
    struct sigaction action = {.sa_handler = on_alarm, .sa_flags = timed ? SA_RESTART : 0};
    CHECK(sigaction(SIGALRM, &action, NULL) == 0);
    CHECK(limit(clients[2], SO_SNDTIMEO, timed ? 100 : 0) == 0);
    // One that is missed is followed by another.
    struct itimerval timer = {{.tv_usec = 200000}, {.tv_usec = 1000 + round * 10}};
    setitimer(ITIMER_REAL, &timer, NULL);
    long start = now_ms();
    int r = connect(clients[2], (struct sockaddr *)&address, length);
    missed += r != -1 || errno != EINTR || now_ms() - start >= 90;
    setitimer(ITIMER_REAL, &(struct itimerval){0}, NULL);
  }
  CHECK(missed == 0);
  for (int i = 0; i < 3; i++) close(clients[i]);
  close(s);
}

// MSG_WAITALL returns what came before the timeout, or a signal.
static void waits_for_all(void) {
  for (int signalled = 0; signalled < 2; signalled++) {
    int s[2];
    char bytes[8];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    if (signalled) {
      struct sigaction action = {.sa_handler = on_alarm};
      sigaction(SIGALRM, &action, NULL);
      alarm_in(50);
    } else {
      CHECK(limit(s[1], SO_RCVTIMEO, 50) == 0);
    }
    CHECK(write(s[0], "abc", 3) == 3);
    long start = now_ms();
    CHECK(recv(s[1], bytes, 8, MSG_WAITALL) == 3);
    long took = now_ms() - start;
    CHECK(took >= 40 && took < 1000);
    CHECK(recv(s[1], bytes, 8, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    close(s[0]);
    close(s[1]);
  }
}

int main(void) {
  RUN(accept_ends_inet);
  RUN(accept_ends_unix);
  RUN(accepts_share_a_connection);
  RUN(connect_in_time);
  RUN(connect_to_full_listener);
  RUN(a_signal_ends_any_connect);
  RUN(waits_for_all);
  DONE();
}
