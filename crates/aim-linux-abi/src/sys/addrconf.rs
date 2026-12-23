//! IPv6 address autoconfiguration on the devices (Linux 6.6
//! `net/ipv6/addrconf.c`, docs/network.md): a device whose link becomes
//! ready with IPv6 enabled gets a link-local address by its
//! `addr_gen_mode` (EUI-64 from its hardware address, or RFC 7217 stable
//! privacy from `stable_secret`) and the fe80::/64 route; addresses run
//! duplicate address detection; a device taken down or with IPv6 disabled
//! loses its IPv6 addresses and routes. The routes are the kernel's IPv6
//! table as `RTM_GETROUTE` dumps it, in the tables Android's
//! `accept_ra_rt_table` puts them; nothing routes by them (the host routes
//! every socket).

use std::net::{IpAddr, Ipv6Addr};

use super::ipv6conf::{self, Scope};
use super::netif::{Addr, Devices, Event, IFF_UP, INFINITY, Life, Link};
use super::uplink::Advert;

mod interface_id;
mod temporary;

pub use interface_id::prefix_of;
use interface_id::{address_in, eui64};
#[cfg(test)]
use interface_id::{sha1_transform, stable_address};
#[cfg(test)]
use temporary::same64;
use temporary::{add_kernel, create_temp, manage_temps, regenerate_temps};

/// `IFA_F_*`.
pub const IFA_F_TEMPORARY: u32 = 0x01;
pub const IFA_F_NODAD: u32 = 0x02;
pub const IFA_F_OPTIMISTIC: u32 = 0x04;
pub const IFA_F_TENTATIVE: u32 = 0x40;
pub const IFA_F_MANAGETEMPADDR: u32 = 0x100;
pub const IFA_F_NOPREFIXROUTE: u32 = 0x200;
pub const IFA_F_STABLE_PRIVACY: u32 = 0x800;
/// The flags userspace may give an IPv6 address (`inet6_rtm_newaddr`).
pub const IFA_F_USER: u32 =
    IFA_F_NODAD | IFA_F_OPTIMISTIC | IFA_F_NOPREFIXROUTE | IFA_F_MANAGETEMPADDR | 0x10 | 0x400;

/// `RTPROT_KERNEL`, `RTPROT_RA`.
pub const RTPROT_KERNEL: u8 = 2;
pub const RTPROT_RA: u8 = 9;
/// `RTN_UNICAST`, `RTN_LOCAL`, `RTN_MULTICAST`.
pub const RTN_UNICAST: u8 = 1;
pub const RTN_LOCAL: u8 = 2;
pub const RTN_MULTICAST: u8 = 5;
/// `RT_TABLE_MAIN`, `RT_TABLE_LOCAL`.
pub const RT_TABLE_MAIN: u32 = 254;
pub const RT_TABLE_LOCAL: u32 = 255;
/// `IP6_RT_PRIO_ADDRCONF`.
const PRIO_ADDRCONF: u32 = 256;
/// `ndisc`'s RETRANS_TIMER: one DAD probe a second.
const RETRANS_MS: u64 = 1000;
/// `idgen_retries`.
const IDGEN_RETRIES: u8 = 3;

/// A route of the kernel's IPv6 table (`fib6_info`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route6 {
    pub index: u32,
    pub dst: Ipv6Addr,
    pub plen: u8,
    pub gateway: Option<Ipv6Addr>,
    pub table: u32,
    pub proto: u8,
    pub kind: u8,
    pub metric: u32,
    /// When it expires (CLOCK_MONOTONIC ms), 0 for never.
    pub expires: u64,
    /// RTAX_HOPLIMIT, 0 for none.
    pub hoplimit: u8,
}

impl Route6 {
    /// The same route (`fib6_info` match): its device, prefix, gateway,
    /// table, type and metric.
    pub fn same(&self, o: &Route6) -> bool {
        (
            self.index,
            self.dst,
            self.plen,
            self.gateway,
            self.table,
            self.kind,
            self.metric,
        ) == (o.index, o.dst, o.plen, o.gateway, o.table, o.kind, o.metric)
    }

