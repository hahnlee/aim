//! Multicast membership and the options of multicast sends (ip(7),
//! ipv6(7)).
//!
//! The host socket holds them, on the host's interface behind the guest's.
//! An IPv6 socket also takes IPv4 groups and options, as a dual-stack one
//! sends and receives IPv4 (`ipv6_setsockopt` passes SOL_IP on), where
//! Darwin takes only IPv6's: a group in its mapped form, and the IPv4
//! interface, TTL and loopback as the IPv6 ones.

use super::options::IPPROTO_IP;
use super::*;
use crate::sys::netif;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const SOL_IPV6: u64 = 41;

const IP_MULTICAST_IF: u64 = 32;
const IP_MULTICAST_TTL: u64 = 33;
const IP_MULTICAST_LOOP: u64 = 34;
const IP_ADD_MEMBERSHIP: u64 = 35;
const IP_DROP_MEMBERSHIP: u64 = 36;
const IPV6_MULTICAST_IF: u64 = 17;
const IPV6_MULTICAST_HOPS: u64 = 18;
const IPV6_MULTICAST_LOOP: u64 = 19;
const IPV6_JOIN_GROUP: u64 = 20;
const IPV6_LEAVE_GROUP: u64 = 21;
const MCAST_JOIN_GROUP: u64 = 42;
const MCAST_LEAVE_GROUP: u64 = 45;

const ENODEV: i64 = 19;
const EPROTO: i64 = 71;
const EADDRNOTAVAIL: i64 = 99;

/// Darwin's, which the libc crate lacks.
const IP_MULTICAST_IFINDEX: i32 = 66;
const HOST_JOIN_GROUP: i32 = 80;
const HOST_LEAVE_GROUP: i32 = 81;

/// What an option sets.
#[derive(Clone, Copy, PartialEq)]
enum Setting {
    Interface,
    Hops,
    Loop,
}

impl Setting {
    fn of(level: u64, opt: u64) -> Option<Setting> {
        Some(match (level, opt) {
            (IPPROTO_IP, IP_MULTICAST_IF) | (SOL_IPV6, IPV6_MULTICAST_IF) => Setting::Interface,
            (IPPROTO_IP, IP_MULTICAST_TTL) | (SOL_IPV6, IPV6_MULTICAST_HOPS) => Setting::Hops,
            (IPPROTO_IP, IP_MULTICAST_LOOP) | (SOL_IPV6, IPV6_MULTICAST_LOOP) => Setting::Loop,
            _ => return None,
        })
    }

    /// The host's (level, option) of it on a socket of family `domain`.
    fn host(self, domain: u32) -> (i32, i32) {
        if domain == L_AF_INET as u32 {
            let option = match self {
                Setting::Interface => IP_MULTICAST_IFINDEX,
                Setting::Hops => libc::IP_MULTICAST_TTL,
                Setting::Loop => libc::IP_MULTICAST_LOOP,
            };
            (libc::IPPROTO_IP, option)
        } else {
            let option = match self {
                Setting::Interface => libc::IPV6_MULTICAST_IF,
                Setting::Hops => libc::IPV6_MULTICAST_HOPS,
                Setting::Loop => libc::IPV6_MULTICAST_LOOP,
            };
            (libc::IPPROTO_IPV6, option)
        }
    }
}

/// The host interface behind the guest's `link`, which is none while the
/// Mac has no network.
fn host_index(link: Option<netif::Link>, missing: i64) -> Result<u32, i64> {
    let link = link.ok_or(-missing)?;
    match netif::host_index_of(&link.name) {
        Ok(0) => Err(-missing),
        Ok(index) => Ok(index),
        Err(error) => Err(-(error as i64)),
    }
}

/// The host interface of a socket that names none.
fn default_index(o: &InetOpts) -> Result<u32, i64> {
    let device = o.device_name();
    let device = if device.is_empty() { "eth0" } else { &device };
    host_index(netif::by_name(device), ENODEV)
}

fn link_of(address: Ipv4Addr) -> Option<netif::Link> {
    netif::links()
        .into_iter()
        .find(|link| link.addrs.iter().any(|a| a.ip == IpAddr::V4(address)))
}

/// A membership a guest asked for: the group and its interface, by index or
/// IPv4 address, neither for the one the group is routed to.
struct Membership {
    group: IpAddr,
    index: u32,
    address: Ipv4Addr,
}

