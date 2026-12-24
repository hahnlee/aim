// ip(7) and ipv6(7) multicast: membership by each of its options, the
// interface, TTL and loopback of sends, and IPv4 groups on an IPv6 socket,
// as java.net.MulticastSocket joins them.
#include <arpa/inet.h>
#include <net/if.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>

#include "check.h"

#define GROUP "239.77.1.2"
#define GROUP6 "ff02::7:12"

static unsigned lo;

static int get(int s, int level, int option) {
  int v = 0;
  socklen_t l = sizeof v;
  return getsockopt(s, level, option, &v, &l) ? -errno : v;
}

static int set(int s, int level, int option, int v) {
  return setsockopt(s, level, option, &v, sizeof v) ? errno : 0;
}

static struct group_req request(const char* group, unsigned index) {
  struct group_req r = {.gr_interface = index};
  struct sockaddr_in* v4 = (struct sockaddr_in*)&r.gr_group;
  struct sockaddr_in6* v6 = (struct sockaddr_in6*)&r.gr_group;
  if (inet_pton(AF_INET, group, &v4->sin_addr) == 1)
    v4->sin_family = AF_INET;
  else if (inet_pton(AF_INET6, group, &v6->sin6_addr) == 1)
    v6->sin6_family = AF_INET6;
  return r;
}

// A UDP socket bound to a port of the wildcard address.
static int udp(int family, in_port_t* port) {
  struct sockaddr_in6 a = {.sin6_family = family};
  int s = socket(family, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  socklen_t l = family == AF_INET ? sizeof(struct sockaddr_in) : sizeof a;
  if (s < 0 || bind(s, (struct sockaddr*)&a, l) || getsockname(s, (struct sockaddr*)&a, &l)) return -1;
  *port = a.sin6_port;
  return s;
}

// Whether `s` gets what is sent to `group` on the loopback.
static int receives(int s, const char* group, in_port_t port) {
  struct group_req r = request(group, 0);
  int family = r.gr_group.ss_family;
  ((struct sockaddr_in*)&r.gr_group)->sin_port = port;
  int w = socket(family, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  struct ip_mreqn device = {.imr_ifindex = lo};
  int bad = family == AF_INET
                ? setsockopt(w, IPPROTO_IP, IP_MULTICAST_IF, &device, sizeof device)
                : set(w, IPPROTO_IPV6, IPV6_MULTICAST_IF, lo);
  socklen_t l = family == AF_INET ? sizeof(struct sockaddr_in) : sizeof(struct sockaddr_in6);
  if (bad || sendto(w, "m", 1, 0, (struct sockaddr*)&r.gr_group, l) != 1) return -errno;
  close(w);
  struct pollfd p = {s, POLLIN, 0};
  char c;
  return poll(&p, 1, 300) == 1 && recv(s, &c, 1, 0) == 1;
}

// macOS denies IPv6 multicast, on the loopback too, until the user allows
// AIM on the local network (docs/host-privacy.md).
static int denied;

#define RECEIVES(s, group, port, expected)               \
  do {                                                   \
    if (denied && strchr(group, ':'))                    \
      printf("skip %s: local network denied\n", group);  \
    else                                                 \
      CHECK(receives(s, group, port) == (expected));     \
  } while (0)

static void membership(int family, const char* group) {
  int level = strchr(group, ':') ? IPPROTO_IPV6 : IPPROTO_IP;
  in_port_t port;
  int s = udp(family, &port);
  CHECK(s >= 0);
  struct group_req r = request(group, lo);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, &r, sizeof r) == 0);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, &r, sizeof r) == -1 && errno == EADDRINUSE);
  RECEIVES(s, group, port, 1);
  CHECK(setsockopt(s, level, MCAST_LEAVE_GROUP, &r, sizeof r) == 0);
  CHECK(setsockopt(s, level, MCAST_LEAVE_GROUP, &r, sizeof r) == -1 && errno == EADDRNOTAVAIL);
  RECEIVES(s, group, port, 0);
  r = request(group, 99);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, &r, sizeof r) == -1 && errno == ENODEV);
  r = request(level == IPPROTO_IP ? "10.0.0.1" : "fe80::1", lo);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, &r, sizeof r) == -1 && errno == EINVAL);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, &r, 8) == -1 && errno == EINVAL);
  CHECK(setsockopt(s, level, MCAST_JOIN_GROUP, (void*)8, sizeof r) == -1 && errno == EFAULT);
  close(s);
}

static void ipv4(void) { membership(AF_INET, GROUP); }
static void ipv6(void) { membership(AF_INET6, GROUP6); }
static void ipv4_on_ipv6(void) { membership(AF_INET6, GROUP); }

