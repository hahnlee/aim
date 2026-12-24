// Sockets that processes share while others look at them.
#include <arpa/inet.h>
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

#define ROUNDS 60
#define FORKS 4

static int status_of(pid_t pid) {
  int status = -1;
  return waitpid(pid, &status, 0) == pid ? status : -1;
}

// fork() in a process while another shuts down a socket the two share.
static void fork_while_sockets_change(void) {
  for (int round = 0; round < ROUNDS; round++) {
    int s[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, s) == 0);
    pid_t forker = fork();
    CHECK(forker >= 0);
    if (forker == 0) {
      for (int i = 0; i < FORKS; i++) {
        pid_t child = fork();
        if (child < 0) _exit(errno);
        if (child == 0) _exit(0);
        if (status_of(child) != 0) _exit(255);
      }
      _exit(0);
    }
    int status = 0;
    pid_t ended;
    while ((ended = waitpid(forker, &status, WNOHANG)) == 0) {
      CHECK(shutdown(s[0], SHUT_RD) == 0);
      usleep(100);
    }
    CHECK(ended == forker);
    if (status != 0) printf("round %d: status %#x\n", round, status);
    CHECK(status == 0);
    close(s[0]), close(s[1]);
  }
}

// The socket tables list the sockets of a process that closes descriptors of
// them, which still wait afterwards.
static void tables_of_sockets_being_closed(void) {
  struct sockaddr_in address = {.sin_family = AF_INET,
                                .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
  struct timeval brief = {.tv_usec = 1000};
  socklen_t length = sizeof address;
  int fds[2], listener = socket(AF_INET, SOCK_STREAM, 0);
  CHECK(bind(listener, (struct sockaddr *)&address, sizeof address) == 0);
  CHECK(listen(listener, 1) == 0);
  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
  CHECK(getsockname(listener, (struct sockaddr *)&address, &length) == 0);
  CHECK(setsockopt(fds[0], SOL_SOCKET, SO_RCVTIMEO, &brief, sizeof brief) == 0);
  pid_t parent = getpid(), closer = fork();
  CHECK(closer >= 0);
  if (closer == 0) {
    while (getppid() == parent) close(dup(listener)), close(dup(fds[0]));
    _exit(0);
  }
  static char text[1 << 16];
  for (int i = 0; i < 300; i++) {
    int table = open(i % 2 ? "/proc/net/tcp" : "/proc/net/unix", O_RDONLY);
    CHECK(table >= 0);
    CHECK(read(table, text, sizeof text) > 0);
    close(table);
    CHECK(shutdown(fds[1], SHUT_RD) == 0);
  }
  char byte;
  pid_t connecting = fork();
  CHECK(connecting >= 0);
  if (connecting == 0) {
    usleep(20000);
    int s = socket(AF_INET, SOCK_STREAM, 0);
    _exit(connect(s, (struct sockaddr *)&address, sizeof address) != 0);
  }
  int accepted = accept(listener, NULL, NULL);
  CHECK(accepted >= 0);
  CHECK(status_of(connecting) == 0);
  CHECK(read(fds[0], &byte, 1) == -1 && errno == EAGAIN);
  CHECK(kill(closer, SIGKILL) == 0);
  CHECK(waitpid(closer, NULL, 0) == closer);
  close(accepted), close(listener), close(fds[0]), close(fds[1]);
}

int main(void) {
  RUN(tables_of_sockets_being_closed);
  RUN(fork_while_sockets_change);
  DONE();
}
