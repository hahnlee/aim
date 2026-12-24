//! Sockets, interfaces and addresses.

use super::*;

#[test]
fn abstract_unix_socket_inventory() {
    check("t_proc_unix", &[]);
}

#[test]
fn sockets() {
    check("t_net", &["/data/local/tmp"]);
}

/// Multicast groups and options, on both families of socket.
#[test]
fn multicast() {
    check("t_multicast", &[]);
}

/// Differences LTP's socket, poll, epoll and splice tests found.
#[test]
fn socket_call_semantics() {
    check("t_ltp_net", &["/data/local/tmp"]);
}

/// Hold the Mac's UDP port 68 (the DHCP client port) for the test run, as
/// the Mac or another guest may: a guest's DHCP socket on `eth0` must not
/// need it. Someone else holding it already is as good.
fn hold_dhcp_client_port() {
    static HELD: std::sync::OnceLock<Option<std::net::UdpSocket>> = std::sync::OnceLock::new();
    HELD.get_or_init(|| std::net::UdpSocket::bind(("0.0.0.0", 68)).ok());
}

#[test]
fn network_devices() {
    hold_dhcp_client_port();
    check("t_netif", &[]);
}

#[test]
fn network_device_statistics() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_netdev");
    let prog = g.build(&clang, "t_netdev");
    let (ok, out) = g.run(&[&prog]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_netdev failed:\n{out}");
    let (ok, out) = g.run(&["/system/bin/toybox", "ifconfig", "-a"]);
    println!("{out}");
    assert!(ok, "ifconfig failed:\n{out}");
    for name in ["lo", "eth0"] {
        assert!(
            out.lines()
                .any(|line| line.split_whitespace().next() == Some(name)),
            "ifconfig did not list {name}:\n{out}"
        );
    }
}

/// IPv6 on eth0 (#267).
#[test]
fn network_ipv6() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_ipv6");
    let hook = g.runtime.join("net/simulate");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "").unwrap();
    g.map("/data/local/tmp/simulate", &hook);
    let prog = g.build(&clang, "t_ipv6");
    // A global IPv6 address the host has, for the guest's to stand for.
    let host = host_ipv6().map(|a| a.to_string()).unwrap_or_default();
    let (ok, out) = g.run(&[&prog, "/data/local/tmp/simulate", &host]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_ipv6 failed:\n{out}");
}

/// A global (not link-local, loopback or multicast) IPv6 address of the
/// host's, if it has one.
fn host_ipv6() -> Option<std::net::Ipv6Addr> {
    let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs into a list we free below.
    if unsafe { libc::getifaddrs(&mut ifa) } != 0 {
        return None;
    }
    let mut found = None;
    let mut p = ifa;
    // SAFETY: walking the list getifaddrs returned.
    unsafe {
        while !p.is_null() && found.is_none() {
            let e = &*p;
            p = e.ifa_next;
            if e.ifa_addr.is_null() || (*e.ifa_addr).sa_family as i32 != libc::AF_INET6 {
                continue;
            }
            let a = std::net::Ipv6Addr::from(
                (*(e.ifa_addr as *const libc::sockaddr_in6))
                    .sin6_addr
                    .s6_addr,
            );
            if !(a.is_loopback() || a.is_multicast() || a.segments()[0] & 0xffc0 == 0xfe80) {
                found = Some(a);
            }
        }
        libc::freeifaddrs(ifa);
    }
    found
}

/// The Mac's network changes, through the boot's test hook
/// (`<runtime>/net/simulate`) shown to the program.
#[test]
fn network_link_changes() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    hold_dhcp_client_port();
    let g = Guest::new(&image, "t_netwatch");
    let hook = g.runtime.join("net/simulate");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "").unwrap();
    g.map("/data/local/tmp/simulate", &hook);
    let prog = g.build(&clang, "t_netwatch");
    let (ok, out) = g.run(&[&prog, "/data/local/tmp/simulate"]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_netwatch failed:\n{out}");
}

/// A socket bound to eth0 follows the Mac's interface behind it, changed
/// through the boot's test hook.
#[test]
fn bound_device_follows_the_mac() {
    let (Some(clang), Some(image)) = (ndk_clang(), image()) else {
        aim_paths::skip("the pinned NDK or the extracted image is missing");
        return;
    };
    let g = Guest::new(&image, "t_bindif");
    let hook = g.runtime.join("net/simulate");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "").unwrap();
    g.map("/data/local/tmp/simulate", &hook);
    let prog = g.build(&clang, "t_bindif");
    let (ok, out) = g.run(&[&prog, "/data/local/tmp/simulate"]);
    println!("{out}");
    assert!(ok && out.contains("PASS"), "t_bindif failed:\n{out}");
}