    pub fn line(&self) -> String {
        format!(
            "route6 {} {}/{} {} {} {} {} {} {} {}\n",
            self.index,
            self.dst,
            self.plen,
            self.gateway.map_or("-".into(), |g| g.to_string()),
            self.table,
            self.proto,
            self.kind,
            self.metric,
            self.expires,
            self.hoplimit
        )
    }

    pub fn parse(w: &[&str]) -> Option<Route6> {
        let [
            index,
            dst,
            gateway,
            table,
            proto,
            kind,
            metric,
            expires,
            hoplimit,
        ] = w
        else {
            return None;
        };
        let (dst, plen) = dst.split_once('/')?;
        Some(Route6 {
            index: index.parse().ok()?,
            dst: dst.parse().ok()?,
            plen: plen.parse().ok()?,
            gateway: match *gateway {
                "-" => None,
                g => Some(g.parse().ok()?),
            },
            table: table.parse().ok()?,
            proto: proto.parse().ok()?,
            kind: kind.parse().ok()?,
            metric: metric.parse().ok()?,
            expires: expires.parse().ok()?,
            hoplimit: hoplimit.parse().ok()?,
        })
    }
}

/// `addrconf_rt_table` (Android): a device's `accept_ra_rt_table` puts
/// its autoconfigured routes in its own table (negative: an offset from
/// its index), else `default`.
pub fn rt_table(l: &Link, default: u32) -> u32 {
    match l
        .conf6
        .get("accept_ra_rt_table", Scope::Dev(l.index), l.mtu)
    {
        0 => default,
        t if t > 0 => t as u32,
        t => l.index + t.unsigned_abs(),
    }
}

fn conf(l: &Link, name: &str) -> i32 {
    l.conf6.get(name, Scope::Dev(l.index), l.mtu)
}

/// Whether IPv6 runs on the link: up, with carrier, not disabled
/// (`addrconf_link_ready`).
fn link_ready(l: &Link) -> bool {
    l.flags & IFF_UP != 0 && l.carrier && conf(l, "disable_ipv6") == 0
}

/// The time duplicate address detection of a new address on `l` takes:
/// none without `accept_dad` or `dad_transmits`, on the loopback, or for
/// IFA_F_NODAD.
fn dad_ms(d: &Devices, l: &Link, flags: u32) -> u64 {
    let accept = conf(l, "accept_dad").max(d.all.get("accept_dad", Scope::All, 0));
    let transmits = conf(l, "dad_transmits");
    if l.loopback() || flags & IFA_F_NODAD != 0 || accept < 1 || transmits <= 0 {
        0
    } else {
        transmits as u64 * RETRANS_MS
    }
}

/// `ipv6_add_addr` and `addrconf_dad_start`: the address, tentative
/// while DAD runs (optimistic when asked and `optimistic_dad` allows),
/// with its prefix route unless IFA_F_NOPREFIXROUTE, and its local route
/// once usable.
pub fn add(d: &mut Devices, i: usize, a: Addr, now: u64, ev: &mut Vec<Event>) {
    add_with(d, i, a, now, ev, true);
}

fn add_with(
    d: &mut Devices,
    i: usize,
    mut a: Addr,
    now: u64,
    ev: &mut Vec<Event>,
    prefix_route: bool,
) {
    let IpAddr::V6(ip) = a.ip else { return };
    let dad = dad_ms(d, &d.links[i], a.flags);
    if dad > 0 {
        a.flags |= IFA_F_TENTATIVE;
        a.dad_end = now + dad;
        let l = &d.links[i];
        let optimistic =
            conf(l, "optimistic_dad") != 0 && d.all.get("forwarding", Scope::All, 0) == 0;
        if !optimistic {
            a.flags &= !IFA_F_OPTIMISTIC;
        }
    } else {
        a.flags &= !(IFA_F_TENTATIVE | IFA_F_OPTIMISTIC);
    }
    let l = &mut d.links[i];
    match l.addrs.iter_mut().find(|x| x.ip == a.ip) {
        Some(x) => *x = a,
        None => l.addrs.push(a),
    }
    let l = d.links[i].clone();
    ev.push(Event::NewAddr(l.clone(), a));
    if prefix_route && a.flags & IFA_F_NOPREFIXROUTE == 0 && a.prefix < 128 {
        let table = rt_table(&l, RT_TABLE_MAIN);
        add_route(
            d,
            unicast(&l, prefix_of(ip, a.prefix), a.prefix, table, 0),
            ev,
        );
    }
    if a.flags & IFA_F_TENTATIVE == 0 || a.flags & IFA_F_OPTIMISTIC != 0 {
        add_route(d, local(&l, ip), ev);
    }
}

