// Run with the image, control and candidate runtime APEX libc.
#include <dlfcn.h>
#include <elf.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/sysinfo.h>
#include <sys/wait.h>
#include <unistd.h>
#include <unwind.h>

#include "check.h"

static const char file[] = "/system/etc/permissions/platform.xml";
static __thread int tls = 7;

static void* worker(void* arg) {
  tls = 8;
  return realpath(file, NULL);
}

static void startup(void) {
  // Verify that the loaded ELF has the intended library's program headers.
  Dl_info info;
  CHECK(dladdr((void*)realpath, &info));
  const Elf64_Ehdr* eh = info.dli_fbase;
  int fd = open("/apex/com.android.runtime/lib64/bionic/libc.so", O_RDONLY);
  CHECK(fd >= 0);
  Elf64_Phdr headers[64];
  CHECK(eh->e_phnum > 0 && eh->e_phnum <= 64);
  size_t size = sizeof(*headers) * eh->e_phnum;
  CHECK(pread(fd, headers, size, eh->e_phoff) == size);
  CHECK(!memcmp(headers, (const char*)eh + eh->e_phoff, size));
  CHECK(close(fd) == 0);
  pthread_t thread;
  void* result;
  CHECK(!pthread_create(&thread, NULL, worker, NULL));
  CHECK(!pthread_join(thread, &result));
  CHECK(tls == 7 && result && !strcmp(result, file));
  free(result);
}

static _Unwind_Reason_Code frame(struct _Unwind_Context* context, void* count) {
  (*(int*)count)++;
  return _URC_NO_REASON;
}

static void unwind_and_fork(void) {
  void* lib = dlopen("libc.so", RTLD_NOW);
  CHECK(lib);
  __typeof__(&_Unwind_Backtrace) trace = dlsym(lib, "_Unwind_Backtrace");
  CHECK(trace);
  int frames = 0;
  trace(frame, &frames);
  CHECK(frames >= 2);
  CHECK(dlclose(lib) == 0);
  pid_t child = fork();
  CHECK(child >= 0);
  if (!child) {
    char* name = realpath(file, NULL);
    int ok = name && !strcmp(name, file) && tls == 7;
    free(name);
    _exit(ok ? 0 : 1);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
}

static long query(const char* path) {
  return syscall(0x48430000, 12, 1, &path, sizeof(path));
}

static void canonical(void) {
  char buf[PATH_MAX];
  CHECK(query(file) == 0);
  CHECK(realpath(file, buf) == buf && !strcmp(buf, file));
  CHECK(query("/system/etc/../etc") == -1);
  CHECK(realpath("/system/etc/../etc", buf) && !strcmp(buf, "/system/etc"));
  CHECK(realpath("/system/build.prop/child", buf) == NULL && errno == ENOTDIR);
  CHECK(realpath("/system/no-such-aim-entry", buf) == NULL && errno == ENOENT);
  char long_path[PATH_MAX + 1];
  memset(long_path, '/', PATH_MAX);
  long_path[PATH_MAX] = 0;
  CHECK(!realpath(long_path, buf) && errno == ENAMETOOLONG);
  const char* link = "/data/local/tmp/link";
  CHECK(symlink(file, link) == 0 && query(link) == -1);
  CHECK(realpath(link, buf) && !strcmp(buf, file));
  CHECK(unlink(link) == 0 && symlink(link, link) == 0);
  CHECK(!realpath(link, buf) && errno == ELOOP);
}

static long possible(void) {
  return syscall(0x48430000, 13, 1, 0UL, 0UL);
}

static long online(void) {
  return syscall(0x48430000, 13, 2, 0UL, 0UL);
}

static void topology(void) {
  CHECK(syscall(0x48430000, 13, 0, 0UL, 0UL) >= 2);
  long n = possible();
  CHECK(n > 0 && get_nprocs_conf() == n && sysconf(_SC_NPROCESSORS_CONF) == n);
  CHECK(syscall(0x48430000, 13, 1, 0UL, 8UL) == -1 && errno == EINVAL);
  long active = online();
  CHECK(active > 0 && get_nprocs() == active && sysconf(_SC_NPROCESSORS_ONLN) == active);
  CHECK(syscall(0x48430000, 13, 2, 0UL, 8UL) == -1 && errno == EINVAL);
  CHECK(syscall(0x48430000, 13, 3, 0UL, 0UL) == -1 && errno == ENOSYS);
}

static void redirected(void) {
  CHECK(possible() == -1 && errno == ENOSYS);
  CHECK(get_nprocs_conf() == 5 && sysconf(_SC_NPROCESSORS_CONF) == 5);
  CHECK(online() == -1 && errno == ENOSYS);
  CHECK(get_nprocs() == 3 && sysconf(_SC_NPROCESSORS_ONLN) == 3);
}

static void exhausted(void) {
  struct rlimit limit;
  CHECK(getrlimit(RLIMIT_NOFILE, &limit) == 0);
  limit.rlim_cur = 32;
  CHECK(setrlimit(RLIMIT_NOFILE, &limit) == 0);
  int fds[32], n = 0;
  while (n < 32 && (fds[n] = open(file, O_RDONLY)) >= 0) n++;
  CHECK(n < 32 && errno == EMFILE && query(file) == -1);
  CHECK(!realpath(file, NULL) && errno == EMFILE);
  CHECK(possible() == -1);
  CHECK(get_nprocs_conf() == 1 && errno == EMFILE);
  CHECK(online() == -1);
  CHECK(get_nprocs() == 1 && errno == EMFILE);
  while (n) close(fds[--n]);
}

int main(int argc, char** argv) {
  if (argc == 2 && !strcmp(argv[1], "redirected")) {
    RUN(redirected);
    DONE();
  }
  RUN(startup);
  RUN(topology);
  RUN(canonical);
  RUN(unwind_and_fork);
  RUN(exhausted);
  DONE();
}
