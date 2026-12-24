//! The Mac's network as the guest's `eth0` sees it (docs/network.md):
//! `aim_uplink`'s default route, address, gateway and DNS servers, which
//! the virtual link's DHCP server hands out (`dhcp`); `eth0` has carrier
//! while they exist, and [`watch`] makes sure the guest hears of a change.
//!
//! The Mac's IPv6 network is what the virtual router advertises
//! (`addrconf`): its prefix, its IPv6 DNS servers, and the Mac's
//! addresses a guest address stands for (`net`).
//!
//! A boot's test hook, `<runtime>/net/simulate`, changes what the guest
//! sees without touching the Mac's network: a line `down` takes the
//! network away; `addr A/P`, `gateway G`, `dns S...` and `lease SECONDS`
//! replace those values of a present one, and `interface NAME` puts the
//! Mac's host interface NAME behind it (the Mac moving from Wi-Fi to
//! cable). For IPv6, `down6` takes the Mac's IPv6 away; `addr6 A/P` gives
//! it the global address A in prefix P (an IPv6 network on the IPv4 one's
//! interface, router fe80::1, when the Mac has none), `temp6 A` its
//! temporary address, and `gateway6 G` and `dns6 S...` its router and DNS
//! servers.

use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicI32, Ordering::SeqCst};
use std::time::{Duration, Instant};

pub use aim_uplink::{Lease, Uplink, Uplink6, host_index};
use aim_uplink::{dns_servers, dns6_servers, simulate, uplink, uplink6};

/// A one-minute lease bounds DNS-only changes to the next renewal (T1,
/// half the lease, RFC 2131 section 4.4.5) without dropping carrier.
/// Android's DhcpPacket clamps shorter leases to 60 seconds.
pub const LEASE_SECS: u32 = 60;

fn hook() -> String {
    aim_uplink::hook(&super::netif::kernel_dir("net"))
}

/// The Mac's network as the guest sees it (the test hook applied), or
/// None when there is none.
pub fn current() -> Option<Uplink> {
    simulate(&hook(), uplink()?, Vec::new(), LEASE_SECS).map(|l| l.up)
}

/// What the virtual router leases now, or None without a network.
pub fn lease() -> Option<Lease> {
    simulate(&hook(), uplink()?, dns_servers(), LEASE_SECS)
}

/// What the virtual router advertises: the Mac's IPv6 network and its
/// IPv6 DNS servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Advert {
    pub up: Uplink6,
    pub dns: Vec<Ipv6Addr>,
}

impl Advert {
    /// The state file's line (`netif`).
    pub fn line(&self) -> String {
        let u = &self.up;
        let mut s = format!(
            "uplink6 {} {}/{} {} {} {}",
            u.index,
            u.addr,
            u.prefix,
            u.temporary.map_or("-".into(), |t| t.to_string()),
            u.gateway,
            u.mtu
        );
        for d in &self.dns {
            s += &format!(" {d}");
        }
        s + "\n"
    }

    pub fn parse(w: &[&str]) -> Option<Advert> {
        let [index, addr, temporary, gateway, mtu, dns @ ..] = w else {
            return None;
        };
        let (a, p) = addr.split_once('/')?;
        Some(Advert {
            up: Uplink6 {
                index: index.parse().ok()?,
                addr: a.parse().ok()?,
                prefix: p.parse().ok()?,
                temporary: match *temporary {
                    "-" => None,
                    t => Some(t.parse().ok()?),
                },
                gateway: gateway.parse().ok()?,
                mtu: mtu.parse().ok()?,
            },
            dns: dns.iter().map(|d| d.parse().ok()).collect::<Option<_>>()?,
        })
    }
}

/// What the virtual router advertises now, or None when the Mac has no
/// IPv6 network (or no network at all).
pub fn advert() -> Option<Advert> {
    let v4 = uplink()?;
    simulate6(&hook(), uplink6(), dns6_servers(), &v4)
}

/// The Mac's IPv6 network `up` and `dns` with the test hook's `text`
/// applied; `v4` is its IPv4 network.
fn simulate6(text: &str, up: Option<Uplink6>, dns: Vec<Ipv6Addr>, v4: &Uplink) -> Option<Advert> {
    let mut a = up.map(|up| Advert { up, dns });
    for line in text.lines() {
        let mut w = line.split_whitespace();
        match (w.next(), w.next()) {
            (Some("down" | "down6"), _) => return None,
            (Some("addr6"), Some(s)) => {
                let (ip, p) = s.split_once('/').unwrap_or((s, "64"));
                if let (Ok(ip), Ok(p @ 0..=128)) = (ip.parse(), p.parse()) {
                    let x = a.get_or_insert_with(|| Advert {
                        up: Uplink6 {
                            index: v4.index,
                            addr: ip,
                            temporary: None,
                            prefix: p,
                            gateway: Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
                            mtu: v4.mtu,
                        },
                        dns: Vec::new(),
                    });
                    (x.up.addr, x.up.prefix) = (ip, p);
                }
            }
            (Some("temp6"), Some(t)) => {
                if let (Some(x), Ok(t)) = (a.as_mut(), t.parse()) {
                    x.up.temporary = Some(t);
                }
            }
            (Some("gateway6"), Some(g)) => {
                if let (Some(x), Ok(g)) = (a.as_mut(), g.parse()) {
                    x.up.gateway = g;
                }
            }
            (Some("dns6"), Some(d)) => {
                if let Some(x) = a.as_mut() {
                    x.dns = std::iter::once(d)
                        .chain(w)
                        .filter_map(|d| d.parse().ok())
                        .collect();
                }
            }
            (Some("interface"), Some(n)) => {
                if let (Some(x), i @ 1..) = (a.as_mut(), host_index(n)) {
                    x.up.index = i;
                }
            }
            _ => {}
        }
    }
    a
}