/// A prefix route of `l` (proto kernel, `IP6_RT_PRIO_ADDRCONF`).
pub fn unicast(l: &Link, dst: Ipv6Addr, plen: u8, table: u32, expires: u64) -> Route6 {
    Route6 {
        index: l.index,
        dst,
        plen,
        gateway: None,
        table,
        proto: RTPROT_KERNEL,
        kind: RTN_UNICAST,
        metric: PRIO_ADDRCONF,
        expires,
        hoplimit: 0,
    }
}

/// The local table's route of an address of `l`.
fn local(l: &Link, ip: Ipv6Addr) -> Route6 {
    Route6 {
        index: l.index,
        dst: ip,
        plen: 128,
        gateway: None,
        table: RT_TABLE_LOCAL,
        proto: RTPROT_KERNEL,
        kind: RTN_LOCAL,
        metric: 0,
        expires: 0,
        hoplimit: 0,
    }
}

/// Add `r`, or refresh the same route's expiry and hop limit; announced.
pub fn add_route(d: &mut Devices, r: Route6, ev: &mut Vec<Event>) {
    match d.routes6.iter_mut().find(|x| x.same(&r)) {
        Some(x) if *x == r => {}
        Some(x) => {
            *x = r;
            ev.push(Event::NewRoute(r));
        }
        None => {
            d.routes6.push(r);
            ev.push(Event::NewRoute(r));
        }
    }
}

pub fn del_route(d: &mut Devices, r: &Route6, ev: &mut Vec<Event>) {
    if let Some(i) = d.routes6.iter().position(|x| x.same(r)) {
        ev.push(Event::DelRoute(d.routes6.remove(i)));
    }
}

/// An address removed (`ipv6_del_addr`): its local route, and its prefix
/// route when no other address of the device has the prefix.
pub fn removed(d: &mut Devices, l: &Link, a: &Addr, ev: &mut Vec<Event>) {
    let IpAddr::V6(ip) = a.ip else { return };
    del_route(d, &local(l, ip), ev);
    let p = prefix_of(ip, a.prefix);
    let shared = l.addrs.iter().any(|x| {
        x.ip != a.ip
            && matches!(x.ip, IpAddr::V6(o) if prefix_of(o, a.prefix) == p)
            && x.prefix == a.prefix
    });
    if !shared && a.prefix < 128 && a.flags & IFA_F_NOPREFIXROUTE == 0 {
        let routes: Vec<Route6> = d
            .routes6
            .iter()
            .filter(|r| {
                r.index == l.index
                    && r.kind == RTN_UNICAST
                    && r.gateway.is_none()
                    && r.dst == p
                    && r.plen == a.prefix
            })
            .copied()
            .collect();
        for r in routes {
            del_route(d, &r, ev);
        }
    }
}

/// `addrconf_ifdown`: the device's IPv6 addresses and routes go.
fn ifdown(d: &mut Devices, i: usize, ev: &mut Vec<Event>) {
    let index = d.links[i].index;
    let gone: Vec<Addr> = d.links[i]
        .addrs
        .iter()
        .filter(|a| a.ip.is_ipv6())
        .copied()
        .collect();
    d.links[i].addrs.retain(|a| a.ip.is_ipv4());
    let l = d.links[i].clone();
    for a in gone {
        ev.push(Event::DelAddr(l.clone(), a));
    }
    let routes: Vec<Route6> = d
        .routes6
        .iter()
        .filter(|r| r.index == index)
        .copied()
        .collect();
    for r in routes {
        del_route(d, &r, ev);
    }
    d.links[i].ready6 = false;
}

