// pipe(7): a write of up to PIPE_BUF bytes is not mixed with those of other
// writers, blocking or not, in a pipe or a FIFO, and poll, select and epoll
// find either writable once one fits (#3619).
#include "check.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#define FIFO "/data/local/tmp/fifo"

static char buf[1 << 17];

static void open_pair(int p[2], int fifo, int flags) {
    if (!fifo) {
        CHECK(pipe2(p, flags) == 0);
        return;
    }
    unlink(FIFO);
    CHECK(mkfifo(FIFO, 0600) == 0);
    p[0] = open(FIFO, O_RDONLY | O_NONBLOCK);
    p[1] = open(FIFO, O_WRONLY | flags);
    CHECK(p[0] >= 0 && p[1] >= 0);
    CHECK(fcntl(p[0], F_SETFL, flags) == 0);
}

static int queued(int fd) {
    int n = -1;
    ioctl(fd, FIONREAD, &n);
    return n;
}

// Records of these sizes, the last one not atomic.
static const int sizes[] = {513, 3000, 4096, 100, 10000};
#define KINDS 5
#define ATOMIC 4
#define RECORDS 400

// A record is its kind + 1, the first byte with the high bit; bytes of the
// last kind are 0.
static int writer(int fd, int kind, int nonblock) {
    static char record[10000];
    int len = sizes[kind];
    memset(record, kind < ATOMIC ? kind + 1 : 0, len);
    if (kind < ATOMIC)
        record[0] |= 0x80;
    struct iovec v[2] = {{record, 60}, {record + 60, len - 60}};
    for (int i = 0; i < RECORDS;) {
        ssize_t n = i % 2 ? writev(fd, v, 2) : write(fd, record, len);
        if (n == len) {
            i++;
        } else if (nonblock && n < 0 && errno == EAGAIN) {
            struct pollfd p = {fd, POLLOUT, 0};
            poll(&p, 1, -1);
        } else if (nonblock && kind == ATOMIC && n > 0) {
            i++;
        } else {
            return 1;
        }
    }
    return 0;
}

static void race(int fifo, int nonblock) {
    int p[2], counts[KINDS] = {0}, kind = -1, left = 0, mixed = 0;
    pid_t pids[KINDS];
    open_pair(p, fifo, 0);
    if (nonblock)
        fcntl(p[1], F_SETFL, O_NONBLOCK);
    // The children inherit what the parent's first write sets up.
    CHECK(write(p[1], "", 1) == 1);
    for (int k = 0; k < KINDS; k++) {
        pids[k] = fork();
        if (pids[k] == 0) {
            close(p[0]);
            _exit(writer(p[1], k, nonblock));
        }
    }
    close(p[1]);
    ssize_t n;
    for (int turn = 0; (n = read(p[0], buf, 700 + turn % 5 * 900)) > 0; turn++) {
        for (int i = 0; i < n; i++) {
            unsigned char b = buf[i];
            if (left > 0) {
                mixed += b != kind + 1;
                left--;
            } else if (b & 0x80) {
                kind = (b & 0x7f) - 1;
                left = sizes[kind] - 1;
                counts[kind]++;
            } else {
                mixed += b != 0;
            }
        }
    }
    CHECK(n == 0 && mixed == 0 && left == 0);
    for (int k = 0; k < KINDS; k++) {
        int status;
        CHECK(waitpid(pids[k], &status, 0) == pids[k] && status == 0);
        CHECK(k == ATOMIC || counts[k] == RECORDS);
    }
    close(p[0]);
}

static void t_blocking(void) { race(0, 0); }
static void t_nonblocking(void) { race(0, 1); }
static void t_fifo_blocking(void) { race(1, 0); }
static void t_fifo_nonblocking(void) { race(1, 1); }

static int polled(int fd, int timeout) {
    struct pollfd p = {fd, POLLOUT, 0};
    return poll(&p, 1, timeout) < 0 ? -1 : p.revents;
}