impl Membership {
    fn read(level: u64, opt: u64, val: u64, len: u32) -> Result<Membership, i64> {
        const GROUP_REQ: usize = 136;
        let invalid = -(EINVAL as i64);
        let read = |size: usize| {
            if (len as usize) < size {
                return Err(invalid);
            }
            crate::sys::user_memory::read_exact(val, size).map_err(|error| -(error as i64))
        };
        let word = |b: &[u8], at: usize| u32::from_ne_bytes(b[at..at + 4].try_into().unwrap());
        let v4 = |b: &[u8], at: usize| Ipv4Addr::from(<[u8; 4]>::try_from(&b[at..at + 4]).unwrap());
        let v6 =
            |b: &[u8], at: usize| Ipv6Addr::from(<[u8; 16]>::try_from(&b[at..at + 16]).unwrap());
        let mut address = Ipv4Addr::UNSPECIFIED;
        let (group, index) = match opt {
            // struct group_req: the index, then a sockaddr_storage.
            MCAST_JOIN_GROUP | MCAST_LEAVE_GROUP => {
                let b = read(GROUP_REQ)?;
                let group = match (level, u16::from_ne_bytes([b[8], b[9]])) {
                    (IPPROTO_IP, L_AF_INET) => IpAddr::V4(v4(&b, 12)),
                    (SOL_IPV6, L_AF_INET6) => IpAddr::V6(v6(&b, 16)),
                    (IPPROTO_IP, _) => return Err(invalid),
                    _ => return Err(-EADDRNOTAVAIL),
                };
                (group, word(&b, 0))
            }
            // struct ipv6_mreq.
            IPV6_JOIN_GROUP | IPV6_LEAVE_GROUP if level == SOL_IPV6 => {
                let b = read(20)?;
                (IpAddr::V6(v6(&b, 0)), word(&b, 16))
            }
            // struct ip_mreqn, or the ip_mreq it begins with.
            _ => {
                let b = read(if len >= 12 { 12 } else { 8 })?;
                address = v4(&b, 4);
                let index = if len >= 12 { word(&b, 8) } else { 0 };
                (IpAddr::V4(v4(&b, 0)), index)
            }
        };
        if !group.is_multicast() {
            return Err(invalid);
        }
        Ok(Membership {
            group,
            index,
            address,
        })
    }

    /// Its host interface, 0 for unspecified.
    fn host_index(&self) -> Result<u32, i64> {
        if self.index != 0 {
            host_index(netif::by_index(self.index), ENODEV)
        } else if !self.address.is_unspecified() {
            host_index(link_of(self.address), ENODEV)
        } else {
            Ok(0)
        }
    }

    fn set(&self, fd: i32, o: &InetOpts, join: bool) -> i64 {
        let index = match self.host_index() {
            Ok(0) if join => default_index(o),
            index => index,
        };
        let index = match index {
            Ok(index) => index,
            Err(error) => return error,
        };
        match (self.group, o.domain == L_AF_INET as u32) {
            (IpAddr::V4(group), true) => {
                // Darwin's `struct group_req`, packed to 4 bytes: its
                // IP_ADD_MEMBERSHIP ignores an index.
                let mut request = [0u32; 33];
                request[0] = index;
                let address = [16, libc::AF_INET as u8, 0, 0];
                request[1] = u32::from_ne_bytes(address);
                request[2] = u32::from_ne_bytes(group.octets());
                let option = if join {
                    HOST_JOIN_GROUP
                } else {
                    HOST_LEAVE_GROUP
                };
                set(fd, libc::IPPROTO_IP, option, &request)
            }
            (group, _) => {
                let group = match group {
                    IpAddr::V4(group) => group.to_ipv6_mapped(),
                    IpAddr::V6(group) => group,
                };
                let request = libc::ipv6_mreq {
                    ipv6mr_multiaddr: libc::in6_addr {
                        s6_addr: group.octets(),
                    },
                    ipv6mr_interface: index,
                };
                let option = if join {
                    libc::IPV6_JOIN_GROUP
                } else {
                    libc::IPV6_LEAVE_GROUP
                };
                set(fd, libc::IPPROTO_IPV6, option, &request)
            }
        }
    }
}

fn set<T>(fd: i32, level: i32, option: i32, value: &T) -> i64 {
    // SAFETY: an option value of its size on the host socket.
    errno::check(unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (value as *const T).cast(),
            std::mem::size_of::<T>() as u32,
        )
    } as i64)
}

/// The host interface an IP_MULTICAST_IF value names: a `struct ip_mreqn`,
/// the `ip_mreq` it begins with, or an address alone.
fn interface(val: u64, len: u32) -> Result<u32, i64> {
    let size = match len {
        12.. => 12,
        8.. => 8,
        4.. => 4,
        _ => return Err(-(EINVAL as i64)),
    };
    let b = crate::sys::user_memory::read_exact(val, size).map_err(|error| -(error as i64))?;
    let word = |at: usize| <[u8; 4]>::try_from(&b[at..at + 4]).unwrap();
    let address = Ipv4Addr::from(word(if size == 4 { 0 } else { 4 }));
    match if size == 12 {
        u32::from_ne_bytes(word(8))
    } else {
        0
    } {
        0 if address.is_unspecified() => Ok(0),
        0 => host_index(link_of(address), EADDRNOTAVAIL),
        index => host_index(netif::by_index(index), EADDRNOTAVAIL),
    }
}