/// `addrconf_dev_config` and `addrconf_addr_gen`: the link-local address
/// by `addr_gen_mode` (with the fe80::/64 route), and the multicast
/// route.
pub fn dev_config(d: &mut Devices, i: usize, now: u64, ev: &mut Vec<Event>) {
    let fe80 = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0);
    let l = d.links[i].clone();
    match address_in(d, i, fe80, true) {
        Some((ip, flags)) if !d.links[i].addrs.iter().any(|a| a.ip == IpAddr::V6(ip)) => {
            let life = Life::new(INFINITY, INFINITY).unwrap();
            add(
                d,
                i,
                Addr {
                    ip: ip.into(),
                    prefix: 64,
                    life,
                    flags: flags | IFA_F_OPTIMISTIC,
                    dad_end: 0,
                },
                now,
                ev,
            );
        }
        Some(_) => {}
        // No identifier: the prefix route alone, for stable privacy
        // without a secret.
        None if conf(&l, "addr_gen_mode") != ipv6conf::ADDR_GEN_NONE => {
            add_route(d, unicast(&l, fe80, 64, rt_table(&l, RT_TABLE_MAIN), 0), ev);
        }
        None => {}
    }
    // `addrconf_add_mroute`: ff00::/8 in the local table.
    let mut m = unicast(
        &l,
        Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0),
        8,
        RT_TABLE_LOCAL,
        0,
    );
    m.kind = RTN_MULTICAST;
    add_route(d, m, ev);
}

/// Bring IPv6 on the devices up to date at `now`: a link that became
/// ready is configured, one taken down or disabled is cleared, DAD that
/// ran its time completes, expired routes go. Returns the devices whose
/// link-local address just completed DAD (they solicit routers).
pub fn reconcile(d: &mut Devices, now: u64, ev: &mut Vec<Event>) -> Vec<usize> {
    let mut solicit = Vec::new();
    for i in 0..d.links.len() {
        let l = &d.links[i];
        if l.loopback() {
            continue;
        }
        let up = l.flags & IFF_UP != 0 && conf(l, "disable_ipv6") == 0;
        if !up && (l.ready6 || l.addrs.iter().any(|a| a.ip.is_ipv6())) {
            ifdown(d, i, ev);
        } else if link_ready(l) && !l.ready6 {
            d.links[i].ready6 = true;
            dev_config(d, i, now, ev);
            // A link-local address without DAD completes at once
            // (`addrconf_dad_completed`).
            if d.links[i]
                .addrs
                .iter()
                .any(|a| a.scope() == 253 && a.flags & IFA_F_TENTATIVE == 0)
            {
                solicit.push(i);
            }
        }
    }
    for i in 0..d.links.len() {
        let mut done = Vec::new();
        for a in &mut d.links[i].addrs {
            if a.flags & IFA_F_TENTATIVE != 0 && a.dad_end != 0 && now >= a.dad_end {
                a.flags &= !(IFA_F_TENTATIVE | IFA_F_OPTIMISTIC);
                a.dad_end = 0;
                done.push(*a);
            }
        }
        let l = d.links[i].clone();
        for a in done {
            ev.push(Event::NewAddr(l.clone(), a));
            if let IpAddr::V6(ip) = a.ip {
                add_route(d, local(&l, ip), ev);
                if a.scope() == 253 {
                    solicit.push(i);
                }
            }
        }
    }
    let expired: Vec<Route6> = d
        .routes6
        .iter()
        .filter(|r| r.expires != 0 && now >= r.expires)
        .copied()
        .collect();
    for r in expired {
        del_route(d, &r, ev);
    }
    regenerate_temps(d, now, ev);
    solicit
}

