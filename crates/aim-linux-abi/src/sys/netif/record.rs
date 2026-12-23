//! The devices' state as processes share it.

use super::*;

pub(super) fn serialize(d: &Devices, up: &Option<Uplink>) -> String {
    let mut s = String::new();
    if let Some(u) = up {
        s += &format!(
            "uplink {} {}/{} {} {}\n",
            u.index, u.addr, u.prefix, u.gateway, u.mtu
        );
    }
    s += &d.all.lines("all");
    s += &d.dflt.lines("default");
    for l in &d.links {
        s += &format!(
            "link {} {} {:x} {} {}\n",
            l.index,
            l.name,
            l.flags,
            l.mtu,
            mac_text(&l.mac)
        );
        for a in &l.addrs {
            let t = &a.life;
            s += &format!(
                "addr {} {}/{} {} {} {} {} {} {:x} {}\n",
                l.index,
                a.ip,
                a.prefix,
                t.valid,
                t.preferred,
                t.created,
                t.stamp,
                t.deprecated as u8,
                a.flags,
                a.dad_end
            );
        }
        s += &l.conf6.lines(&l.index.to_string());
        if l.ready6 {
            s += &format!("ready6 {}\n", l.index);
        }
        if l.desync6 != 0 {
            s += &format!("desync6 {} {}\n", l.index, l.desync6);
        }
    }
    for r in &d.routes6 {
        s += &r.line();
    }
    if let Some(a) = &d.ra_seen {
        s += &a.line();
    }
    if d.ra_next != 0 {
        s += &format!("ra_next {}\n", d.ra_next);
    }
    s
}

/// The devices and the Mac's network they last saw.
pub(super) fn parse(text: &str) -> Option<(Devices, Option<Uplink>)> {
    let mut d = Devices::default();
    let mut up = None;
    for line in text.lines() {
        let w: Vec<&str> = line.split(' ').collect();
        match w.as_slice() {
            ["uplink", index, addr, gateway, mtu] => {
                let (a, p) = addr.split_once('/')?;
                up = Some(Uplink {
                    index: index.parse().ok()?,
                    addr: a.parse().ok()?,
                    prefix: p.parse().ok()?,
                    gateway: gateway.parse().ok()?,
                    mtu: mtu.parse().ok()?,
                });
            }
            ["link", index, name, flags, mtu, mac] => {
                let mut m = [0u8; 6];
                for (i, b) in mac.split(':').enumerate() {
                    *m.get_mut(i)? = u8::from_str_radix(b, 16).ok()?;
                }
                d.links.push(Link {
                    index: index.parse().ok()?,
                    name: name.to_string(),
                    flags: u32::from_str_radix(flags, 16).ok()?,
                    mtu: mtu.parse().ok()?,
                    mac: m,
                    addrs: Vec::new(),
                    carrier: false,
                    conf6: Conf6::default(),
                    ready6: false,
                    desync6: 0,
                });
            }
            ["desync6", index, v] => {
                let index: u32 = index.parse().ok()?;
                d.links.iter_mut().find(|l| l.index == index)?.desync6 = v.parse().ok()?;
            }
            ["uplink6", rest @ ..] => d.ra_seen = Some(uplink::Advert::parse(rest)?),
            ["ra_next", t] => d.ra_next = t.parse().ok()?,
            ["ready6", index] => {
                let index: u32 = index.parse().ok()?;
                d.links.iter_mut().find(|l| l.index == index)?.ready6 = true;
            }
            ["route6", rest @ ..] => d.routes6.push(Route6::parse(rest)?),
            ["conf6", scope, key, value] => {
                let v = value.parse().ok()?;
                conf_of(&mut d, scope)?.put(key, v);
            }
            ["secret6", scope, secret] => {
                conf_of(&mut d, scope)?.secret = Some(secret.parse().ok()?)
            }
            [
                "addr",
                index,
                addr,
                valid,
                preferred,
                created,
                stamp,
                deprecated,
                flags,
                dad_end,
            ] => {
                let (ip, prefix) = addr.split_once('/')?;
                let index: u32 = index.parse().ok()?;
                d.links
                    .iter_mut()
                    .find(|l| l.index == index)?
                    .addrs
                    .push(Addr {
                        ip: ip.parse().ok()?,
                        prefix: prefix.parse().ok()?,
                        life: Life {
                            valid: valid.parse().ok()?,
                            preferred: preferred.parse().ok()?,
                            created: created.parse().ok()?,
                            stamp: stamp.parse().ok()?,
                            deprecated: *deprecated == "1",
                        },
                        flags: u32::from_str_radix(flags, 16).ok()?,
                        dad_end: dad_end.parse().ok()?,
                    });
            }
            _ => return None,
        }
    }
    for l in &mut d.links {
        l.carrier = l.loopback() || up.is_some();
    }
    Some((d, up))
}
