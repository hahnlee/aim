// Send through the image's liblog. Batch runs inherit the private logdw at fd 3.
#include <assert.h>
#include <dlfcn.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static uint64_t cpu_ns(void) {
  struct timespec t;
  assert(clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t) == 0);
  return t.tv_sec * 1000000000ULL + t.tv_nsec;
}

struct record {
  struct ucred cred;
  uint32_t len;
  char packet[4080]; // packed android_log_header_t + LOGGER_ENTRY_MAX_PAYLOAD, rounded up
};

int main(int argc, char** argv) {
  assert(argc == 2);
  void* lib = dlopen("liblog.so", RTLD_NOW);
  assert(lib);
  int (*emit)(int, const char*, const char*) = dlsym(lib, "__android_log_write");
  assert(emit);
  int burst = strcmp(argv[1], "burst") == 0;
  // Discard linker diagnostics and the warmup before the measured batch.
  if (!burst) {
    assert(emit(6, "AIM", "warmup") > 0);
    char buf[4080];
    while (recv(3, buf, sizeof buf, MSG_DONTWAIT) >= 0) {}
    assert(errno == EAGAIN);
  }
  for (int i = 0; i < (burst ? 30000 : 512); ++i) {
    char text[112];
    snprintf(text, sizeof text, "%0111d", i);
    assert(emit(6, "AIM", text) > 0);
  }
  uint64_t elapsed = 0;
  if (strcmp(argv[1], "guest") == 0) {
    static struct record ring[512];
    memset(ring, 1, sizeof ring);
    union {
      struct cmsghdr h;
      char b[CMSG_SPACE(sizeof(struct ucred))];
    } ctl;
    uint64_t start = cpu_ns();
    for (int i = 0; i < 512; ++i) {
      struct iovec v = {ring[i].packet, sizeof ring[i].packet};
      struct msghdr m = {.msg_iov = &v, .msg_iovlen = 1, .msg_control = &ctl, .msg_controllen = sizeof ctl};
      ssize_t n = recvmsg(3, &m, MSG_DONTWAIT);
      assert(n > 0 && !(m.msg_flags & (MSG_TRUNC | MSG_CTRUNC)));
      struct cmsghdr* c = CMSG_FIRSTHDR(&m);
      assert(c && c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS);
      assert(c->cmsg_len == CMSG_LEN(sizeof(struct ucred)));
      memcpy(&ring[i].cred, CMSG_DATA(c), sizeof ring[i].cred);
      ring[i].len = n;
    }
    elapsed = cpu_ns() - start;
    FILE* f = fopen("/data/local/tmp/records", "wb");
    assert(f && fwrite(ring, sizeof ring, 1, f) == 1 && fclose(f) == 0);
  }
  printf("batch %d %u %u %llu\n", getpid(), geteuid(), getegid(), (unsigned long long)elapsed);
}