/// The routes of the loopback at boot: `::1` in the main and local tables.
pub fn boot_routes(lo: &Link) -> Vec<Route6> {
    vec![
        unicast(lo, Ipv6Addr::LOCALHOST, 128, RT_TABLE_MAIN, 0),
        local(lo, Ipv6Addr::LOCALHOST),
    ]
}

// ---- router advertisements --------------------------------------------------

/// The virtual router's link-local address: EUI-64 of its hardware
/// address (`dhcp::ROUTER_MAC`).
pub fn router_ll() -> Ipv6Addr {
    let mut a = [0u8; 16];
    a[..2].copy_from_slice(&[0xfe, 0x80]);
    a[8..].copy_from_slice(&eui64(&super::dhcp::ROUTER_MAC));
    Ipv6Addr::from(a)
}

/// The router's AdvDefaultLifetime (3 x MaxRtrAdvInterval) and
/// MaxRtrAdvInterval; the prefix's AdvValidLifetime and
/// AdvPreferredLifetime (RFC 4861's defaults); the RDNSS lifetime.
const ROUTER_LIFETIME: u16 = 1800;
const RA_INTERVAL_MS: u64 = 600_000;
const PREFIX_VALID: u32 = 2_592_000;
const PREFIX_PREFERRED: u32 = 604_800;
const RDNSS_LIFETIME: u32 = 1800;
/// `MIN_VALID_LIFETIME`: the two hours RFC 4862 5.5.3 e) keeps.
const MIN_VALID_LIFETIME: u32 = 7200;
/// `ND_OPT_RDNSS`.
const ND_OPT_RDNSS: u8 = 25;

/// A prefix information option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pio {
    pub prefix: Ipv6Addr,
    pub plen: u8,
    pub onlink: bool,
    pub autonomous: bool,
    pub valid: u32,
    pub preferred: u32,
}

/// A router advertisement, as `ndisc_router_discovery` reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ra {
    pub hop_limit: u8,
    pub lifetime: u16,
    pub mtu: Option<u32>,
    pub prefixes: Vec<Pio>,
    /// RDNSS options: their lifetime and servers.
    pub rdnss: Vec<(u32, Vec<Ipv6Addr>)>,
}

/// The advertisement the router sends for the Mac's IPv6 network `adv`
/// after it advertised `prev`: the Mac's prefix and DNS servers; a prefix
/// or servers it no longer has with zero lifetimes; and when the Mac has
/// no IPv6 any more, a router lifetime of zero (RFC 4861 6.2.5). None
/// when there was and is nothing to advertise.
pub fn ra_for(adv: Option<&Advert>, prev: Option<&Advert>) -> Option<Ra> {
    if adv.is_none() && prev.is_none() {
        return None;
    }
    let mut ra = Ra {
        hop_limit: 64,
        lifetime: 0,
        mtu: None,
        prefixes: Vec::new(),
        rdnss: Vec::new(),
    };
    let pio = |a: &Advert, valid, preferred| Pio {
        prefix: prefix_of(a.up.addr, a.up.prefix),
        plen: a.up.prefix,
        onlink: true,
        autonomous: true,
        valid,
        preferred,
    };
    if let Some(a) = adv {
        ra.lifetime = ROUTER_LIFETIME;
        ra.mtu = Some(a.up.mtu);
        ra.prefixes.push(pio(a, PREFIX_VALID, PREFIX_PREFERRED));
        if !a.dns.is_empty() {
            ra.rdnss.push((RDNSS_LIFETIME, a.dns.clone()));
        }
    }
    if let Some(p) = prev {
        let old = pio(p, 0, 0);
        if !ra
            .prefixes
            .iter()
            .any(|x| (x.prefix, x.plen) == (old.prefix, old.plen))
        {
            ra.prefixes.push(old);
        }
        let gone: Vec<Ipv6Addr> = p
            .dns
            .iter()
            .filter(|d| adv.is_none_or(|a| !a.dns.contains(d)))
            .copied()
            .collect();
        if !gone.is_empty() {
            ra.rdnss.push((0, gone));
        }
    }
    Some(ra)
}

