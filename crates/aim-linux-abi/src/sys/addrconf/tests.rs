use super::interface_id::reserved_iid;
use super::*;

#[test]
fn sha1_transform_is_one_compression() {
    // SHA-1 of "abc" is one compression of its padded block.
    let mut block = [0u8; 64];
    block[..3].copy_from_slice(b"abc");
    block[3] = 0x80;
    block[63] = 24;
    assert_eq!(
        sha1_transform(&block),
        [0xa9993e36, 0x4706816a, 0xba3e2571, 0x7850c26c, 0x9cd0d89d]
    );
}

#[test]
fn link_local_identifiers() {
    let mac = [0x02, 0x61, 0x69, 0x6d, 0x00, 0x02];
    assert_eq!(
        eui64(&mac),
        [0x00, 0x61, 0x69, 0xff, 0xfe, 0x6d, 0x00, 0x02]
    );
    let fe80: Ipv6Addr = "fe80::".parse().unwrap();
    let secret: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let a = stable_address(fe80, &mac, secret, 0).unwrap();
    // Stable: the same inputs give the same address; another secret,
    // prefix or DAD count another.
    assert_eq!(stable_address(fe80, &mac, secret, 0), Some(a));
    assert_eq!(prefix_of(a, 64), fe80);
    assert_ne!(
        stable_address(fe80, &mac, "::2".parse().unwrap(), 0),
        Some(a)
    );
    assert_ne!(stable_address(fe80, &mac, secret, 1), Some(a));
    let p: Ipv6Addr = "2001:db8:1:2::".parse().unwrap();
    assert_eq!(
        prefix_of(stable_address(p, &mac, secret, 0).unwrap(), 64),
        p
    );
    assert!(reserved_iid([0; 8]));
    assert!(reserved_iid([
        0xfd, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80
    ]));
    assert!(!reserved_iid(eui64(&mac)));
}

#[test]
fn prefixes() {
    let a: Ipv6Addr = "2001:db8:1:2:3:4:5:6".parse().unwrap();
    assert_eq!(
        prefix_of(a, 64),
        "2001:db8:1:2::".parse::<Ipv6Addr>().unwrap()
    );
    assert_eq!(prefix_of(a, 0), Ipv6Addr::UNSPECIFIED);
    assert_eq!(prefix_of(a, 128), a);
}

#[test]
fn routes_round_trip() {
    let r = Route6 {
        index: 2,
        dst: "::".parse().unwrap(),
        plen: 0,
        gateway: Some("fe80::61:69ff:fe6d:1".parse().unwrap()),
        table: 1002,
        proto: RTPROT_RA,
        kind: RTN_UNICAST,
        metric: 1024,
        expires: 12345,
        hoplimit: 64,
    };
    let line = r.line();
    let w: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(w[0], "route6");
    assert_eq!(Route6::parse(&w[1..]), Some(r));
}

fn mac_network(addr: &str) -> Advert {
    Advert {
        up: super::super::uplink::Uplink6 {
            index: 7,
            addr: addr.parse().unwrap(),
            temporary: None,
            prefix: 64,
            gateway: "fe80::1".parse().unwrap(),
            mtu: 1500,
        },
        dns: vec!["2001:db8::53".parse().unwrap()],
    }
}

/// eth0 up, with carrier and no DAD, configured at `t`.
fn ready_eth0(t: u64) -> (Devices, Vec<usize>) {
    let mut d = super::super::netif::boot_devices();
    let e = &mut d.links[1];
    e.flags |= IFF_UP;
    e.carrier = true;
    e.conf6.put("dad_transmits", 0);
    e.conf6.put("use_tempaddr", 2);
    let mut ev = Vec::new();
    let solicited = reconcile(&mut d, t, &mut ev);
    (d, solicited)
}

fn v6(l: &Link) -> Vec<Addr> {
    l.addrs.iter().filter(|a| a.ip.is_ipv6()).copied().collect()
}

