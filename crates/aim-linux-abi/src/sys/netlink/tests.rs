use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

fn usersock() -> (OwnedFd, Socket) {
    let (fd, s) = socket(2, NETLINK_USERSOCK).unwrap();
    // SAFETY: socket returned a new descriptor owned by this test.
    (unsafe { OwnedFd::from_raw_fd(fd) }, s)
}

#[test]
fn user_unicast_preserves_payload_and_metadata_and_checks_peer() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::netlink::tests::user_unicast_preserves_payload_and_metadata_and_checks_peer",
    ) {
        return;
    }
    let (_view, _) = crate::vfs::test_view();
    let (a, sa) = usersock();
    let (b, sb) = usersock();
    let (c, sc) = usersock();
    let aid = sa.portid.load(Ordering::Relaxed);
    let bid = sb.portid.load(Ordering::Relaxed);
    let cid = sc.portid.load(Ordering::Relaxed);
    let from = (aid, [123, 456, 789]);
    assert_eq!(connect(&sb, Some((aid, 0))), 0);
    assert_eq!(
        send_user(a.as_raw_fd(), NETLINK_USERSOCK, bid, 0, from, b"opaque", 0),
        Ok(())
    );
    let mut buf = [0u8; META + 6];
    // SAFETY: receiving into a live local buffer on our socket.
    assert_eq!(
        unsafe { libc::recv(b.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) },
        buf.len() as isize
    );
    assert_eq!(&buf[META..], b"opaque");
    assert_eq!(
        parse_meta(buf[..META].try_into().unwrap()),
        (sockaddr_nl(aid, 0), from.1)
    );
    assert_eq!(
        send_user(
            c.as_raw_fd(),
            NETLINK_USERSOCK,
            bid,
            0,
            (cid, [0; 3]),
            b"x",
            0
        ),
        Err(ECONNREFUSED)
    );
    assert_eq!(connect(&sb, None), 0);
    assert_eq!(
        send_user(
            c.as_raw_fd(),
            NETLINK_USERSOCK,
            bid,
            0,
            (cid, [0; 3]),
            b"x",
            0
        ),
        Ok(())
    );
    assert_eq!(
        send_user(a.as_raw_fd(), NETLINK_GENERIC, bid, 0, from, b"x", 0),
        Err(ECONNREFUSED)
    );
    drop(b);
    assert_eq!(
        send_user(a.as_raw_fd(), NETLINK_USERSOCK, bid, 0, from, b"x", 0),
        Err(ECONNREFUSED)
    );
}

#[test]
fn connected_destination_is_shared_by_adoption_and_fork_state() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::netlink::tests::connected_destination_is_shared_by_adoption_and_fork_state",
    ) {
        return;
    }
    let (_view, _) = crate::vfs::test_view();
    let (_fd, s) = usersock();
    assert_eq!(connect(&s, Some((123, 0b1100))), 0);
    assert_eq!(peer_name(&s), Ok(sockaddr_nl(123, 4)));
    let mut w = super::super::fork_state::Writer::default();
    s.save(&mut w);
    let bytes = w.into_bytes();
    let copy = Socket::load(&mut super::super::fork_state::Reader::new(&bytes));
    assert_eq!(peer_name(&copy), Ok(sockaddr_nl(123, 4)));
    assert_eq!(connect(&copy, Some((456, 0))), 0);
    assert_eq!(peer_name(&s), Ok(sockaddr_nl(456, 0)));
    let mut adopted = adopt(s.path.lock().unwrap().file_name().unwrap()).unwrap();
    assert_eq!(peer_name(&adopted), Ok(sockaddr_nl(456, 0)));
    assert_eq!(connect(&adopted, None), 0);
    assert_eq!(peer_name(&s), Ok(sockaddr_nl(0, 0)));
    adopted.owner = 0;
}

#[test]
fn full_user_queue_reports_eagain() {
    if super::super::fdtab::isolated_kernel_test(
        "sys::netlink::tests::full_user_queue_reports_eagain",
    ) {
        return;
    }
    let (_view, _) = crate::vfs::test_view();
    let (a, sa) = usersock();
    let (_b, sb) = usersock();
    let from = (sa.portid.load(Ordering::Relaxed), [0; 3]);
    let bid = sb.portid.load(Ordering::Relaxed);
    let mut result = Ok(());
    for _ in 0..4096 {
        result = send_user(
            a.as_raw_fd(),
            NETLINK_USERSOCK,
            bid,
            0,
            from,
            &[0; 1024],
            libc::MSG_DONTWAIT,
        );
        if result.is_err() {
            break;
        }
    }
    assert_eq!(result, Err(errno::EAGAIN));
}

#[test]
fn attributes_round_trip() {
    let mut b = vec![0u8; 8];
    attr(&mut b, IFA_ADDRESS, &[10, 0, 0, 1]);
    attr(&mut b, IFA_LABEL, b"eth0\0");
    let a = attrs(&b, 8);
    assert_eq!(
        a,
        vec![
            (IFA_ADDRESS, &[10u8, 0, 0, 1][..]),
            (IFA_LABEL, &b"eth0\0"[..])
        ]
    );
}

#[test]
fn address_message_layout() {
    let l = Link {
        index: 2,
        name: "eth0".into(),
        flags: netif::IFF_UP,
        mtu: 1500,
        mac: netif::ETH0_MAC,
        addrs: Vec::new(),
        carrier: true,
        conf6: Default::default(),
        ready6: false,
        desync6: 0,
    };
    let a = Addr::new("192.168.1.20".parse().unwrap(), 24);
    let m = addr_msg(RTM_NEWADDR, 0, 7, 99, &l, &a);
    assert_eq!(
        u32::from_le_bytes(m[..4].try_into().unwrap()) as usize,
        m.len()
    );
    assert_eq!(u16::from_le_bytes([m[4], m[5]]), RTM_NEWADDR);
    assert_eq!(&m[16..20], &[2, 24, 0x80, 0]);
    assert_eq!(u32::from_le_bytes(m[20..24].try_into().unwrap()), 2);
    let at = attrs(&m[16..], 8);
    assert!(at.contains(&(IFA_LOCAL, &[192u8, 168, 1, 20][..])));
    assert!(at.contains(&(IFA_BROADCAST, &[192u8, 168, 1, 255][..])));
    // A lease's address: neither permanent nor deprecated, with the
    // seconds it has left (`inet_fill_ifaddr`).
    let mut leased = a;
    leased.life = netif::Life::new(3600, 1800).unwrap();
    let m = addr_msg(RTM_NEWADDR, 0, 7, 99, &l, &leased);
    assert_eq!(m[18], 0);
    let at = attrs(&m[16..], 8);
    let (_, ci) = at.iter().find(|(t, _)| *t == IFA_CACHEINFO).unwrap();
    let word = |i: usize| u32::from_le_bytes(ci[i..i + 4].try_into().unwrap());
    assert!((1799..=1800).contains(&word(0)) && (3599..=3600).contains(&word(4)));
    let (_, f) = at.iter().find(|(t, _)| *t == IFA_FLAGS).unwrap();
    assert_eq!(u32::from_le_bytes((*f).try_into().unwrap()), 0);
}

#[test]
fn port_ids_are_unique_and_later_ones_negative() {
    let (a, b) = (new_portid(NETLINK_ROUTE), new_portid(NETLINK_ROUTE));
    assert_ne!(a, b);
    assert!((b as i32) < -4096);
}
