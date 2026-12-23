//! Temporary addresses (RFC 8981).

use super::interface_id::reserved_iid;
use super::*;

/// `regen_advance`: how long before a temporary address's preferred
/// lifetime ends a new one is made.
fn regen_advance(l: &Link) -> u32 {
    (conf(l, "regen_max_retry") * conf(l, "dad_transmits")).max(0) as u32
}

/// The device's `desync_factor`, made once below `max_desync_factor`.
fn desync(d: &mut Devices, i: usize) -> u32 {
    let l = &d.links[i];
    let max =
        conf(l, "max_desync_factor").min(conf(l, "temp_prefered_lft") - regen_advance(l) as i32);
    if d.links[i].desync6 == 0 && max > 0 {
        d.links[i].desync6 = 1 + rand_u32() % max as u32;
    }
    d.links[i].desync6.saturating_sub(1)
}

fn rand_u32() -> u32 {
    // SAFETY: trivial.
    unsafe { libc::arc4random() }
}

pub(super) fn same64(a: &IpAddr, b: &IpAddr) -> bool {
    matches!((a, b), (IpAddr::V6(x), IpAddr::V6(y)) if prefix_of(*x, 64) == prefix_of(*y, 64))
}

/// `manage_tempaddrs`: the public address's new lifetimes extend its
/// temporary addresses' within TEMP_VALID_LIFETIME and
/// TEMP_PREFERRED_LIFETIME - DESYNC_FACTOR of their creation; one is made
/// when there is none.
pub(super) fn manage_temps(
    d: &mut Devices,
    i: usize,
    public: &Addr,
    valid: u32,
    preferred: u32,
    now: u64,
    ev: &mut Vec<Event>,
) {
    let desync = desync(d, i);
    let l = d.links[i].clone();
    let (temp_valid, temp_pref) = (conf(&l, "temp_valid_lft"), conf(&l, "temp_prefered_lft"));
    let mut any = false;
    let mut gone = Vec::new();
    for t in d.links[i]
        .addrs
        .iter_mut()
        .filter(|t| t.flags & IFA_F_TEMPORARY != 0 && same64(&t.ip, &public.ip))
    {
        any = true;
        let age = (now.saturating_sub(t.life.created) / 1000) as i64;
        let max_valid = (temp_valid as i64 - age).max(0) as u32;
        let max_pref = (temp_pref as i64 - desync as i64 - age).max(0) as u32;
        let v = valid.min(max_valid);
        let pr = preferred.min(max_pref).min(v);
        if v == 0 {
            gone.push(*t);
            continue;
        }
        t.life = relife(&t.life, v, pr, now);
        ev.push(Event::NewAddr(l.clone(), *t));
    }
    for t in gone {
        d.links[i].addrs.retain(|x| x.ip != t.ip);
        ev.push(Event::DelAddr(l.clone(), t));
        removed(d, &l, &t, ev);
    }
    if !any && conf(&l, "use_tempaddr") > 0 {
        create_temp(d, i, public, now, ev);
    }
}

/// `ipv6_create_tempaddr`: an address with a random interface identifier
/// (RFC 8981) in the public address's prefix, its lifetimes bounded by
/// the public address's and the temporary limits; none when its preferred
/// lifetime would not outlast `regen_advance`.
pub(super) fn create_temp(d: &mut Devices, i: usize, public: &Addr, now: u64, ev: &mut Vec<Event>) {
    let IpAddr::V6(p) = public.ip else { return };
    let desync = desync(d, i);
    let l = &d.links[i];
    let (pub_valid, pub_pref) = public.life.left(now);
    let valid = pub_valid.min(conf(l, "temp_valid_lft").max(0) as u32);
    let preferred = pub_pref
        .min((conf(l, "temp_prefered_lft") - desync as i32).max(0) as u32)
        .min(valid);
    if preferred <= regen_advance(l) {
        return;
    }
    let ip = loop {
        let mut iid = [0u8; 8];
        // SAFETY: filling our buffer.
        unsafe { libc::arc4random_buf(iid.as_mut_ptr().cast(), iid.len()) };
        let mut a = p.octets();
        a[8..].copy_from_slice(&iid);
        let ip = Ipv6Addr::from(a);
        if !reserved_iid(iid) && !l.addrs.iter().any(|x| x.ip == IpAddr::V6(ip)) {
            break ip;
        }
    };
    let a = Addr {
        ip: ip.into(),
        prefix: public.prefix,
        life: Life {
            valid,
            preferred,
            created: now,
            stamp: now,
            deprecated: false,
        },
        flags: IFA_F_TEMPORARY | (public.flags & IFA_F_OPTIMISTIC),
        dad_end: 0,
    };
    add_kernel(d, i, a, now, ev);
}

/// An address the kernel makes in a prefix (SLAAC, temporary): no prefix
/// route of its own, the PIO's route stands for the prefix.
pub(super) fn add_kernel(d: &mut Devices, i: usize, a: Addr, now: u64, ev: &mut Vec<Event>) {
    add_with(d, i, a, now, ev, false);
}

/// `addrconf_verify`'s regeneration: a temporary address within
/// `regen_advance` of the end of its preferred lifetime gets a successor
/// while the public address of its prefix is still preferred.
pub fn regenerate_temps(d: &mut Devices, now: u64, ev: &mut Vec<Event>) {
    for i in 0..d.links.len() {
        let l = d.links[i].clone();
        if conf(&l, "use_tempaddr") <= 0 {
            continue;
        }
        let advance = regen_advance(&l);
        let publics: Vec<Addr> = l
            .addrs
            .iter()
            .filter(|a| {
                a.ip.is_ipv6()
                    && a.flags & IFA_F_TEMPORARY == 0
                    && a.scope() == 0
                    && a.life.left(now).1 > 0
            })
            .copied()
            .collect();
        for public in publics {
            let temps: Vec<&Addr> = l
                .addrs
                .iter()
                .filter(|t| t.flags & IFA_F_TEMPORARY != 0 && same64(&t.ip, &public.ip))
                .collect();
            if !temps.is_empty() && temps.iter().all(|t| t.life.left(now).1 <= advance) {
                create_temp(d, i, &public, now, ev);
            }
        }
    }
}
