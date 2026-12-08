/* A dynamically linked NDK fixture that uses Linux syscalls through Bionic. */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHECK(test, msg)                                                                       \
    do {                                                                                       \
        if (!(test)) {                                                                         \
            dprintf(2, "%s (line %d, errno %d)\n", msg, __LINE__, errno);                      \
            _exit(2);                                                                          \
        }                                                                                      \
    } while (0)
struct row {
    unsigned flags, type, state;
    unsigned long long inode;
};
static char *table(const char *path) {
    FILE *f = fopen(path, "rb");
    if (!f)
        return NULL;
    char *p = calloc(1, 32769);
    CHECK(p, "table allocation");
    size_t n = fread(p, 1, 32768, f);
    CHECK(!ferror(f) && n < 32768, "table read");
    fclose(f);
    p[n] = 0;
    return p;
}
static unsigned rows(const char *path, const char *name, struct row *first) {
    char *data = table(path);
    CHECK(data, "open live proc table");
    CHECK(strncmp(data, "Num       RefCount Protocol Flags    Type St Inode Path\n", 56) == 0,
          "Linux unix table header");
    char *rest = data, *line = NULL;
    unsigned count = 0;
    while ((line = strsep(&rest, "\n"))) {
        unsigned refs, proto;
        int pos = 0;
        struct row row;
        unsigned long long num;
        if (sscanf(line, "%llx: %x %x %x %x %x %llu %n", &num, &refs, &proto, &row.flags,
                   &row.type, &row.state, &row.inode, &pos) == 7 &&
            pos > 0 && strcmp(line + pos, name) == 0) {
            CHECK(num == 0 && proto == 0, "kernel address mask and AF_UNIX protocol");
            if (count == 0 && first)
                *first = row;
            count++;
        }
    }
    free(data);
    return count;
}
static int bound(int type, const char *name, size_t n) {
    int fd = socket(AF_UNIX, type, 0);
    CHECK(fd >= 0, "socket()");
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    CHECK(n + 1 <= sizeof(addr.sun_path), "name length");
    memcpy(addr.sun_path + 1, name, n);
    CHECK(bind(fd, (struct sockaddr *)&addr, offsetof(struct sockaddr_un, sun_path) + 1 + n) ==
              0,
          "bind abstract");
    return fd;
}
static unsigned long long inode(int fd) {
    struct stat st;
    CHECK(fstat(fd, &st) == 0, "guest fstat");
    return st.st_ino;
}
static void byte(int writing, int fd) {
    char b = '!';
    CHECK((writing ? write(fd, &b, 1) : read(fd, &b, 1)) == 1, "synchronize fixture");
}
static void own(void) {
    const char key[] = "unit_%sock";
    int s = bound(SOCK_STREAM, key, strlen(key));
    struct row r;
    CHECK(rows("/proc/net/unix", "@unit_%sock", &r) == 1, "one newly bound row");
    CHECK(r.flags == 0 && r.type == 1 && r.state == 1 && r.inode == inode(s),
          "idle stream type/state/inode match fstat");
    int alias = dup(s);
    CHECK(alias >= 0, "duplicate ownership");
    CHECK(rows("/proc/net/unix", "@unit_%sock", &r) == 1 && r.inode == inode(alias),
          "two live aliases share one proc row");
    CHECK(close(s) == 0, "close original");
    s = alias;
    CHECK(listen(s, 4) == 0, "listen");
    CHECK(rows("/proc/self/net/unix", "@unit_%sock", &r) == 1 && r.flags == 0x10000 &&
              r.inode == inode(s),
          "listener and duplicate dedup");
    CHECK(fcntl(s, F_SETFL, O_NONBLOCK) == 0, "nonblocking");
    int accepted = accept(s, NULL, NULL);
    CHECK(accepted < 0 && errno == EAGAIN,
          "inventory did not consume or queue an Android connection");
    int c = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(c >= 0, "client");
    struct sockaddr_un a = {.sun_family = AF_UNIX};
    memcpy(a.sun_path + 1, key, strlen(key));
    CHECK(connect(c, (struct sockaddr *)&a,
                  offsetof(struct sockaddr_un, sun_path) + 1 + strlen(key)) == 0,
          "real client connect");
    accepted = accept(s, NULL, NULL);
    CHECK(accepted >= 0, "accept own client");
    CHECK(rows("/proc/net/unix", "@unit_%sock", NULL) == 2,
          "connected accepted socket and listener are distinct");
    close(s);
    CHECK(rows("/proc/net/unix", "@unit_%sock", &r) == 1 && r.state == 3 && r.flags == 0 &&
              r.inode == inode(accepted),
          "accepted descriptor after listener closes");
    close(c);
    close(accepted);
    CHECK(rows("/proc/net/unix", "@unit_%sock", NULL) == 0, "last close removes rows");
    const char odd[] = {'p', 'c', 0, '/', (char)0xff, '!'};
    int dg = bound(SOCK_DGRAM, odd, sizeof(odd));
    CHECK(rows("/proc/net/unix", "@pc@/\xff!", &r) == 1 && r.type == 2 && r.flags == 0 &&
              r.inode == inode(dg),
          "binary Linux abstract name and datagram");
    close(dg);
    char long_name[106], expected[108];
    memset(long_name, '!', sizeof(long_name));
    expected[0] = '@';
    memcpy(expected + 1, long_name, sizeof(long_name));
    expected[107] = '\0';
    int seq = bound(SOCK_SEQPACKET, long_name, sizeof(long_name));
    CHECK(listen(seq, 2) == 0, "seqpacket listen");
    CHECK(rows("/proc/net/unix", expected, &r) == 1 && r.type == 5 && r.flags == 0x10000,
          "hashed host basename has exact logical name and seqpacket type");
    close(seq);
}
static void existing_inet_tables(void) {
    for (int i = 0; i < 2; ++i) {
        int fd = socket(AF_INET, i ? SOCK_DGRAM : SOCK_STREAM, 0);
        CHECK(fd >= 0, "IPv4 socket");
        struct sockaddr_in local = {.sin_family = AF_INET,
                                    .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
        CHECK(bind(fd, (struct sockaddr *)&local, sizeof(local)) == 0, "bind loopback");
        if (!i)
            CHECK(listen(fd, 2) == 0, "listen loopback");
        socklen_t len = sizeof(local);
        CHECK(getsockname(fd, (struct sockaddr *)&local, &len) == 0, "loopback address");
        char token[32];
        snprintf(token, sizeof(token), "0100007F:%04X", ntohs(local.sin_port));
        char *data = table(i ? "/proc/net/udp" : "/proc/net/tcp");
        CHECK(data && strstr(data, token), "existing IPv4 proc table");
        free(data);
        close(fd);
    }
}
static void child_ownership(void) {
    int ready[2], ack[2];
    CHECK(pipe(ready) == 0 && pipe(ack) == 0, "pipes");
    pid_t pid = fork();
    CHECK(pid >= 0, "fork");
    const char *name = "child_owned";
    if (pid == 0) {
        close(ready[0]);
        close(ack[1]);
        int server = bound(SOCK_STREAM, name, strlen(name));
        CHECK(listen(server, 3) == 0, "child listen");
        unsigned long long id = inode(server);
        CHECK(write(ready[1], &id, sizeof(id)) == sizeof(id), "report genuine watched inode");
        byte(0, ack[0]);
        close(server);
        byte(1, ready[1]);
        byte(0, ack[0]);
        _exit(0);
    }
    close(ready[1]);
    close(ack[0]);
    unsigned long long id = 0;
    CHECK(read(ready[0], &id, sizeof(id)) == sizeof(id), "child ready");
    struct row r;
    CHECK(rows("/proc/net/unix", "@child_owned", &r) == 1 && r.flags == 0x10000 &&
              r.type == 1 && r.inode == id,
          "separate live child PID discovery");
    printf("Cross-process row @child_owned: flags=%08x type=%04x state=%02x inode=%llu, "
           "independently returned by child fstat=%llu.\n",
           r.flags, r.type, r.state, r.inode, id);
    byte(1, ack[1]);
    byte(0, ready[0]);
    CHECK(rows("/proc/net/unix", "@child_owned", NULL) == 0,
          "closed child leaves no stale entry");
    byte(1, ack[1]);
    close(ack[1]);
    close(ready[0]);
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "child clean exit");
}
int main(void) {
    struct stat s;
    CHECK(stat("/proc/net/unix", &s) == 0 && S_ISREG(s.st_mode), "regular net/unix proc node");
    own();
    existing_inet_tables();
    child_ownership();
    puts("PASS");
    return 0;
}
