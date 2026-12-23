use super::*;

#[test]
fn proc_dev_maps_host_counters_without_truncation() {
    let mut data: libc::if_msghdr2 = unsafe { std::mem::zeroed() };
    data.ifm_data.ifi_ibytes = 1 << 40;
    data.ifm_data.ifi_ipackets = 2;
    data.ifm_data.ifi_ierrors = 3;
    data.ifm_data.ifi_iqdrops = 4;
    data.ifm_data.ifi_imcasts = 8;
    data.ifm_data.ifi_obytes = (1 << 40) + 9;
    data.ifm_data.ifi_opackets = 10;
    data.ifm_data.ifi_oerrors = 11;
    data.ifm_snd_drops = 12;
    data.ifm_data.ifi_collisions = 14;
    data.ifm_msglen = std::mem::size_of_val(&data) as u16;
    data.ifm_version = libc::RTM_VERSION as u8;
    data.ifm_type = libc::RTM_IFINFO2 as u8;
    data.ifm_index = 1;
    // SAFETY: a byte view of our initialized routing-message header.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&data as *const libc::if_msghdr2).cast::<u8>(),
            std::mem::size_of_val(&data),
        )
    };
    assert_eq!(counters_from_iflist(bytes, 1), Ok(dev_counters(&data)));
    assert_eq!(counters_from_iflist(bytes, 2), Ok([0; 16]));
    assert_eq!(counters_from_iflist(&bytes[..3], 1), Err(crate::errno::EIO));
    assert_eq!(
        counters_from_iflist(&bytes[..bytes.len() - 1], 1),
        Err(crate::errno::EIO)
    );
    assert_eq!(counters_from_iflist(&[0; 4], 1), Err(crate::errno::EIO));
    assert_eq!(
        dev_counters(&data),
        [
            1 << 40,
            2,
            3,
            4,
            0,
            0,
            0,
            8,
            (1 << 40) + 9,
            10,
            11,
            12,
            0,
            14,
            0,
            0
        ]
    );
    assert_eq!(host_counters(0), Ok([0; 16]));
    assert_eq!(host_counters(u16::MAX as u32), Ok([0; 16]));
}

#[test]
fn proc_dev_has_linux_field_widths() {
    assert_eq!(
        dev_line("lo", [0; 16]),
        "    lo:       0       0    0    0    0     0          0         0        0       0    0    0    0     0       0          0\n"
    );
    // Widths are minima, including for names and 64-bit totals.
    let line = dev_line("long-interface", [u64::MAX; 16]);
    assert!(line.starts_with("long-interface: "));
    assert_eq!(line.split_whitespace().count(), 17);
    assert_eq!(line.matches("18446744073709551615").count(), 16);
}

#[test]
fn proc_dev_reads_live_loopback_counters() {
    let lo = uplink::host_index("lo0");
    assert_ne!(lo, 0);
    let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let before = host_counters(lo).unwrap();
    // Darwin may round the exported byte totals to KiB.
    sender
        .send_to(&[0; 4096], receiver.local_addr().unwrap())
        .unwrap();
    assert_eq!(receiver.recv(&mut [0; 4096]).unwrap(), 4096);
    let after = host_counters(lo).unwrap();
    assert!(after[0] >= before[0] + 4096 && after[8] >= before[8] + 4096);
    assert!(after[1] > before[1] && after[9] > before[9]);
}

#[test]
fn state_round_trips() {
    let mut d = boot_devices();
    d.links[1].flags |= IFF_UP;
    d.links[1]
        .addrs
        .push(Addr::new("192.168.1.20".parse().unwrap(), 24));
    d.links[1].conf6.put("use_tempaddr", 2);
    d.links[1].conf6.secret = Some("2001:db8::7".parse().unwrap());
    d.all.put("forwarding", 1);
    d.dflt.put("accept_ra", 2);
    assert_eq!(parse(&serialize(&d, &None)).unwrap(), (d.clone(), None));
    let up = Some(Uplink {
        index: 4,
        addr: "192.168.1.20".parse().unwrap(),
        prefix: 24,
        gateway: "192.168.1.1".parse().unwrap(),
        mtu: 1500,
    });
    d.links[1].carrier = true;
    assert_eq!(parse(&serialize(&d, &up)).unwrap(), (d, up));
}

