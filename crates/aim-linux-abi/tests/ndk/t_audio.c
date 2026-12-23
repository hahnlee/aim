// Audio host-call v1, as the audio HAL opens its rings. No input starts:
// opening must not ask for microphone access. The selected device rate
// can be 16/24 kHz on a Bluetooth headset (#439).
#include <stdint.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "check.h"

struct device {
  uint32_t present, sample_rate, channels, buffer_frames, latency_frames, reserved;
  char name[64];
};
struct devices {
  struct device output, input;
};
struct audio_open {
  uint32_t direction, format, sample_rate, channels;
  int32_t fd;
  uint32_t reserved;
  uint64_t length, stream;
};

_Static_assert(sizeof(struct devices) == 176, "audio Devices ABI");
_Static_assert(sizeof(struct audio_open) == 40, "audio Open ABI");

static void input_open(void) {
  struct devices devices = {0};
  CHECK(syscall(0x48430000, 7, 1, &devices, sizeof devices) == 0);
  printf("input present %u, rate %u Hz, channels %u\n", devices.input.present,
         devices.input.sample_rate, devices.input.channels);
  int fd = memfd_create("audio-input", MFD_CLOEXEC);
  CHECK(fd >= 0);
  for (unsigned format = 1; format <= 2; format++) {
    for (unsigned channels = 1; channels <= 2; channels++) {
      uint32_t header[] = {1024, channels * (format == 1 ? 2 : 4)};
      uint64_t length = 256 + header[0] * header[1];
      CHECK(ftruncate(fd, length) == 0);
      CHECK(pwrite(fd, header, sizeof header, 0) == sizeof header);
      struct audio_open args = {
          .direction = 1, .format = format,
          .sample_rate = devices.input.present ? devices.input.sample_rate : 48000,
          .channels = channels, .fd = fd, .length = length};
      long result = syscall(0x48430000, 7, 2, &args, sizeof args);
      if (!devices.input.present) {
        CHECK(result == -1 && errno == ENODEV);
        continue;
      }
      CHECK(result == 0 && args.stream != 0);
      CHECK(syscall(0x48430000, 7, 5, &args.stream, sizeof args.stream) == 0);
      CHECK(syscall(0x48430000, 7, 5, &args.stream, sizeof args.stream) == -1 &&
            errno == EINVAL);
      args.sample_rate++;
      CHECK(syscall(0x48430000, 7, 2, &args, sizeof args) == -1 && errno == EINVAL);
    }
  }
  CHECK(close(fd) == 0);
}

// The ring is shared with the host's CoreAudio process, which consumes it
// (or the null sink does). It holds silence.
static void output_consumes_the_ring(void) {
  enum { FRAMES = 4800, FRAME_BYTES = 4 };
  uint64_t length = 256 + FRAMES * FRAME_BYTES;
  int fd = memfd_create("audio-output", MFD_CLOEXEC);
  CHECK(fd >= 0 && ftruncate(fd, length) == 0);
  uint32_t* header = mmap(NULL, length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  CHECK(header != MAP_FAILED);
  header[0] = FRAMES;
  header[1] = FRAME_BYTES;
  _Atomic uint64_t* position = (_Atomic uint64_t*)(header + 2);  // write, read
  position[0] = FRAMES;
  struct audio_open args = {.direction = 0, .format = 1, .sample_rate = 48000,
                            .channels = 2, .fd = fd, .length = length};
  CHECK(syscall(0x48430000, 7, 2, &args, sizeof args) == 0 && args.stream != 0);
  CHECK(syscall(0x48430000, 7, 3, &args.stream, sizeof args.stream) == 0);
  for (int i = 0; i < 500 && position[1] < FRAMES; i++) usleep(10000);
  CHECK(position[1] == FRAMES);
  CHECK(syscall(0x48430000, 7, 5, &args.stream, sizeof args.stream) == 0);
  CHECK(munmap(header, length) == 0 && close(fd) == 0);
}

int main(void) {
  RUN(input_open);
  RUN(output_consumes_the_ring);
  DONE();
}
