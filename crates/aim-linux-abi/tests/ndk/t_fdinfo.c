// The lines each kind of file adds to /proc/<pid>/fdinfo/<fd> (proc(5)).
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/inotify.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/timerfd.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "check.h"

static char text[4096];

// What follows the four common lines, of process `pid`'s `fd`.
static const char *own(pid_t pid, int fd) {
  char path[64];
  snprintf(path, sizeof path, "/proc/%d/fdinfo/%d", pid, fd);
  int file = open(path, O_RDONLY | O_CLOEXEC);
  ssize_t n = file < 0 ? -1 : read(file, text, sizeof text - 1);
  close(file);
  text[n < 0 ? 0 : n] = 0;
  char *at = strstr(text, "\nino:\t");
  at = at ? strchr(at + 1, '\n') : NULL;
  return at ? at + 1 : "";
}

static unsigned sdev(dev_t dev) { return major(dev) << 20 | minor(dev); }

static void an_eventfd(void) {
  int fd = eventfd(0x2a, EFD_SEMAPHORE), other = eventfd(0, 0), id, other_id, semaphore;
  unsigned long long count;
  CHECK(sscanf(own(getpid(), fd), "eventfd-count: %llx\neventfd-id: %d\neventfd-semaphore: %d\n",
               &count, &id, &semaphore) == 3);
  CHECK(count == 0x2a && semaphore == 1 && !strncmp(own(getpid(), fd), "eventfd-count:               2a\n", 32));
  CHECK(sscanf(own(getpid(), other), "eventfd-count: %llx\neventfd-id: %d\neventfd-semaphore: %d\n",
               &count, &other_id, &semaphore) == 3);
  CHECK(count == 0 && semaphore == 0 && other_id != id);
  close(fd);
  close(other);
}

static void a_timerfd(void) {
  int fd = timerfd_create(CLOCK_BOOTTIME, 0), clock, flags;
  unsigned long long ticks, value, value_ns, interval, interval_ns;
  const char *lines =
      "clockid: %d\nticks: %llu\nsettime flags: %o\nit_value: (%llu, %llu)\nit_interval: (%llu, %llu)\n";
#define READ()                                                                               \
  CHECK(sscanf(own(getpid(), fd), lines, &clock, &ticks, &flags, &value, &value_ns, &interval, \
               &interval_ns) == 7)
  READ();
  CHECK(clock == CLOCK_BOOTTIME && !ticks && !flags && !value && !value_ns && !interval);
  struct itimerspec set = {.it_value = {100, 0}, .it_interval = {3, 5}}, now;
  CHECK(timerfd_settime(fd, 0, &set, NULL) == 0);
  READ();
  CHECK(!ticks && value == 99 && interval == 3 && interval_ns == 5);
  // A one-shot timer that ran out: its tick waits for a read.
  set = (struct itimerspec){.it_value = {0, 1}};
  CHECK(timerfd_settime(fd, TFD_TIMER_ABSTIME, &set, NULL) == 0);
  usleep(1000);
  READ();
  CHECK(ticks == 1 && flags == TFD_TIMER_ABSTIME && !value && !value_ns);
  CHECK(timerfd_gettime(fd, &now) == 0 && !now.it_value.tv_sec && !now.it_value.tv_nsec);
  close(fd);
}

static void a_signalfd(void) {
  sigset_t set;
  sigemptyset(&set);
  sigaddset(&set, SIGUSR1);
  sigaddset(&set, SIGTERM);
  int fd = signalfd(-1, &set, 0);
  struct stat st;
  CHECK(fstat(fd, &st) == 0 && st.st_mode == 0600);
  CHECK(!strcmp(own(getpid(), fd), "sigmask:\t0000000000004200\n"));
  close(fd);
}

static void an_epoll(void) {
  int ep = epoll_create1(0), file = open("/data/local/tmp/tfd", O_RDWR | O_CREAT, 0600), p[2];
  struct epoll_event e = {.events = EPOLLIN | EPOLLET, .data.u64 = 0x1234};
  struct stat st;
  char line[200];
  CHECK(pipe(p) == 0 && !strcmp(own(getpid(), ep), ""));
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &e) == 0 && fstat(p[0], &st) == 0);
  snprintf(line, sizeof line, "tfd: %8d events: %8x data: %16llx  pos:0 ino:%lx sdev:%x\n", p[0],
           e.events | EPOLLERR | EPOLLHUP, 0x1234ull, (long)st.st_ino, sdev(st.st_dev));
  CHECK(!strcmp(own(getpid(), ep), line));
  close(p[0]);
  CHECK(!strcmp(own(getpid(), ep), ""));
  close(p[1]);
  close(ep);
  close(file);
  unlink("/data/local/tmp/tfd");
}

static void an_inotify(void) {
  int fd = inotify_init1(0), wd = inotify_add_watch(fd, "/data/local/tmp", IN_CREATE | IN_ONLYDIR);
  struct stat st;
  char line[200];
  CHECK(wd > 0 && stat("/data/local/tmp", &st) == 0);
  snprintf(line, sizeof line, "inotify wd:%x ino:%lx sdev:%x mask:%x ignored_mask:0", wd,
           (long)st.st_ino, sdev(st.st_dev), IN_CREATE);
  CHECK(!strncmp(own(getpid(), fd), line, strlen(line)));
  close(fd);
}

static void a_pidfd(void) {
  int go[2];
  char line[64];
  CHECK(pipe(go) == 0);
  FORK_OR_SKIP(pid);
  if (pid == 0) {
    char c;
    close(go[1]);
    read(go[0], &c, 1);
    _exit(0);
  }
  int fd = syscall(SYS_pidfd_open, pid, 0);
  snprintf(line, sizeof line, "Pid:\t%d\nNSpid:\t%d\n", pid, pid);
  CHECK(!strcmp(own(getpid(), fd), line));
  close(go[1]);
  waitpid(pid, NULL, 0);
  CHECK(!strcmp(own(getpid(), fd), "Pid:\t-1\nNSpid:\t-1\n"));
  close(fd);
  close(go[0]);
}

static void another_process(void) {
  int fd = eventfd(7, 0);
  FORK_OR_SKIP(pid);
  while (pid == 0) pause();
  CHECK(!strncmp(own(pid, fd), "eventfd-count:                7\n", 32));
  kill(pid, SIGKILL);
  waitpid(pid, NULL, 0);
  close(fd);
}

int main(void) {
  RUN(an_eventfd);
  RUN(a_timerfd);
  RUN(a_signalfd);
  RUN(an_epoll);
  RUN(an_inotify);
  RUN(a_pidfd);
  RUN(another_process);
  DONE();
}