/// `set_ifa_lifetime` and `check_lifetime`: a lease's address is
/// deprecated when its preferred lifetime runs out and goes when its
/// valid one does; the state keeps them.
#[test]
fn address_lifetimes_count_down_and_expire() {
    assert_eq!(Life::new(0, 0), Err(EINVAL));
    assert_eq!(Life::new(60, 120), Err(EINVAL));
    assert!(Life::new(INFINITY, 0).unwrap().deprecated);
    let mut a = Addr::new("192.168.1.20".parse().unwrap(), 24);
    a.life = Life::new(3600, 1800).unwrap();
    let t = a.life.stamp;
    assert!(!a.life.permanent());
    assert_eq!(a.life.left(t + 600_000), (3000, 1200));
    assert_eq!(a.life.left(t + 2_000_000), (1600, 0));
    let mut d = boot_devices();
    d.links[1].addrs.push(a);
    assert_eq!(parse(&serialize(&d, &None)).unwrap().0, d);
    let mut ev = Vec::new();
    expire(&mut d, t + 1_000_000, &mut ev);
    assert!(ev.is_empty());
    expire(&mut d, t + 1_800_000, &mut ev);
    assert!(matches!(&ev[..], [Event::NewAddr(_, x)] if x.life.deprecated));
    expire(&mut d, t + 1_900_000, &mut ev);
    assert_eq!(ev.len(), 1);
    expire(&mut d, t + 3_600_000, &mut ev);
    assert!(matches!(&ev[1..], [Event::DelAddr(_, x)] if x.ip == a.ip));
    assert!(d.links[1].addrs.is_empty());
    // The loopback's are permanent.
    assert_eq!(d.links[0].addrs.len(), 2);
}

#[test]
fn carrier_follows_the_macs_network() {
    let up = |a: &str| {
        Some(Uplink {
            index: 4,
            addr: a.parse().unwrap(),
            prefix: 24,
            gateway: "192.168.1.1".parse().unwrap(),
            mtu: 1500,
        })
    };
    let flags = |ev: &[Event]| -> Vec<u32> {
        ev.iter()
            .map(|e| match e {
                Event::Link(l) => l.live_flags() & (IFF_RUNNING | IFF_LOWER_UP),
                _ => panic!("{e:?}"),
            })
            .collect()
    };
    let on = IFF_RUNNING | IFF_LOWER_UP;
    let mut l = boot_links();
    let mut ev = Vec::new();
    // Down: carrier changes silently.
    assert!(follow_uplink(&mut l, &None, &up("192.168.1.20"), &mut ev));
    assert!(ev.is_empty() && l[1].carrier && l[0].carrier);
    l[1].flags |= IFF_UP;
    // Up: lost, back, and lost and back for another network.
    let was = up("192.168.1.20");
    assert!(!follow_uplink(&mut l, &was, &was.clone(), &mut ev));
    assert!(follow_uplink(&mut l, &was, &None, &mut ev));
    assert_eq!(flags(&ev), [0]);
    ev.clear();
    assert!(follow_uplink(&mut l, &None, &was, &mut ev));
    assert_eq!(flags(&ev), [on]);
    ev.clear();
    assert!(follow_uplink(&mut l, &was, &up("10.0.0.5"), &mut ev));
    assert_eq!(flags(&ev), [0, on]);
    assert!(l[1].carrier);
}

#[test]
fn scopes_and_broadcast() {
    let a = |s: &str, p| Addr::new(s.parse().unwrap(), p);
    assert_eq!(a("127.0.0.1", 8).scope(), 254);
    assert_eq!(a("fe80::1", 64).scope(), 253);
    assert_eq!(a("10.1.2.3", 8).scope(), 0);
    assert_eq!(
        a("192.168.1.20", 24).broadcast(),
        Some(Ipv4Addr::new(192, 168, 1, 255))
    );
    assert_eq!(a("10.0.0.1", 32).broadcast(), None);
}

#[test]
fn masks() {
    assert_eq!(prefix_mask(24), Ipv4Addr::new(255, 255, 255, 0));
    assert_eq!(prefix_mask(0), Ipv4Addr::UNSPECIFIED);
    assert_eq!(classful(Ipv4Addr::new(172, 30, 1, 5)), 16);
}