/// An RDNSS option (RFC 8106): type, length in 8-octet units, reserved,
/// lifetime, servers.
fn rdnss_option(lifetime: u32, servers: &[Ipv6Addr]) -> Vec<u8> {
    let mut o = vec![ND_OPT_RDNSS, (1 + 2 * servers.len()) as u8, 0, 0];
    o.extend_from_slice(&lifetime.to_be_bytes());
    for s in servers {
        o.extend_from_slice(&s.octets());
    }
    o
}

/// Lifetimes set at `now`, an address keeping when it was added.
fn relife(old: &Life, valid: u32, preferred: u32, now: u64) -> Life {
    Life {
        valid,
        preferred,
        created: old.created,
        stamp: now,
        deprecated: preferred == 0,
    }
}

/// `ndisc_router_discovery` on device `i` for advertisement `ra` from the
/// virtual router: the default route, the hop limit, the prefixes, the
/// MTU and the user options, each as the device's configuration allows.
pub fn receive_ra(d: &mut Devices, i: usize, ra: &Ra, now: u64, ev: &mut Vec<Event>) {
    let l = d.links[i].clone();
    if !ipv6conf::accept_ra(&l.conf6, Scope::Dev(l.index)) {
        return;
    }
    let router = router_ll();
    if conf(&l, "accept_ra_defrtr") != 0
        && !(ra.lifetime != 0 && (ra.lifetime as i32) < conf(&l, "accept_ra_min_lft"))
    {
        // `rt6_add_dflt_router`.
        let mut r = Route6 {
            index: l.index,
            dst: Ipv6Addr::UNSPECIFIED,
            plen: 0,
            gateway: Some(router),
            table: rt_table(&l, RT_TABLE_MAIN),
            proto: RTPROT_RA,
            kind: RTN_UNICAST,
            metric: conf(&l, "ra_defrtr_metric") as u32,
            expires: 0,
            hoplimit: ra.hop_limit,
        };
        if ra.lifetime == 0 {
            del_route(d, &r, ev);
        } else {
            r.expires = now + ra.lifetime as u64 * 1000;
            add_route(d, r, ev);
        }
    }
    if ra.hop_limit != 0 && conf(&l, "accept_ra_min_hop_limit") <= ra.hop_limit as i32 {
        d.links[i].conf6.put("hop_limit", ra.hop_limit as i32);
    }
    if conf(&l, "accept_ra_pinfo") != 0 {
        for p in &ra.prefixes {
            prefix_rcv(d, i, p, now, ev);
        }
    }
    if let Some(mtu) = ra.mtu
        && conf(&l, "accept_ra_mtu") != 0
        && (1280..=l.mtu).contains(&mtu)
    {
        d.links[i].conf6.put("mtu", mtu as i32);
    }
    for (lifetime, servers) in &ra.rdnss {
        ev.push(Event::UserOpt {
            index: l.index,
            opt: rdnss_option(*lifetime, servers),
            router,
        });
    }
}

/// `addrconf_prefix_rcv`: the on-link prefix's route, and with
/// autoconfiguration the device's address in it (and its temporary
/// addresses).
fn prefix_rcv(d: &mut Devices, i: usize, p: &Pio, now: u64, ev: &mut Vec<Event>) {
    let link_local = p.prefix.segments()[0] & 0xffc0 == 0xfe80;
    if p.plen > 128 || link_local || p.prefix.is_multicast() || p.preferred > p.valid {
        return;
    }
    let prefix = prefix_of(p.prefix, p.plen);
    let l = d.links[i].clone();
    if p.onlink {
        let expires = if p.valid == INFINITY {
            0
        } else {
            now + p.valid as u64 * 1000
        };
        let r = unicast(&l, prefix, p.plen, rt_table(&l, RT_TABLE_MAIN), expires);
        if p.valid == 0 {
            del_route(d, &r, ev);
        } else {
            add_route(d, r, ev);
        }
    }
    if p.autonomous && conf(&l, "autoconf") != 0 && p.plen == 64 {
        if let Some((ip, flags)) = address_in(d, i, prefix, false) {
            prefix_rcv_add_addr(d, i, ip, flags, p, now, ev);
        }
    }
    ev.push(Event::Prefix {
        index: l.index,
        prefix,
        plen: p.plen,
        flags: p.onlink as u8 | (p.autonomous as u8) << 1,
        valid: p.valid,
        preferred: p.preferred,
    });
}