// Outside refresh the watcher only polls its own routing socket (-1
// for periodic refresh). Claim this idle state before copying the task.
const OFF: i32 = -2;
const BUSY: i32 = -3;
const HELD: i32 = -4;
static WATCHER: AtomicI32 = AtomicI32::new(OFF);

pub(super) struct Paused(i32);

impl Paused {
    /// Claims the idle watcher, giving one that starts or refreshes time to
    /// finish.
    pub(super) fn hold() -> Option<Self> {
        let until = Instant::now() + Duration::from_millis(100);
        loop {
            let fd = WATCHER.load(SeqCst);
            if fd == OFF {
                return Some(Self(OFF));
            }
            if fd >= -1 && WATCHER.compare_exchange(fd, HELD, SeqCst, SeqCst).is_ok() {
                return Some(Self(fd));
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_micros(50));
        }
    }

    pub(super) fn count(&self) -> i32 {
        i32::from(self.0 != OFF)
    }

    pub(super) fn reset_child(mut self) -> Result<(), i32> {
        if self.0 == OFF {
            return Ok(());
        }
        if self.0 >= 0 {
            super::fdtab::close_fork_private(self.0)?;
        }
        self.0 = OFF;
        WATCHER.store(OFF, SeqCst);
        start(super::netif::refresh)
            .map_err(|e| crate::errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if self.0 != OFF {
            WATCHER.store(self.0, SeqCst);
        }
    }
}

/// Watch the Mac's network from a thread of this process, calling
/// `changed` on each routing change and every `aim_uplink::WATCH_PERIOD`
/// (the test hook changes without a routing message). Every process
/// listening to link changes runs one; the shared device state makes sure
/// each change is announced once (`netif`).
pub fn watch(changed: fn()) {
    if let Err(error) = start(changed) {
        crate::diag!("uplink watcher: {error}");
    }
}

fn start(changed: fn()) -> std::io::Result<()> {
    if WATCHER.compare_exchange(OFF, BUSY, SeqCst, SeqCst).is_err() {
        return Ok(());
    }
    let spawned = std::thread::Builder::new()
        .name("linux-abi-uplink".into())
        .spawn(move || {
            // SAFETY: this host thread takes no signals, so the kernel
            // never picks it for a process-directed one.
            unsafe {
                let mut all: libc::sigset_t = 0;
                libc::sigfillset(&mut all);
                libc::pthread_sigmask(libc::SIG_BLOCK, &all, std::ptr::null_mut());
            }
            // A routing socket of our own, kept for the process.
            let s = aim_uplink::routing_socket();
            let s = if s >= 0 { super::fdtab::hide(s) } else { s };
            WATCHER.store(s, SeqCst);
            aim_uplink::watch(s, || {
                while WATCHER.compare_exchange(s, BUSY, SeqCst, SeqCst).is_err() {
                    std::thread::sleep(Duration::from_micros(50));
                }
                changed();
                WATCHER.store(s, SeqCst);
            })
        });
    if let Err(e) = spawned {
        WATCHER.store(OFF, SeqCst);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn a_fork_waits_for_a_busy_watcher() {
        if crate::sys::fdtab::isolated_kernel_test(
            "sys::uplink::tests::a_fork_waits_for_a_busy_watcher",
        ) {
            return;
        }
        WATCHER.store(BUSY, SeqCst);
        assert!(Paused::hold().is_none());
        let refresh = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(5));
            WATCHER.store(-1, SeqCst);
        });
        let held = Paused::hold();
        assert_eq!(held.map(|held| held.count()), Some(1));
        refresh.join().unwrap();
    }

    #[test]
    fn the_test_hook_gives_the_mac_ipv6() {
        let v4 = Uplink {
            index: 4,
            addr: Ipv4Addr::new(192, 168, 1, 20),
            prefix: 24,
            gateway: Ipv4Addr::new(192, 168, 1, 1),
            mtu: 1500,
        };
        assert_eq!(simulate6("", None, Vec::new(), &v4), None);
        let a = simulate6(
            "addr6 2001:db8:1:2::5/64\ntemp6 2001:db8:1:2::77\ndns6 2001:db8::53\n",
            None,
            Vec::new(),
            &v4,
        )
        .unwrap();
        assert_eq!(a.up.index, 4);
        assert_eq!(a.up.addr, "2001:db8:1:2::5".parse::<Ipv6Addr>().unwrap());
        assert_eq!(a.up.prefix, 64);
        assert_eq!(a.up.temporary, Some("2001:db8:1:2::77".parse().unwrap()));
        assert_eq!(a.up.gateway, "fe80::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(a.dns, ["2001:db8::53".parse::<Ipv6Addr>().unwrap()]);
        assert_eq!(
            simulate6("down6\n", Some(a.up.clone()), Vec::new(), &v4),
            None
        );
        let line = a.line();
        let w: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(Advert::parse(&w[1..]), Some(a));
    }
}
