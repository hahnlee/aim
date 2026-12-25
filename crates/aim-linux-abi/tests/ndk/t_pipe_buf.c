// pipe(7): a write of up to PIPE_BUF bytes to a non-blocking pipe is whole
// or EAGAIN, and poll, select and epoll find the pipe writable only once
// one fits (#3603).
#include "check.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/uio.h>
#include <unistd.h>

static char buf[65536];

static int queued(int fd) {
    int n = -1;
    ioctl(fd, FIONREAD, &n);
    return n;
}

static int polled(int fd, int timeout) {
    struct pollfd p = {fd, POLLOUT, 0};
    return poll(&p, 1, timeout) < 0 ? -1 : p.revents;
}

static int selected(int fd, struct timeval *timeout) {
    fd_set set;
    FD_ZERO(&set);
    FD_SET(fd, &set);
    return select(fd + 1, NULL, &set, NULL, timeout);
}

static int watch(int fd, unsigned events) {
    int ep = epoll_create1(0);
    struct epoll_event e = {.events = events};
    return epoll_ctl(ep, EPOLL_CTL_ADD, fd, &e) ? -1 : ep;
}

static int waited(int ep, int timeout) {
    struct epoll_event e = {0};
    int n = epoll_wait(ep, &e, 1, timeout);
    return n == 1 ? (int)e.events : n;
}

static void fill(int p[2]) {
    CHECK(pipe2(p, O_NONBLOCK) == 0);
    while (write(p[1], buf, 4096) == 4096) {
    }
    CHECK(errno == EAGAIN && queued(p[0]) == 65536);
}

static void t_whole(void) {
    int p[2];
    struct timeval now = {0, 0};
    fill(p);
    // 1000 bytes of the first page: no page is free.
    CHECK(read(p[0], buf, 1000) == 1000);
    CHECK(write(p[1], buf, 4096) == -1 && errno == EAGAIN);
    struct iovec v[2] = {{buf, 1000}, {buf, 1000}};
    CHECK(writev(p[1], v, 2) == -1 && errno == EAGAIN);
    CHECK(queued(p[0]) == 64536);
    CHECK(polled(p[1], 0) == 0 && polled(p[1], 20) == 0 && selected(p[1], &now) == 0);
    CHECK(read(p[0], buf, 3096) == 3096);
    CHECK(polled(p[1], 0) == POLLOUT && selected(p[1], &now) == 1);
    CHECK(write(p[1], buf, 4096) == 4096 && queued(p[0]) == 65536);
    close(p[0]);
    close(p[1]);
}

static void t_epoll(void) {
    int p[2];
    fill(p);
    int level = watch(p[1], EPOLLOUT), edge = watch(p[1], EPOLLOUT | EPOLLET);
    CHECK(read(p[0], buf, 1000) == 1000);
    CHECK(waited(level, 0) == 0 && waited(edge, 0) == 0);
    CHECK(read(p[0], buf, 3096) == 3096);
    CHECK(waited(level, 0) == EPOLLOUT && waited(level, 0) == EPOLLOUT);
    CHECK(waited(edge, 0) == EPOLLOUT && waited(edge, 0) == 0);
    close(p[0]);
    CHECK(waited(level, 0) == (EPOLLOUT | EPOLLERR));
    close(p[1]);
    close(level);
    close(edge);
}

static void *drain(void *fd) {
    for (int i = 0; i < 4; i++) {
        usleep(20000);
        read(*(int *)fd, buf, 1024);
    }
    return NULL;
}

static void *hang_up(void *fd) {
    usleep(20000);
    close(*(int *)fd);
    return NULL;
}

// A poll that began without a free page wakes for one, and for the readers'
// close.
static void t_wake(void) {
    int p[2];
    pthread_t t;
    fill(p);
    CHECK(read(p[0], buf, 1000) == 1000);
    pthread_create(&t, NULL, drain, p);
    CHECK(polled(p[1], 5000) == POLLOUT);
    CHECK(queued(p[0]) <= 65536 - 4096);
    pthread_join(t, NULL);
    while (write(p[1], buf, 4096) == 4096) {
    }
    CHECK(read(p[0], buf, 1000) == 1000);
    pthread_create(&t, NULL, drain, p);
    struct timeval limit = {5, 0};
    CHECK(selected(p[1], &limit) == 1 && queued(p[0]) <= 65536 - 4096);
    pthread_join(t, NULL);
    while (write(p[1], buf, 4096) == 4096) {
    }
    CHECK(read(p[0], buf, 1000) == 1000);
    pthread_create(&t, NULL, hang_up, p);
    CHECK(polled(p[1], 5000) & POLLERR);
    pthread_join(t, NULL);
    close(p[1]);
}

int main(void) {
    RUN(t_whole);
    RUN(t_epoll);
    RUN(t_wake);
    DONE();
}