/// A multicast send to `target` on `fd` leaves by its scope's interface or,
/// without one, the socket's, which Darwin finds no route by itself for
/// beyond the link's scope.
pub(super) fn scope(fd: i32, target: &mut Target) {
    let Target::Host(sa) = target else { return };
    if sa.len() == 28
        && sa[1] == libc::AF_INET6 as u8
        && sa[8] == 0xff
        && sa[24..28] == [0; 4]
        && let Some(index) = get_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_IF)
    {
        sa[24..28].copy_from_slice(&index.to_ne_bytes());
    }
}

/// None: no option of multicast.
pub(super) fn setsockopt(
    fd: i32,
    s: &Sock,
    level: u64,
    opt: u64,
    val: u64,
    len: u32,
) -> Option<i64> {
    let Family::Inet(o) = &s.family else {
        return None;
    };
    if level == SOL_IPV6 && o.domain == L_AF_INET as u32 {
        return None;
    }
    let invalid = -(EINVAL as i64);
    match (level, opt) {
        (IPPROTO_IP, IP_ADD_MEMBERSHIP | IP_DROP_MEMBERSHIP)
        | (SOL_IPV6, IPV6_JOIN_GROUP | IPV6_LEAVE_GROUP)
        | (IPPROTO_IP | SOL_IPV6, MCAST_JOIN_GROUP | MCAST_LEAVE_GROUP) => {
            let by_group = matches!(opt, MCAST_JOIN_GROUP | MCAST_LEAVE_GROUP);
            if s.tcp() && !by_group {
                return Some(-EPROTO);
            }
            let join = matches!(opt, MCAST_JOIN_GROUP)
                || (level, opt) == (IPPROTO_IP, IP_ADD_MEMBERSHIP)
                || (level, opt) == (SOL_IPV6, IPV6_JOIN_GROUP);
            return Some(match Membership::read(level, opt, val, len) {
                Ok(membership) => membership.set(fd, o, join),
                Err(error) => error,
            });
        }
        _ => {}
    }
    let setting = Setting::of(level, opt)?;
    if s.tcp() && setting != Setting::Loop {
        return Some(if level == IPPROTO_IP {
            invalid
        } else {
            -ENOPROTOOPT
        });
    }
    let value = if (level, setting) == (IPPROTO_IP, Setting::Interface) {
        match interface(val, len) {
            Ok(index) => index as i32,
            Err(error) => return Some(error),
        }
    } else {
        // SOL_IP takes a byte as well as an int.
        let value = match (len, level) {
            (4.., _) => user_read!(val, i32),
            (1.., IPPROTO_IP) => user_read!(val, u8) as i32,
            _ => return Some(invalid),
        };
        match (setting, value) {
            (Setting::Interface, 0) => 0,
            (Setting::Interface, index) => {
                match host_index(netif::by_index(index as u32), ENODEV) {
                    Ok(index) => index as i32,
                    Err(error) => return Some(error),
                }
            }
            (Setting::Hops, -1) => 1,
            (Setting::Hops, 0..=255) | (Setting::Loop, 0 | 1) => value,
            (Setting::Loop, _) if level == IPPROTO_IP => 1,
            _ => return Some(invalid),
        }
    };
    let (level, option) = setting.host(o.domain);
    if option == IP_MULTICAST_IFINDEX && value == 0 {
        // Darwin clears it by address only.
        return Some(set(fd, level, libc::IP_MULTICAST_IF, &value));
    }
    if option == libc::IPV6_MULTICAST_IF && value == 0 {
        // Darwin cannot clear it, so one that was set becomes the default.
        return Some(match (get_int(fd, level, option), default_index(o)) {
            (Some(0), _) => 0,
            (_, Ok(index)) => set(fd, level, option, &index),
            (_, Err(error)) => error,
        });
    }
    Some(set(fd, level, option, &value))
}

/// The value of an option of multicast, None for any other. The interface
/// of SOL_IP is its address, whichever way it was set.
pub(super) fn getsockopt(fd: i32, o: &InetOpts, level: u64, opt: u64) -> Option<i32> {
    if level == SOL_IPV6 && o.domain == L_AF_INET as u32 {
        return None;
    }
    let setting = Setting::of(level, opt)?;
    let (host_level, option) = setting.host(o.domain);
    let value = get_int(fd, host_level, option)?;
    if setting != Setting::Interface {
        return Some(value);
    }
    let index = netif::guest_index_of(value as u32);
    if level == SOL_IPV6 {
        return Some(index as i32);
    }
    let address = netif::by_index(index).and_then(|link| {
        link.addrs.iter().find_map(|a| match a.ip {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        })
    });
    Some(address.map_or(0, |address| i32::from_ne_bytes(address.octets())))
}