static int selected(int fd, long us) {
    fd_set set;
    FD_ZERO(&set);
    FD_SET(fd, &set);
    struct timeval timeout = {0, us};
    return select(fd + 1, NULL, &set, NULL, &timeout);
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

static void *drain(void *fd) {
    usleep(30000);
    read(*(int *)fd, buf, 3000);
    return NULL;
}

// A FIFO without a free page is not writable.
static void t_fifo_ready(void) {
    int p[2];
    pthread_t t;
    open_pair(p, 1, O_NONBLOCK);
    int level = watch(p[1], EPOLLOUT), edge = watch(p[1], EPOLLOUT | EPOLLET);
    CHECK(polled(p[1], 0) == POLLOUT && selected(p[1], 0) == 1);
    CHECK(waited(level, 0) == EPOLLOUT && waited(edge, 0) == EPOLLOUT);
    int n = 0;
    while (write(p[1], buf, 1000) == 1000)
        n += 1000;
    CHECK(errno == EAGAIN && queued(p[0]) == n);
    CHECK(read(p[0], buf, 2000) == 2000);
    CHECK(write(p[1], buf, 4096) == -1 && errno == EAGAIN);
    CHECK(polled(p[1], 0) == 0 && polled(p[1], 20) == 0);
    CHECK(selected(p[1], 0) == 0 && selected(p[1], 20000) == 0);
    CHECK(waited(level, 0) == 0 && waited(level, 20) == 0);
    CHECK(waited(edge, 0) == 0 && waited(edge, 20) == 0);
    pthread_create(&t, NULL, drain, p);
    CHECK(polled(p[1], 5000) == POLLOUT);
    pthread_join(t, NULL);
    CHECK(waited(level, 0) == EPOLLOUT && waited(level, 0) == EPOLLOUT);
    CHECK(waited(edge, 0) == EPOLLOUT);
    CHECK(write(p[1], buf, 4096) == 4096);
    CHECK(waited(level, 0) == 0);
    pthread_create(&t, NULL, drain, p);
    CHECK(waited(level, 5000) == EPOLLOUT);
    pthread_join(t, NULL);
    close(level);
    close(edge);
    close(p[0]);
    close(p[1]);
}

// A pipe is writable up to its last page from the start.
static void t_new_pipe(void) {
    int p[2], n = 0;
    CHECK(pipe2(p, O_NONBLOCK) == 0);
    int level = watch(p[1], EPOLLOUT);
    while (waited(level, 0) == EPOLLOUT && write(p[1], buf, 1024) == 1024)
        n += 1024;
    CHECK(n == 65536 - 3072);
    close(level);
    close(p[0]);
    close(p[1]);
}

static void on_signal(int sig) { (void)sig; }

static void *hang_up(void *fd) {
    usleep(30000);
    close(*(int *)fd);
    return NULL;
}

static pthread_t blocked;

static void *interrupt(void *unused) {
    usleep(30000);
    pthread_kill(blocked, SIGUSR1);
    return unused;
}

// A blocked write ends with a signal and the readers' close, and says what
// it wrote before.
static void ends(int fifo) {
    int p[2];
    pthread_t t;
    struct sigaction act = {.sa_handler = on_signal};
    sigaction(SIGUSR1, &act, NULL);
    signal(SIGPIPE, SIG_IGN);
    blocked = pthread_self();
    open_pair(p, fifo, 0);
    pthread_create(&t, NULL, interrupt, NULL);
    ssize_t held = write(p[1], buf, sizeof(buf));
    pthread_join(t, NULL);
    CHECK(held > 0 && held < (ssize_t)sizeof(buf) && queued(p[0]) == held);
    pthread_create(&t, NULL, interrupt, NULL);
    CHECK(write(p[1], buf, 4096) == -1 && errno == EINTR);
    pthread_join(t, NULL);
    CHECK(read(p[0], buf, 1000) == 1000);
    pthread_create(&t, NULL, hang_up, p);
    CHECK(write(p[1], buf, 4096) == -1 && errno == EPIPE);
    pthread_join(t, NULL);
    close(p[1]);
}

static void t_ends(void) { ends(0); }
static void t_fifo_ends(void) { ends(1); }

int main(void) {
    RUN(t_blocking);
    RUN(t_nonblocking);
    RUN(t_fifo_blocking);
    RUN(t_fifo_nonblocking);
    RUN(t_fifo_ready);
    RUN(t_new_pipe);
    RUN(t_ends);
    RUN(t_fifo_ends);
    DONE();
}