/// The virtual router answers eth0's solicitation: a default route via
/// its link-local address, the prefix's route, a SLAAC and a
/// temporary address, and the RDNSS option for userspace.
#[test]
fn a_solicited_advertisement_provisions_eth0() {
    let t = 1_000_000;
    let (mut d, solicited) = ready_eth0(t);
    assert_eq!(solicited, [1]);
    assert_eq!(v6(&d.links[1]).len(), 1);
    let mut ev = Vec::new();
    let adv = mac_network("2001:db8:1:2::5");
    advertise(&mut d, || Some(adv.clone()), &solicited, t, &mut ev);
    let default = d
        .routes6
        .iter()
        .find(|r| r.plen == 0)
        .expect("a default route");
    assert_eq!(default.gateway, Some(router_ll()));
    assert_eq!(
        (default.proto, default.metric, default.hoplimit),
        (RTPROT_RA, 1024, 64)
    );
    assert_eq!(default.expires, t + 1_800_000);
    assert!(d.routes6.iter().any(|r| r.plen == 64
        && r.dst == "2001:db8:1:2::".parse::<Ipv6Addr>().unwrap()
        && r.expires != 0));
    let addrs = v6(&d.links[1]);
    let slaac = addrs
        .iter()
        .find(|a| a.ip == "2001:db8:1:2:61:69ff:fe6d:2".parse::<IpAddr>().unwrap())
        .expect("the EUI-64 SLAAC address");
    assert!(!slaac.life.permanent() && slaac.flags & IFA_F_TEMPORARY == 0);
    let temp = addrs
        .iter()
        .find(|a| a.flags & IFA_F_TEMPORARY != 0)
        .expect("a temporary address");
    assert!(same64(&temp.ip, &slaac.ip));
    assert!(temp.life.left(t).1 <= 86400 && temp.life.left(t).0 <= 604800);
    assert!(
        ev.iter()
            .any(|e| matches!(e, Event::UserOpt { opt, .. } if opt[0] == ND_OPT_RDNSS))
    );
    assert!(ev.iter().any(|e| matches!(
        e,
        Event::Prefix {
            plen: 64,
            flags: 3,
            ..
        }
    )));
    // Nothing new: no advertisement until MaxRtrAdvInterval.
    let mut ev = Vec::new();
    advertise(&mut d, || Some(adv.clone()), &[], t + 1000, &mut ev);
    assert!(ev.is_empty());
}

/// The Mac moves to another IPv6 network: the old prefix is
/// deprecated with two hours left (RFC 4862 5.5.3 e)); the Mac losing
/// IPv6 takes the default route away.
#[test]
fn the_router_follows_the_macs_ipv6() {
    let t = 1_000_000;
    let (mut d, solicited) = ready_eth0(t);
    let mut ev = Vec::new();
    advertise(
        &mut d,
        || Some(mac_network("2001:db8:1:2::5")),
        &solicited,
        t,
        &mut ev,
    );
    advertise(
        &mut d,
        || Some(mac_network("2001:db8:9:9::5")),
        &[],
        t + 5000,
        &mut ev,
    );
    let old: IpAddr = "2001:db8:1:2:61:69ff:fe6d:2".parse().unwrap();
    let a = d.links[1].addrs.iter().find(|a| a.ip == old).unwrap();
    assert_eq!(a.life.left(t + 5000), (MIN_VALID_LIFETIME, 0));
    assert!(a.life.deprecated);
    assert!(
        d.links[1]
            .addrs
            .iter()
            .any(|a| a.ip == "2001:db8:9:9:61:69ff:fe6d:2".parse::<IpAddr>().unwrap())
    );
    assert!(
        !d.routes6
            .iter()
            .any(|r| r.dst == "2001:db8:1:2::".parse::<Ipv6Addr>().unwrap())
    );
    advertise(&mut d, || None, &[], t + 9000, &mut ev);
    assert!(!d.routes6.iter().any(|r| r.plen == 0));
    assert!(d.ra_seen.is_none());
}

/// A router lifetime below `accept_ra_min_lft` adds no default route;
/// without `accept_ra` nothing is taken.
#[test]
fn devices_choose_what_they_take() {
    let t = 1_000_000;
    let (mut d, solicited) = ready_eth0(t);
    d.links[1].conf6.put("accept_ra_min_lft", 3600);
    let mut ev = Vec::new();
    advertise(
        &mut d,
        || Some(mac_network("2001:db8:1:2::5")),
        &solicited,
        t,
        &mut ev,
    );
    assert!(!d.routes6.iter().any(|r| r.plen == 0));
    assert!(d.routes6.iter().any(|r| r.plen == 64 && r.expires != 0));
    let (mut d, solicited) = ready_eth0(t);
    d.links[1].conf6.put("accept_ra", 0);
    advertise(
        &mut d,
        || Some(mac_network("2001:db8:1:2::5")),
        &solicited,
        t,
        &mut ev,
    );
    assert_eq!(v6(&d.links[1]).len(), 1);
}

#[test]
fn rdnss_options() {
    let o = rdnss_option(1800, &["2001:db8::53".parse().unwrap()]);
    assert_eq!(o.len(), 24);
    assert_eq!(&o[..8], &[25, 3, 0, 0, 0, 0, 0x07, 0x08]);
    assert_eq!(
        router_ll(),
        "fe80::61:69ff:fe6d:1".parse::<Ipv6Addr>().unwrap()
    );
}
