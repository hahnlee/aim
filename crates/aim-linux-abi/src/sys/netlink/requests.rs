//! Answering rtnetlink requests.

use super::messages::ip_of;
use super::*;

/// Handle one request; its replies (and, for a dump, NLMSG_DONE) go to
/// `out`. Returns the errno to report (0: success).
pub(super) fn request(
    ty: u16,
    flags: u16,
    seq: u32,
    portid: u32,
    body: &[u8],
    out: &mut Vec<Vec<u8>>,
) -> Errno {
    let multi = NLM_F_MULTI;
    let dump = flags & NLM_F_DUMP == NLM_F_DUMP;
    let r: Result<(), Errno> = match ty {
        RTM_GETLINK if dump => {
            for l in netif::links() {
                out.push(link_msg(RTM_NEWLINK, multi, seq, portid, &l));
            }
            Ok(())
        }
        RTM_GETLINK => {
            let index = body
                .get(4..8)
                .map_or(0, |b| i32::from_le_bytes(b.try_into().unwrap()));
            let name = attrs(body, 16)
                .into_iter()
                .find(|(t, _)| *t == IFLA_IFNAME)
                .map(|(_, v)| {
                    String::from_utf8_lossy(v)
                        .trim_end_matches('\0')
                        .to_string()
                });
            let l = if index > 0 {
                netif::by_index(index as u32)
            } else {
                name.and_then(|n| netif::by_name(&n))
            };
            match l {
                Some(l) => {
                    out.push(link_msg(RTM_NEWLINK, 0, seq, portid, &l));
                    Ok(())
                }
                None => Err(ENODEV),
            }
        }
        RTM_GETADDR if dump => {
            let family = body.first().copied().unwrap_or(0);
            let index = body
                .get(4..8)
                .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
            for l in netif::links() {
                if index != 0 && l.index != index {
                    continue;
                }
                for a in &l.addrs {
                    let f = if a.ip.is_ipv4() { 2 } else { 10 };
                    if family == 0 || family == f {
                        out.push(addr_msg(RTM_NEWADDR, multi, seq, portid, &l, a));
                    }
                }
            }
            Ok(())
        }
        RTM_GETROUTE if dump => {
            // The IPv6 table; there is no IPv4 one (netd's routes are its
            // bookkeeping).
            if matches!(body.first(), None | Some(0) | Some(10)) {
                for r in netif::routes6() {
                    out.push(route_msg(RTM_NEWROUTE, multi, seq, portid, &r));
                }
            }
            Ok(())
        }
        RTM_GETNEIGH | RTM_GETRULE if dump => Ok(()),
        RTM_NEWLINK | RTM_SETLINK => admin().and_then(|()| {
            if body.len() < 16 {
                return Err(EINVAL);
            }
            let index = i32::from_le_bytes(body[4..8].try_into().unwrap());
            let fl = u32::from_le_bytes(body[8..12].try_into().unwrap());
            // A zero ifi_change with flags sets them all; with none, none.
            let change = match u32::from_le_bytes(body[12..16].try_into().unwrap()) {
                0 if fl != 0 => u32::MAX,
                c => c,
            };
            let a = attrs(body, 16);
            let mtu = a
                .iter()
                .find(|(t, _)| *t == IFLA_MTU)
                .and_then(|(_, v)| Some(u32::from_le_bytes((*v).try_into().ok()?)));
            let l = if index > 0 {
                netif::by_index(index as u32)
            } else {
                a.iter()
                    .find(|(t, _)| *t == IFLA_IFNAME)
                    .and_then(|(_, v)| {
                        netif::by_name(String::from_utf8_lossy(v).trim_end_matches('\0'))
                    })
            };
            match l {
                // Creating links (a new index or kind) is not offered.
                Some(l) => netif::change_link(l.index, change, fl, mtu),
                None if ty == RTM_NEWLINK => Err(EOPNOTSUPP),
                None => Err(ENODEV),
            }
        }),
        RTM_DELLINK => admin().and(Err(EOPNOTSUPP)),
        RTM_NEWADDR | RTM_DELADDR => admin().and_then(|()| {
            if body.len() < 8 {
                return Err(EINVAL);
            }
            let (family, prefix) = (body[0], body[1]);
            let index = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let a = attrs(body, 8);
            // IFA_LOCAL is the address; IFA_ADDRESS alone for IPv6.
            let ip = a
                .iter()
                .find(|(t, _)| *t == IFA_LOCAL)
                .or_else(|| a.iter().find(|(t, _)| *t == IFA_ADDRESS))
                .and_then(|(_, v)| ip_of(family, v))
                .ok_or(EINVAL)?;
            if ty == RTM_NEWADDR {
                let replace = flags & NLM_F_REPLACE != 0 && flags & NLM_F_EXCL == 0;
                // IFA_CACHEINFO's preferred and valid lifetimes, else
                // permanent (`rtm_to_ifaddr`).
                let life = match a.iter().find(|(t, _)| *t == IFA_CACHEINFO) {
                    Some((_, v)) if v.len() >= 8 => {
                        let word = |i: usize| u32::from_le_bytes(v[i..i + 4].try_into().unwrap());
                        netif::Life::new(word(4), word(0))?
                    }
                    Some(_) => return Err(EINVAL),
                    None => netif::Life::new(netif::INFINITY, netif::INFINITY)?,
                };
                // ifa_flags, or IFA_FLAGS's 32 bits.
                let flags = a
                    .iter()
                    .find(|(t, _)| *t == IFA_FLAGS)
                    .and_then(|(_, v)| Some(u32::from_le_bytes((*v).try_into().ok()?)))
                    .unwrap_or(body[2] as u32);
                netif::add_addr(
                    index,
                    Addr {
                        ip,
                        prefix,
                        life,
                        flags,
                        dad_end: 0,
                    },
                    replace,
                )
            } else {
                netif::del_addr(index, ip, (prefix != 0).then_some(prefix))
            }
        }),
        _ => Err(EOPNOTSUPP),
    };
    match r {
        Ok(()) if dump => {
            out.push(nlmsg(NLMSG_DONE, multi, seq, portid, &0i32.to_le_bytes()));
            0
        }
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// A uevent a process sent to the kernel (`uevent_net_rcv`): with
/// CAP_SYS_ADMIN, the kernel announces it as its own, with the next
/// sequence number appended and the sender's credentials.
pub(super) fn inject(body: &[u8], cred: [u32; 3]) -> Errno {
    if !crate::sys::cred::capable(CAP_SYS_ADMIN) {
        return EPERM;
    }
    let seqnum = format!("SEQNUM={}", crate::sys::uevent::next_seqnum());
    if body.len() + seqnum.len() > UEVENT_BUFFER_SIZE {
        return EINVAL;
    }
    let msg = [body, seqnum.as_bytes()].concat();
    broadcast(NETLINK_KOBJECT_UEVENT, &[(1, msg)], (0, cred), None);
    0
}