/// `addrconf_prefix_rcv_add_addr`: a new address in the prefix, or the
/// existing one's lifetimes by RFC 4862's two-hour rule; then
/// `manage_tempaddrs`.
fn prefix_rcv_add_addr(
    d: &mut Devices,
    i: usize,
    ip: Ipv6Addr,
    flags: u32,
    p: &Pio,
    now: u64,
    ev: &mut Vec<Event>,
) {
    let (mut valid, mut preferred) = (p.valid, p.preferred);
    let existing = d.links[i].addrs.iter().position(|a| a.ip == IpAddr::V6(ip));
    let public = match existing {
        None if valid == 0 => return,
        None => {
            let a = Addr {
                ip: ip.into(),
                prefix: 64,
                life: Life::new(valid, preferred).unwrap(),
                flags: flags | IFA_F_OPTIMISTIC,
                dad_end: 0,
            };
            add_kernel(d, i, a, now, ev);
            let a = *d.links[i].addrs.iter().find(|x| x.ip == a.ip).unwrap();
            if conf(&d.links[i], "use_tempaddr") > 0 {
                create_temp(d, i, &a, now, ev);
            }
            return;
        }
        Some(k) => d.links[i].addrs[k],
    };
    let (stored, _) = public.life.left(now);
    let update = if valid > MIN_VALID_LIFETIME || valid > stored {
        true
    } else if stored <= MIN_VALID_LIFETIME {
        false
    } else {
        valid = MIN_VALID_LIFETIME;
        preferred = preferred.min(valid);
        true
    };
    if update {
        let k = existing.unwrap();
        d.links[i].addrs[k].life = relife(&public.life, valid, preferred, now);
        ev.push(Event::NewAddr(d.links[i].clone(), d.links[i].addrs[k]));
    } else {
        (valid, preferred) = public.life.left(now);
    }
    manage_temps(d, i, &public, valid, preferred, now, ev);
}

/// The virtual router on `eth0`: it answers the solicitation a device
/// sends when its link-local address completes DAD, advertises again
/// every MaxRtrAdvInterval and at once when the Mac's IPv6 network
/// changes, and its advertisements are received as `receive_ra` takes
/// them. `advert` is the Mac's IPv6 network, read only when an
/// advertisement could be received.
pub fn advertise(
    d: &mut Devices,
    advert: impl FnOnce() -> Option<Advert>,
    solicited: &[usize],
    now: u64,
    ev: &mut Vec<Event>,
) {
    let Some(i) = d.links.iter().position(|l| l.index == super::netif::ETH0) else {
        return;
    };
    let l = &d.links[i];
    let listening = l.ready6
        && l.carrier
        && l.addrs.iter().any(|a| {
            a.scope() == 253 && (a.flags & IFA_F_TENTATIVE == 0 || a.flags & IFA_F_OPTIMISTIC != 0)
        });
    if !listening {
        return;
    }
    let adv = advert();
    let solicit = solicited.contains(&i) && conf(l, "router_solicitations") != 0;
    let changed = adv.as_ref() != d.ra_seen.as_ref();
    let due = d.ra_next != 0 && now >= d.ra_next;
    if !(solicit || changed || due) {
        if d.ra_next == 0 {
            d.ra_next = now + RA_INTERVAL_MS;
        }
        return;
    }
    if let Some(ra) = ra_for(adv.as_ref(), d.ra_seen.as_ref()) {
        receive_ra(d, i, &ra, now, ev);
    }
    d.ra_seen = adv;
    d.ra_next = now + RA_INTERVAL_MS;
}

#[cfg(test)]
mod tests;
