// A fault that meets a signal: the fault's handler still sees the faulting
// instruction and address, and the thread goes on.
#include <pthread.h>
#include <signal.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

#include "check.h"

void touch(char *p);
void undefined(void);
__asm__(".globl touch\ntouch: strb wzr, [x0]\nret\n"
        ".globl undefined\nundefined: udf #1\nret\n");

static char *page;
static volatile sig_atomic_t stop, signals, faults;

static void on_signal(int sig) {
  (void)sig;
  signals++;
}

static void on_fault(int sig, siginfo_t *info, void *context) {
  ucontext_t *uc = context;
  void *at = sig == SIGILL ? (void *)undefined : (void *)touch;
  void *address = sig == SIGILL ? (void *)undefined : (void *)page;
  if ((void *)uc->uc_mcontext.pc != at || info->si_addr != address) {
    static const char message[] = "FAIL: a handler saw another fault than the thread's\n";
    write(1, message, sizeof(message) - 1);
    _exit(1);
  }
  uc->uc_mcontext.pc += 4;
  faults++;
}

static void *run(void *kind) {
  while (!stop) kind ? undefined() : touch(page);
  return 0;
}

static long now_ms(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static void meet(void *kind, int other_process) {
  stop = signals = faults = 0;
  pthread_t thread;
  CHECK(pthread_create(&thread, 0, run, kind) == 0);
  pid_t tid = pthread_gettid_np(thread), self = getpid();
  long end = now_ms() + 700;
  if (other_process) {
    pid_t child = fork();
    CHECK(child >= 0);
    if (child == 0) {
      while (now_ms() < end) kill(self, SIGHUP);
      _exit(0);
    }
    int status;
    while (waitpid(child, &status, 0) != child) CHECK(errno == EINTR);
    CHECK(status == 0);
  } else {
    while (now_ms() < end) CHECK(syscall(SYS_tgkill, self, tid, SIGHUP) == 0);
  }
  stop = 1;
  CHECK(pthread_join(thread, 0) == 0);
  CHECK(faults > 0 && signals > 0);
}

static void segv_and_tgkill(void) { meet(0, 0); }
static void segv_and_kill_from_outside(void) { meet(0, 1); }
static void sigill_and_tgkill(void) { meet("undefined", 0); }
static void sigill_and_kill_from_outside(void) { meet("undefined", 1); }

static void setup(void) {
  page = mmap(0, 16384, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  CHECK(page != MAP_FAILED);
  struct sigaction act = {.sa_handler = on_signal, .sa_flags = SA_RESTART};
  CHECK(sigaction(SIGHUP, &act, 0) == 0);
  act = (struct sigaction){.sa_sigaction = on_fault, .sa_flags = SA_SIGINFO};
  CHECK(sigaction(SIGSEGV, &act, 0) == 0 && sigaction(SIGILL, &act, 0) == 0);
}

int main(void) {
  RUN(setup);
  RUN(segv_and_tgkill);
  RUN(segv_and_kill_from_outside);
  RUN(sigill_and_tgkill);
  RUN(sigill_and_kill_from_outside);
  DONE();
}
