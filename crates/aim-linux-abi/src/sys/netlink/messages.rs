//! Encoding links, addresses and routes.

use super::*;

// ---- messages ---------------------------------------------------------------

pub(in crate::sys) fn align(n: usize) -> usize {
    (n + 3) & !3
}

pub(in crate::sys) fn attr(out: &mut Vec<u8>, ty: u16, data: &[u8]) {
    out.extend_from_slice(&((4 + data.len()) as u16).to_le_bytes());
    out.extend_from_slice(&ty.to_le_bytes());
    out.extend_from_slice(data);
    out.resize(align(out.len()), 0);
}

pub(in crate::sys) fn nlmsg(ty: u16, flags: u16, seq: u32, portid: u32, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(16 + body.len());
    m.extend_from_slice(&((16 + body.len()) as u32).to_le_bytes());
    m.extend_from_slice(&ty.to_le_bytes());
    m.extend_from_slice(&flags.to_le_bytes());
    m.extend_from_slice(&seq.to_le_bytes());
    m.extend_from_slice(&portid.to_le_bytes());
    m.extend_from_slice(body);
    m
}

/// RTM_NEWLINK for `l`.
pub(super) fn link_msg(ty: u16, flags: u16, seq: u32, portid: u32, l: &Link) -> Vec<u8> {
    let live = l.live_flags();
    let mut b = vec![0u8, 0];
    b.extend_from_slice(&l.arphrd().to_le_bytes());
    b.extend_from_slice(&(l.index as i32).to_le_bytes());
    b.extend_from_slice(&live.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    let mut name = l.name.as_bytes().to_vec();
    name.push(0);
    attr(&mut b, IFLA_IFNAME, &name);
    attr(&mut b, IFLA_MTU, &l.mtu.to_le_bytes());
    attr(&mut b, IFLA_TXQLEN, &1000u32.to_le_bytes());
    // IF_OPER_UNKNOWN for the loopback, else UP or DOWN.
    let oper = if l.loopback() {
        0u8
    } else if live & netif::IFF_RUNNING != 0 {
        6
    } else {
        2
    };
    attr(&mut b, IFLA_OPERSTATE, &[oper]);
    attr(&mut b, IFLA_ADDRESS, &l.mac);
    let bcast = if l.loopback() { [0u8; 6] } else { [0xff; 6] };
    attr(&mut b, IFLA_BROADCAST, &bcast);
    nlmsg(ty, flags, seq, portid, &b)
}

fn ip_bytes(ip: &IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    }
}

/// RTM_NEWADDR or RTM_DELADDR for address `a` of `l`.
pub(super) fn addr_msg(ty: u16, flags: u16, seq: u32, portid: u32, l: &Link, a: &Addr) -> Vec<u8> {
    let family = if a.ip.is_ipv4() { 2u8 } else { 10 };
    let mut ifa_flags = a.flags;
    if a.life.permanent() {
        ifa_flags |= IFA_F_PERMANENT;
    }
    if a.life.deprecated {
        ifa_flags |= IFA_F_DEPRECATED;
    }
    let mut b = vec![family, a.prefix, ifa_flags as u8, a.scope()];
    b.extend_from_slice(&l.index.to_le_bytes());
    let ip = ip_bytes(&a.ip);
    attr(&mut b, IFA_ADDRESS, &ip);
    if a.ip.is_ipv4() {
        attr(&mut b, IFA_LOCAL, &ip);
        if let Some(bc) = a.broadcast().filter(|_| !l.loopback()) {
            attr(&mut b, IFA_BROADCAST, &bc.octets());
        }
        let mut label = l.name.as_bytes().to_vec();
        label.push(0);
        attr(&mut b, IFA_LABEL, &label);
    }
    // `put_cacheinfo`: the preferred and valid seconds left, and when it
    // was added and last set in hundredths of a second since boot.
    let (valid, preferred) = a.life.left(netif::now_ms());
    let mut ci = Vec::new();
    for v in [
        preferred,
        valid,
        (a.life.created / 10) as u32,
        (a.life.stamp / 10) as u32,
    ] {
        ci.extend_from_slice(&v.to_le_bytes());
    }
    attr(&mut b, IFA_CACHEINFO, &ci);
    attr(&mut b, IFA_FLAGS, &ifa_flags.to_le_bytes());
    nlmsg(ty, flags, seq, portid, &b)
}

/// RTM_NEWROUTE or RTM_DELROUTE for IPv6 route `r` (`rt6_fill_node`).
pub(super) fn route_msg(ty: u16, flags: u16, seq: u32, portid: u32, r: &Route6) -> Vec<u8> {
    let table = u8::try_from(r.table).unwrap_or(RT_TABLE_COMPAT);
    // struct rtmsg: family, dst_len, src_len, tos, table, protocol, scope
    // (universe for every IPv6 route), type, flags.
    let mut b = vec![10u8, r.plen, 0, 0, table, r.proto, 0, r.kind];
    b.extend_from_slice(&0u32.to_le_bytes());
    attr(&mut b, RTA_TABLE, &r.table.to_le_bytes());
    if r.plen > 0 {
        attr(&mut b, RTA_DST, &r.dst.octets());
    }
    if r.hoplimit != 0 {
        let mut m = Vec::new();
        attr(&mut m, RTAX_HOPLIMIT, &(r.hoplimit as u32).to_le_bytes());
        attr(&mut b, RTA_METRICS, &m);
    }
    attr(&mut b, RTA_PRIORITY, &r.metric.to_le_bytes());
    if let Some(g) = r.gateway {
        attr(&mut b, RTA_GATEWAY, &g.octets());
    }
    attr(&mut b, RTA_OIF, &r.index.to_le_bytes());
    // struct rta_cacheinfo; the expiry in USER_HZ.
    let left = if r.expires == 0 {
        0
    } else {
        (r.expires.saturating_sub(netif::now_ms()) / 10).min(i32::MAX as u64) as i32
    };
    let mut ci = vec![0u8; 32];
    ci[8..12].copy_from_slice(&left.to_le_bytes());
    attr(&mut b, RTA_CACHEINFO, &ci);
    attr(&mut b, RTA_PREF, &[0]);
    nlmsg(ty, flags, seq, portid, &b)
}

/// The attributes after a fixed header of `hdr` bytes in `body`.
pub(in crate::sys) fn attrs(body: &[u8], hdr: usize) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut at = hdr;
    while at + 4 <= body.len() {
        let len = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
        let ty = u16::from_le_bytes([body[at + 2], body[at + 3]]) & 0x3fff;
        if len < 4 || at + len > body.len() {
            break;
        }
        out.push((ty, &body[at + 4..at + len]));
        at += align(len);
    }
    out
}

pub(super) fn ip_of(family: u8, b: &[u8]) -> Option<IpAddr> {
    match (family, b.len()) {
        (2, 4) => Some(IpAddr::from(<[u8; 4]>::try_from(b).ok()?)),
        (10, 16) => Some(IpAddr::from(<[u8; 16]>::try_from(b).ok()?)),
        _ => None,
    }
}

pub(super) fn admin() -> Result<(), Errno> {
    if crate::sys::cred::capable(CAP_NET_ADMIN) {
        Ok(())
    } else {
        Err(EPERM)
    }
}
