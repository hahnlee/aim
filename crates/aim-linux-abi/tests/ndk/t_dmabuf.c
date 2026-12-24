// A dma-buf of the system heap as libdmabufheap makes it and libdmabufinfo
// accounts for it.
#include <dirent.h>
#include <fcntl.h>
#include <inttypes.h>
#include <linux/dma-buf.h>
#include <linux/dma-heap.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#include "check.h"

#define PAGE 16384

static int allocate(size_t size) {
  int heap = open("/dev/dma_heap/system", O_RDONLY | O_CLOEXEC);
  if (heap < 0) return -1;
  struct dma_heap_allocation_data data = {.len = size, .fd_flags = O_RDWR | O_CLOEXEC};
  int r = ioctl(heap, DMA_HEAP_IOCTL_ALLOC, &data);
  close(heap);
  return r < 0 ? -1 : (int)data.fd;
}

static void has_no_read_or_write(void) {
  int fds[] = {allocate(PAGE), open("/dev/dma_heap/system", O_RDWR)};
  for (int i = 0; i < 2; i++) {
    int fd = fds[i];
    CHECK(fd >= 0);
    char buf[8] = {0};
    struct iovec iov[] = {{buf, 4}, {buf + 4, 4}};
    CHECK(read(fd, buf, sizeof buf) == -1 && errno == EINVAL);
    CHECK(write(fd, buf, sizeof buf) == -1 && errno == EINVAL);
    CHECK(readv(fd, iov, 2) == -1 && errno == EINVAL);
    CHECK(writev(fd, iov, 2) == -1 && errno == EINVAL);
    CHECK(pread(fd, buf, sizeof buf, 0) == -1 && errno == ESPIPE);
    CHECK(pwrite(fd, buf, sizeof buf, 0) == -1 && errno == ESPIPE);
    close(fd);
  }
}

struct info {
  uint64_t size, count, ino;
  char exporter[32], name[32];
};

static int read_info(pid_t pid, int fd, struct info* info) {
  char path[64], line[128];
  snprintf(path, sizeof path, "/proc/%d/fdinfo/%d", pid, fd);
  FILE* f = fopen(path, "re");
  if (!f) return -1;
  memset(info, 0, sizeof *info);
  int fields = 0;
  while (fgets(line, sizeof line, f)) {
    fields += sscanf(line, "size:\t%" SCNu64, &info->size) == 1;
    fields += sscanf(line, "count:\t%" SCNu64, &info->count) == 1;
    fields += sscanf(line, "ino:\t%" SCNu64, &info->ino) == 1;
    fields += sscanf(line, "exp_name:\t%31s", info->exporter) == 1;
    fields += sscanf(line, "name:\t%31s", info->name) == 1;
  }
  fclose(f);
  return fields;
}

static void fdinfo(void) {
  int fd = allocate(3 * PAGE - 1);
  struct stat st;
  struct info info;
  CHECK(fd >= 0 && fstat(fd, &st) == 0);
  CHECK(read_info(getpid(), fd, &info) == 4);
  CHECK(info.size == 3 * PAGE && info.count == 1 && info.ino == st.st_ino);
  CHECK(!strcmp(info.exporter, "system"));
  CHECK(ioctl(fd, DMA_BUF_SET_NAME_B, "frame") == 0);
  int other = dup(fd);
  CHECK(read_info(getpid(), other, &info) == 5 && info.count == 2 && !strcmp(info.name, "frame"));
  close(other);
  // As dmabuf_dump reads another process's.
  pid_t parent = getpid();
  FORK_OR_SKIP(child);
  if (child == 0) {
    close(fd);
    int fields = read_info(parent, fd, &info);
    _exit(fields == 5 && info.size == 3 * PAGE && info.count == 1 && info.ino == st.st_ino ? 0 : 1);
  }
  int status;
  CHECK(waitpid(child, &status, 0) == child && status == 0);
  close(fd);
}

static void heaps_are_listed(void) {
  DIR* d = opendir("/dev/dma_heap");
  CHECK(d != NULL);
  struct stat st;
  CHECK(stat("/dev/dma_heap/system", &st) == 0 && S_ISCHR(st.st_mode));
  int found = 0;
  for (struct dirent* e; (e = readdir(d)) != NULL;)
    if (!strcmp(e->d_name, "system")) found += e->d_type == DT_CHR && e->d_ino == st.st_ino;
  closedir(d);
  CHECK(found == 1);
}

int main(void) {
  RUN(has_no_read_or_write);
  RUN(fdinfo);
  RUN(heaps_are_listed);
  DONE();
}
