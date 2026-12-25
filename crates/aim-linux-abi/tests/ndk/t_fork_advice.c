// What madvise says a fork child gets (MADV_WIPEONFORK, MADV_DONTFORK), and
// advice for a range with a hole (#3610).
#include <sched.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

#define PG 16384
#define RW (PROT_READ | PROT_WRITE)

static char* map(size_t len, int flags) {
  char* p = mmap(NULL, len, RW, MAP_ANONYMOUS | flags, -1, 0);
  if (p == MAP_FAILED) abort();
  memset(p, 7, len);
  return p;
}

// Whether [p, p + PG) is mapped.
static int mapped(char* p) {
  unsigned char v;
  return mincore(p, PG, &v) == 0;
}

static int filled(const char* p, size_t len, char c) {
  while (len--) {
    if (*p++ != c) return 0;
  }
  return 1;
}

#define IN_CHILD(cond)                                       \
  do {                                                       \
    int st;                                                  \
    FORK_OR_SKIP(c);                                         \
    if (c == 0) _exit(!(cond));                              \
    CHECK(waitpid(c, &st, 0) == c && st == 0);               \
  } while (0)

static void wiped_in_the_child(void) {
  char* p = map(4 * PG, MAP_PRIVATE);
  CHECK(madvise(p + PG, 2 * PG, MADV_WIPEONFORK) == 0);
  IN_CHILD(filled(p, PG, 7) && filled(p + PG, 2 * PG, 0) && filled(p + 3 * PG, PG, 7) &&
           (p[PG] = 1) == 1);
  CHECK(filled(p, 4 * PG, 7));
  // Part of it is asked to be kept again.
  CHECK(madvise(p + PG, PG, MADV_KEEPONFORK) == 0);
  IN_CHILD(filled(p, 2 * PG, 7) && filled(p + 2 * PG, PG, 0));
  munmap(p, 4 * PG);
}

static void wiped_in_the_grandchild(void) {
  char* p = map(PG, MAP_PRIVATE);
  CHECK(madvise(p, PG, MADV_WIPEONFORK) == 0);
  FORK_OR_SKIP(c);
  int st;
  if (c == 0) {
    memset(p, 5, PG);
    pid_t g = fork();
    if (g == 0) _exit(!filled(p, PG, 0));
    _exit(waitpid(g, &st, 0) != g || st != 0 || !filled(p, PG, 5));
  }
  CHECK(waitpid(c, &st, 0) == c && st == 0);
  munmap(p, PG);
}

static void wiped_keeps_its_protection(void) {
  char* p = map(3 * PG, MAP_PRIVATE);
  CHECK(madvise(p, 3 * PG, MADV_WIPEONFORK) == 0);
  CHECK(mprotect(p, PG, PROT_READ) == 0 && mprotect(p + PG, PG, PROT_NONE) == 0);
  FORK_OR_SKIP(c);
  if (c == 0) {
    if (!filled(p, PG, 0) || !filled(p + 2 * PG, PG, 0)) _exit(1);
    if (mprotect(p + PG, PG, PROT_READ) != 0 || !filled(p + PG, PG, 0)) _exit(2);
    p[0] = 1;
    _exit(3);
  }
  int st;
  CHECK(waitpid(c, &st, 0) == c && WIFSIGNALED(st) && WTERMSIG(st) == SIGSEGV);
  munmap(p, 3 * PG);
}

static void wipe_goes_with_the_mapping(void) {
  char* p = map(2 * PG, MAP_PRIVATE);
  CHECK(madvise(p, 2 * PG, MADV_WIPEONFORK) == 0);
  // A new mapping at the address has no advice.
  CHECK(mmap(p, PG, RW, MAP_ANONYMOUS | MAP_PRIVATE | MAP_FIXED, -1, 0) == p);
  memset(p, 7, PG);
  IN_CHILD(filled(p, PG, 7) && filled(p + PG, PG, 0));
  // A moved one keeps it, and what it grows by has it.
  char* q = mremap(p + PG, PG, 2 * PG, MREMAP_MAYMOVE);
  CHECK(q != MAP_FAILED);
  memset(q, 7, 2 * PG);
  IN_CHILD(filled(q, 2 * PG, 0));
  munmap(p, PG);
  munmap(q, 2 * PG);
}

static void only_private_anonymous_memory_is_wiped(void) {
  char* s = map(PG, MAP_SHARED);
  CHECK(madvise(s, PG, MADV_WIPEONFORK) == -1 && errno == EINVAL);
  munmap(s, PG);
  FILE* f = fopen("/proc/self/exe", "r");
  char* m = mmap(NULL, PG, PROT_READ, MAP_PRIVATE, fileno(f), 0);
  CHECK(m != MAP_FAILED && madvise(m, PG, MADV_WIPEONFORK) == -1 && errno == EINVAL);
  munmap(m, PG);
  fclose(f);
}

static void not_in_the_child(void) {
  char* p = map(3 * PG, MAP_PRIVATE);
  char* s = map(PG, MAP_SHARED);
  CHECK(madvise(p + PG, PG, MADV_DONTFORK) == 0 && madvise(s, PG, MADV_DONTFORK) == 0);
  IN_CHILD(mapped(p) && !mapped(p + PG) && mapped(p + 2 * PG) && !mapped(s));
  CHECK(filled(p, 3 * PG, 7) && filled(s, PG, 7));
  CHECK(madvise(p, 3 * PG, MADV_DOFORK) == 0);
  IN_CHILD(filled(p, 3 * PG, 7));
  munmap(p, 3 * PG);
  munmap(s, PG);
}

// With CLONE_VM the memory is the parent's: nothing is taken from it.
static void vfork_child_sees_the_memory(void) {
  char* p = map(2 * PG, MAP_PRIVATE);
  CHECK(madvise(p, PG, MADV_WIPEONFORK) == 0 && madvise(p + PG, PG, MADV_DONTFORK) == 0);
  pid_t c = vfork();
  if (c == 0) _exit(!filled(p, 2 * PG, 7));
  int st;
  CHECK(c > 0 && waitpid(c, &st, 0) == c && st == 0);
  munmap(p, 2 * PG);
}

static void advice_past_a_hole(void) {
  static const int advice[] = {MADV_NORMAL,     MADV_RANDOM, MADV_WILLNEED, MADV_DONTNEED,
                               MADV_FREE,       MADV_COLD,   MADV_DONTFORK, MADV_DOFORK,
                               MADV_WIPEONFORK, MADV_KEEPONFORK};
  char* p = map(3 * PG, MAP_PRIVATE);
  munmap(p + PG, PG);
  for (unsigned i = 0; i < sizeof(advice) / sizeof(*advice); i++) {
    CHECK(madvise(p, 3 * PG, advice[i]) == -1 && errno == ENOMEM);
    CHECK(madvise(p, PG, advice[i]) == 0 && madvise(p, 0, advice[i]) == 0);
  }
  // It was given to what is there.
  memset(p + 2 * PG, 7, PG);
  CHECK(madvise(p, 3 * PG, MADV_DONTNEED) == -1 && filled(p + 2 * PG, PG, 0));
  munmap(p, 3 * PG);
}

int main(void) {
  RUN(wiped_in_the_child);
  RUN(wiped_in_the_grandchild);
  RUN(wiped_keeps_its_protection);
  RUN(wipe_goes_with_the_mapping);
  RUN(only_private_anonymous_memory_is_wiped);
  RUN(not_in_the_child);
  RUN(vfork_child_sees_the_memory);
  RUN(advice_past_a_hole);
  DONE();
}