// IP_ADD_MEMBERSHIP names the interface by address or index, and
// IPV6_JOIN_GROUP by index.
static void older_options(void) {
  int families[] = {AF_INET, AF_INET6};
  for (int i = 0; i < 2; i++) {
    in_port_t port;
    int s = udp(families[i], &port);
    CHECK(s >= 0);
    struct ip_mreq by_address = {.imr_interface.s_addr = htonl(INADDR_LOOPBACK)};
    inet_pton(AF_INET, GROUP, &by_address.imr_multiaddr);
    CHECK(setsockopt(s, IPPROTO_IP, IP_ADD_MEMBERSHIP, &by_address, sizeof by_address) == 0);
    RECEIVES(s, GROUP, port, 1);
    CHECK(setsockopt(s, IPPROTO_IP, IP_DROP_MEMBERSHIP, &by_address, sizeof by_address) == 0);
    struct ip_mreqn by_index = {.imr_multiaddr = by_address.imr_multiaddr, .imr_ifindex = lo};
    CHECK(setsockopt(s, IPPROTO_IP, IP_ADD_MEMBERSHIP, &by_index, sizeof by_index) == 0);
    RECEIVES(s, GROUP, port, 1);
    by_address.imr_interface.s_addr = inet_addr("192.0.2.1");
    CHECK(setsockopt(s, IPPROTO_IP, IP_ADD_MEMBERSHIP, &by_address, sizeof by_address) == -1 &&
          errno == ENODEV);
    close(s);
  }
  in_port_t port;
  int s = udp(AF_INET6, &port);
  struct ipv6_mreq r = {.ipv6mr_interface = lo};
  inet_pton(AF_INET6, GROUP6, &r.ipv6mr_multiaddr);
  CHECK(setsockopt(s, IPPROTO_IPV6, IPV6_JOIN_GROUP, &r, sizeof r) == 0);
  RECEIVES(s, GROUP6, port, 1);
  CHECK(setsockopt(s, IPPROTO_IPV6, IPV6_LEAVE_GROUP, &r, sizeof r) == 0);
  close(s);
  s = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  struct ip_mreqn m = {.imr_multiaddr.s_addr = inet_addr(GROUP), .imr_ifindex = lo};
  CHECK(setsockopt(s, IPPROTO_IP, IP_ADD_MEMBERSHIP, &m, sizeof m) == -1 && errno == EPROTO);
  close(s);
}

static void sends(void) {
  int families[] = {AF_INET, AF_INET6};
  for (int i = 0; i < 2; i++) {
    int s = socket(families[i], SOCK_DGRAM | SOCK_CLOEXEC, 0);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_TTL) == 1);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_LOOP) == 1);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_IF) == 0);
    unsigned char ttl = 4;
    CHECK(setsockopt(s, IPPROTO_IP, IP_MULTICAST_TTL, &ttl, 1) == 0);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_TTL) == 4);
    CHECK(set(s, IPPROTO_IP, IP_MULTICAST_TTL, 256) == EINVAL);
    CHECK(set(s, IPPROTO_IP, IP_MULTICAST_LOOP, 0) == 0);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_LOOP) == 0);
    CHECK(set(s, IPPROTO_IP, IP_MULTICAST_IF, htonl(INADDR_LOOPBACK)) == 0);
    CHECK(get(s, IPPROTO_IP, IP_MULTICAST_IF) == (int)htonl(INADDR_LOOPBACK));
    CHECK(set(s, IPPROTO_IP, IP_MULTICAST_IF, inet_addr("192.0.2.1")) == EADDRNOTAVAIL);
    CHECK(set(s, IPPROTO_IP, IP_MULTICAST_IF, 0) == 0);
    // Darwin cannot clear an IPv6 socket's, which gets the default one.
    if (families[i] == AF_INET) CHECK(get(s, IPPROTO_IP, IP_MULTICAST_IF) == 0);
    close(s);
  }
  int s = socket(AF_INET6, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  CHECK(set(s, IPPROTO_IPV6, IPV6_MULTICAST_IF, lo) == 0);
  CHECK(get(s, IPPROTO_IPV6, IPV6_MULTICAST_IF) == (int)lo);
  CHECK(set(s, IPPROTO_IPV6, IPV6_MULTICAST_IF, 99) == ENODEV);
  CHECK(set(s, IPPROTO_IPV6, IPV6_MULTICAST_HOPS, 9) == 0);
  CHECK(get(s, IPPROTO_IPV6, IPV6_MULTICAST_HOPS) == 9);
  CHECK(set(s, IPPROTO_IPV6, IPV6_MULTICAST_LOOP, 2) == EINVAL);
  close(s);
}

// Socket.setTrafficClass sets both on an IPv6 socket.
static void traffic_class(void) {
  int s = socket(AF_INET6, SOCK_STREAM | SOCK_CLOEXEC, 0);
  CHECK(set(s, IPPROTO_IP, IP_TOS, 0x10) == 0);
  CHECK(get(s, IPPROTO_IP, IP_TOS) == 0x10);
  CHECK(set(s, IPPROTO_IPV6, IPV6_TCLASS, 0x20) == 0);
  CHECK(get(s, IPPROTO_IPV6, IPV6_TCLASS) == 0x20);
  CHECK(set(s, IPPROTO_IP, IP_TTL, 33) == 0);
  CHECK(get(s, IPPROTO_IP, IP_TTL) == 33);
  close(s);
}

int main(void) {
  lo = if_nametoindex("lo");
  in_port_t port;
  int s = udp(AF_INET6, &port);
  // The grant reaches a new build of linux-run after its first attempt.
  for (int i = 0; i < 6; i++) {
    denied = receives(s, GROUP6, port) == -EHOSTUNREACH;
    if (!denied) break;
    usleep(500000);
  }
  close(s);
  RUN(ipv4);
  RUN(ipv6);
  RUN(ipv4_on_ipv6);
  RUN(older_options);
  RUN(sends);
  RUN(traffic_class);
  DONE();
}
