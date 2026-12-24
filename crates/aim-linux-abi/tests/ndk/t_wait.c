// waitid(2) and wait4(2): only the events asked for, with the child's own
// pid, and pidfd_send_signal(2) on a /proc/<pid> directory.
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static siginfo_t info;

static int wait_for(idtype_t type, id_t id, int options) {
  memset(&info, 0, sizeof info);
  return waitid(type, id, &info, options);
}

static int is(pid_t pid, int code, int status) {
  return info.si_signo == SIGCHLD && info.si_pid == pid && info.si_code == code &&
         info.si_status == status;
}

static pid_t sleeper(void) {
  pid_t pid = fork();
  while (pid == 0) pause();
  return pid;
}

// A stopped child, whose stop nobody has waited for.
static pid_t stopped(void) {
  pid_t pid = sleeper();
  kill(pid, SIGSTOP);
  while (wait_for(P_PID, pid, WSTOPPED | WNOWAIT) == 0 && !info.si_pid) {
  }
  return pid;
}

static void end(pid_t pid) {
  kill(pid, SIGKILL);
  waitpid(pid, NULL, 0);
}

static void a_stop_not_asked_for_stays(void) {
  pid_t pid = stopped();
  CHECK(wait_for(P_PID, pid, WEXITED | WNOHANG) == 0 && info.si_pid == 0);
  CHECK(wait_for(P_PID, pid, WEXITED | WNOHANG | WNOWAIT) == 0 && info.si_pid == 0);
  CHECK(wait_for(P_ALL, 0, WCONTINUED | WNOHANG) == 0 && info.si_pid == 0);
  CHECK(wait_for(P_PID, pid, WSTOPPED) == 0 && is(pid, CLD_STOPPED, SIGSTOP));
  CHECK(wait_for(P_PID, pid, WSTOPPED | WNOHANG) == 0 && info.si_pid == 0);
  end(pid);
}

// The exit of one child, beside another that is stopped.
static void an_exit_beside_a_stop(void) {
  for (int left = 0; left <= WNOWAIT; left += WNOWAIT) {
    pid_t other = stopped(), pid = fork();
    if (pid == 0) {
      usleep(50000);
      _exit(7);
    }
    alarm(10);
    CHECK(wait_for(P_ALL, 0, WEXITED | left) == 0 && is(pid, CLD_EXITED, 7));
    alarm(0);
    if (left) CHECK(wait_for(P_PID, pid, WEXITED) == 0 && is(pid, CLD_EXITED, 7));
    CHECK(wait_for(P_PID, pid, WEXITED) == -1 && errno == ECHILD);
    CHECK(wait_for(P_PID, other, WSTOPPED | WNOHANG) == 0 && is(other, CLD_STOPPED, SIGSTOP));
    end(other);
  }
}

static void a_continued_child(void) {
  idtype_t types[] = {P_PID, P_PGID, P_ALL};
  for (int i = 0; i < 3; i++) {
    pid_t other = sleeper(), pid = stopped();
    id_t id = types[i] == P_PID ? pid : 0;
    CHECK(wait_for(types[i], id, WSTOPPED) == 0 && is(pid, CLD_STOPPED, SIGSTOP));
    kill(pid, SIGCONT);
    CHECK(wait_for(types[i], id, WCONTINUED | WNOWAIT) == 0 && is(pid, CLD_CONTINUED, SIGCONT));
    CHECK(wait_for(types[i], id, WCONTINUED) == 0 && is(pid, CLD_CONTINUED, SIGCONT));
    CHECK(wait_for(types[i], id, WCONTINUED | WNOHANG) == 0 && info.si_pid == 0);
    end(pid);
    end(other);
  }
}

static void how_a_child_ended(void) {
  pid_t pid = sleeper();
  struct rusage usage = {.ru_maxrss = -1};
  kill(pid, SIGKILL);
  CHECK(syscall(SYS_waitid, P_PID, pid, &info, WEXITED, &usage) == 0 &&
        is(pid, CLD_KILLED, SIGKILL) && usage.ru_maxrss > 0);
}

static void on_alarm(int signal) { (void)signal; }

// A signal ends a wait that has only a stop not asked for.
static void a_signal_ends_the_wait(void) {
  struct sigaction action = {.sa_handler = on_alarm};
  sigaction(SIGALRM, &action, NULL);
  pid_t pid = stopped();
  alarm(1);
  CHECK(wait_for(P_PID, pid, WEXITED | WNOWAIT) == -1 && errno == EINTR);
  signal(SIGALRM, SIG_DFL);
  end(pid);
}

static void the_least_pid(void) {
  CHECK(waitpid(INT_MIN, NULL, 0) == -1 && errno == ESRCH);
}

static void a_proc_directory_is_a_pidfd(void) {
  char path[32];
  pid_t pid = sleeper();
  snprintf(path, sizeof path, "/proc/%d", pid);
  int dir = open(path, O_DIRECTORY | O_CLOEXEC), other = open("/proc", O_DIRECTORY | O_CLOEXEC);
  CHECK(dir >= 0 && other >= 0);
  CHECK(syscall(SYS_pidfd_send_signal, other, 0, NULL, 0) == -1 && errno == EBADF);
  CHECK(syscall(SYS_pidfd_send_signal, dir, SIGTERM, NULL, 0) == 0);
  CHECK(wait_for(P_PID, pid, WEXITED) == 0 && is(pid, CLD_KILLED, SIGTERM));
  CHECK(syscall(SYS_pidfd_send_signal, dir, 0, NULL, 0) == -1 && errno == ESRCH);
  close(dir);
  dir = open("/proc/self", O_DIRECTORY | O_CLOEXEC);
  CHECK(syscall(SYS_pidfd_send_signal, dir, 0, NULL, 0) == 0);
  close(dir);
  close(other);
}

// pidfd_send_signal(2) passes the sender's siginfo, and every signal.
static void a_sent_siginfo_arrives(void) {
  int signals[] = {SIGUSR1, SIGRTMIN + 1};
  for (int i = 0; i < 2; i++) {
    int signal = signals[i];
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, signal);
    sigprocmask(SIG_BLOCK, &set, NULL);
    pid_t pid = fork();
    if (pid == 0) {
      siginfo_t got;
      if (sigwaitinfo(&set, &got) != signal || got.si_code != SI_USER) _exit(1);
      if (sigwaitinfo(&set, &got) != signal || got.si_code != SI_QUEUE) _exit(2);
      _exit(got.si_value.sival_int);
    }
    int fd = syscall(SYS_pidfd_open, pid, 0);
    CHECK(syscall(SYS_pidfd_send_signal, fd, signal, NULL, 0) == 0);
    usleep(100000);
    siginfo_t sent = {.si_signo = signal, .si_code = SI_QUEUE};
    sent.si_value.sival_int = 42;
    CHECK(syscall(SYS_pidfd_send_signal, fd, signal, &sent, 0) == 0);
    CHECK(wait_for(P_PID, pid, WEXITED) == 0 && is(pid, CLD_EXITED, 42));
    sent.si_code = SI_USER;
    CHECK(syscall(SYS_pidfd_send_signal, fd, signal, &sent, 0) == -1 && errno == ESRCH);
    close(fd);
  }
}

int main(void) {
  RUN(a_stop_not_asked_for_stays);
  RUN(an_exit_beside_a_stop);
  RUN(a_continued_child);
  RUN(how_a_child_ended);
  RUN(a_signal_ends_the_wait);
  RUN(the_least_pid);
  RUN(a_proc_directory_is_a_pidfd);
  RUN(a_sent_siginfo_arrives);
  DONE();
}
