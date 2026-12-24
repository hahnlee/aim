// The working directory is a directory, not a path: it follows a rename,
// goes with a removal, and passes to children and programs.
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

static char base[64], here[128], gone[128], link_[256];

static const char *path(const char *name) {
  static char buf[4][128];
  static int next;
  char *p = buf[next++ % 4];
  snprintf(p, 128, "%s/%s", base, name);
  return p;
}

// Whether getcwd and /proc/self/cwd both say `want`.
static int is(const char *want) {
  memset(link_, 0, sizeof link_);
  return getcwd(here, sizeof here) && !strcmp(here, want) &&
         readlink("/proc/self/cwd", link_, sizeof link_ - 1) > 0 && !strcmp(link_, want);
}

static void renamed(void) {
  CHECK(mkdir(path("a"), 0755) == 0 && chdir(path("a")) == 0 && is(path("a")));
  CHECK(rename(path("a"), path("b")) == 0 && is(path("b")));
  CHECK(mkdir(path("a"), 0755) == 0);
  int fd = open("file", O_CREAT | O_WRONLY, 0644);
  CHECK(fd >= 0 && close(fd) == 0);
  CHECK(access(path("b/file"), F_OK) == 0 && access(path("a/file"), F_OK) == -1);
  CHECK(mkdir("sub", 0755) == 0 && chdir("sub") == 0 && is(path("b/sub")));
  CHECK(rename(path("b"), path("a")) == 0 && is(path("a/sub")));
  CHECK(chdir("..") == 0 && is(path("a")));
  CHECK(rmdir("sub") == 0 && unlink("file") == 0);
}

// In a fork child and in a program it executes, as in this one.
static void passed_on(void) {
  CHECK(is(path("a")));
  for (int exec = 0; exec < 2; exec++) {
    int status = -1, go[2];
    char c;
    CHECK(pipe(go) == 0);
    pid_t pid = fork();
    if (pid == 0) {
      read(go[0], &c, 1);
      if (exec) {
        dup2(go[0], 0);
        execl("/proc/self/exe", "t", path("c"), (char *)0);
      }
      _exit(!is(path("c")));
    }
    CHECK(rename(path("a"), path("c")) == 0 && write(go[1], "gg", 2) == 2);
    CHECK(waitpid(pid, &status, 0) == pid && status == 0);
    CHECK(rename(path("c"), path("a")) == 0);
    close(go[0]);
    close(go[1]);
  }
}

static void by_descriptor(void) {
  int fd = open(path("a"), O_RDONLY | O_DIRECTORY), ref = open(path("a"), O_PATH);
  CHECK(fd >= 0 && ref >= 0);
  CHECK(chdir("/") == 0 && is("/"));
  CHECK(rename(path("a"), path("b")) == 0);
  CHECK(fchdir(fd) == 0 && is(path("b")));
  CHECK(chdir("/proc/self") == 0 && access("status", R_OK) == 0);
  CHECK(fchdir(ref) == 0 && is(path("b")));
  CHECK(rename(path("b"), path("a")) == 0 && is(path("a")));
  int file = open("/proc/self/exe", O_RDONLY);
  CHECK(fchdir(file) == -1 && errno == ENOTDIR);
  CHECK(chdir("/proc/self/exe") == -1 && errno == ENOTDIR);
  CHECK(chdir("missing") == -1 && errno == ENOENT);
  CHECK(is(path("a")));
  close(file);
  close(fd);
  close(ref);
}

static void removed(void) {
  snprintf(gone, sizeof gone, "%s (deleted)", path("a"));
  CHECK(rmdir(path("a")) == 0);
  for (int i = 0; i < 2; i++) {
    CHECK(getcwd(here, sizeof here) == 0 && errno == ENOENT);
    memset(link_, 0, sizeof link_);
    CHECK(readlink("/proc/self/cwd", link_, sizeof link_ - 1) > 0 && !strcmp(link_, gone));
    CHECK(open("file", O_CREAT | O_WRONLY, 0644) == -1 && errno == ENOENT);
    // Another directory there is not it.
    if (i == 0) CHECK(mkdir(path("a"), 0755) == 0);
  }
  CHECK(chdir(path("a")) == 0 && is(path("a")));
  CHECK(chdir("/") == 0 && rmdir(path("a")) == 0);
}

int main(int argc, char **argv) {
  if (argc > 1) return !is(argv[1]);
  mkdir("/data/local/tmp", 0755);
  strcpy(base, "/data/local/tmp/cwdXXXXXX");
  if (!mkdtemp(base)) return 1;
  RUN(renamed);
  RUN(passed_on);
  RUN(by_descriptor);
  RUN(removed);
  rmdir(base);
  DONE();
}
