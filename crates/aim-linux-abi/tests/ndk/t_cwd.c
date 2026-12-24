// The working directory is a directory, not a path: it follows a rename,
// goes with a removal, and passes to children and programs. And the paths of
// deleted open files.
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <sys/mman.h>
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

static int same(const struct stat *a, const struct stat *b) {
  return a->st_dev == b->st_dev && a->st_ino == b->st_ino && a->st_uid == b->st_uid &&
         a->st_gid == b->st_gid && a->st_mode == b->st_mode;
}

// Through its links in /proc, a directory is itself, its owner's.
static void by_link(void) {
  const char *links[][2] = {{"/proc/self/cwd", "."}, {"/proc/self/root", "/"}};
  CHECK(chown(".", 1234, 5678) == 0);
  for (int i = 0; i < 2; i++) {
    struct stat direct, linked, opened;
    CHECK(stat(links[i][1], &direct) == 0 && stat(links[i][0], &linked) == 0);
    CHECK(same(&direct, &linked));
    int fd = open(links[i][0], O_RDONLY | O_DIRECTORY);
    CHECK(fd >= 0 && fstat(fd, &opened) == 0 && same(&direct, &opened));
    close(fd);
    CHECK(open(links[i][0], O_RDONLY | O_NOFOLLOW) == -1 && errno == ELOOP);
    char slashed[32];
    snprintf(slashed, sizeof slashed, "%s/", links[i][0]);
    fd = open(slashed, O_RDONLY | O_NOFOLLOW);
    CHECK(fd >= 0 && fstat(fd, &opened) == 0 && same(&direct, &opened));
    close(fd);
    CHECK(lstat(slashed, &linked) == 0 && same(&direct, &linked));
  }
  CHECK(chown(".", 0, 0) == 0);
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
    CHECK(rename(path("a"), path("c")) == 0);
    snprintf(here, sizeof here, "/proc/%d/cwd", pid);
    memset(link_, 0, sizeof link_);
    CHECK(readlink(here, link_, sizeof link_ - 1) > 0 && !strcmp(link_, path("c")));
    CHECK(write(go[1], "gg", 2) == 2);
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

// Whether descriptor `fd`'s link says `want`, with " (deleted)" if `gone_`.
static int linked(int fd, const char *want, int gone_) {
  char name[32], all[256];
  snprintf(name, sizeof name, "/proc/self/fd/%d", fd);
  snprintf(all, sizeof all, "%s%s", want, gone_ ? " (deleted)" : "");
  memset(link_, 0, sizeof link_);
  return readlink(name, link_, sizeof link_ - 1) > 0 && !strcmp(link_, all);
}

static int mapped(const char *want, int gone_) {
  char line[512], all[256];
  int found = 0;
  snprintf(all, sizeof all, " %s%s\n", want, gone_ ? " (deleted)" : "");
  FILE *maps = fopen("/proc/self/maps", "r");
  while (fgets(line, sizeof line, maps)) {
    size_t n = strlen(line), m = strlen(all);
    found |= n > m && !strcmp(line + n - m, all);
  }
  fclose(maps);
  return found;
}

static void deleted_files(void) {
  int fd = open(path("f"), O_CREAT | O_RDWR, 0644);
  CHECK(write(fd, "x", 1) == 1);
  void *map = mmap(0, 1, PROT_READ, MAP_SHARED, fd, 0);
  CHECK(map != MAP_FAILED && linked(fd, path("f"), 0) && mapped(path("f"), 0));
  CHECK(link(path("f"), path("g")) == 0 && unlink(path("f")) == 0);
  // Linux would show the first name as deleted: the file still has one here.
  CHECK(linked(fd, path("g"), 0));
  CHECK(unlink(path("g")) == 0);
  CHECK(linked(fd, path("g"), 1) && mapped(path("g"), 1));
  CHECK(munmap(map, 1) == 0 && close(fd) == 0);

  int dir = open(path("d"), O_RDONLY);
  CHECK(dir == -1 && mkdir(path("d"), 0755) == 0);
  dir = open(path("d"), O_RDONLY);
  CHECK(linked(dir, path("d"), 0));
  CHECK(rmdir(path("d")) == 0 && linked(dir, path("d"), 1));
  CHECK(mkdir(path("d"), 0755) == 0 && linked(dir, path("d"), 1));
  CHECK(rmdir(path("d")) == 0 && close(dir) == 0);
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
  RUN(by_link);
  RUN(passed_on);
  RUN(by_descriptor);
  RUN(removed);
  RUN(deleted_files);
  rmdir(base);
  DONE();
}
