//! Interface identifiers and stable addresses (RFC 7217).

use super::*;

/// `masked`: `a` with the bits after `plen` cleared.
pub fn prefix_of(a: Ipv6Addr, plen: u8) -> Ipv6Addr {
    let bits = u128::from(a);
    let mask = u128::MAX.checked_shl(128 - plen as u32).unwrap_or(0);
    Ipv6Addr::from(bits & mask)
}

/// `addrconf_ifid_eui48`: the interface identifier of an Ethernet address.
pub fn eui64(mac: &[u8; 6]) -> [u8; 8] {
    [
        mac[0] ^ 2,
        mac[1],
        mac[2],
        0xff,
        0xfe,
        mac[3],
        mac[4],
        mac[5],
    ]
}

/// `lib/crypto/sha1.c`'s `sha1_transform`: SHA-1's compression of one
/// 64-byte block from the initial state, without padding.
pub(super) fn sha1_transform(block: &[u8; 64]) -> [u32; 5] {
    let mut w = [0u32; 80];
    for (i, c) in block.chunks(4).enumerate() {
        w[i] = u32::from_be_bytes(c.try_into().unwrap());
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }
    let h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    let [mut a, mut b, mut c, mut d, mut e] = h;
    for (i, wi) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | (!b & d), 0x5a827999),
            20..=39 => (b ^ c ^ d, 0x6ed9eba1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
            _ => (b ^ c ^ d, 0xca62c1d6),
        };
        let t = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(*wi);
        (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
    }
    [
        h[0].wrapping_add(a),
        h[1].wrapping_add(b),
        h[2].wrapping_add(c),
        h[3].wrapping_add(d),
        h[4].wrapping_add(e),
    ]
}

/// `ipv6_reserved_interfaceid`: the subnet-router anycast identifier,
/// IANA's reserved ones and the reserved anycast ones (RFC 5453).
pub(super) fn reserved_iid(iid: [u8; 8]) -> bool {
    let hi = u32::from_be_bytes(iid[..4].try_into().unwrap());
    let lo = u32::from_be_bytes(iid[4..].try_into().unwrap());
    (hi | lo) == 0
        || (hi == 0x0200_5eff && lo & 0xfe00_0000 == 0xfe00_0000)
        || (hi == 0xfdff_ffff && lo & 0xffff_ff80 == 0xffff_ff80)
}

/// `ipv6_generate_stable_address`: the RFC 7217 address in `prefix` (its
/// first 64 bits) for `mac` and `secret`, or None after `idgen_retries`
/// reserved identifiers.
pub fn stable_address(
    prefix: Ipv6Addr,
    mac: &[u8; 6],
    secret: Ipv6Addr,
    dad_count: u8,
) -> Option<Ipv6Addr> {
    let mut count = dad_count;
    loop {
        // secret, prefix[2], hwaddr[MAX_ADDR_LEN], dad_count, packed.
        let mut block = [0u8; 64];
        block[..16].copy_from_slice(&secret.octets());
        block[16..24].copy_from_slice(&prefix.octets()[..8]);
        block[24..30].copy_from_slice(mac);
        block[56] = count;
        let digest = sha1_transform(&block);
        // s6_addr32[2] and [3] take digest[0] and [1] as they are in
        // memory (little-endian on arm64).
        let mut iid = [0u8; 8];
        iid[..4].copy_from_slice(&digest[0].to_le_bytes());
        iid[4..].copy_from_slice(&digest[1].to_le_bytes());
        if !reserved_iid(iid) {
            let mut a = prefix.octets();
            a[8..].copy_from_slice(&iid);
            return Some(Ipv6Addr::from(a));
        }
        count += 1;
        if count > dad_count + IDGEN_RETRIES {
            return None;
        }
    }
}

/// The interface identifier `addr_gen_mode` gives `l` in `prefix`:
/// None for IN6_ADDR_GEN_MODE_NONE's link-local address, or stable
/// privacy without a secret. RANDOM mode makes the device's secret
/// first, as `ipv6_gen_mode_random_init` does; NONE gives a prefix's
/// address by EUI-64 (`addrconf_prefix_rcv`).
pub fn address_in(
    d: &mut Devices,
    i: usize,
    prefix: Ipv6Addr,
    link_local: bool,
) -> Option<(Ipv6Addr, u32)> {
    let l = &d.links[i];
    let mode = match l.conf6.get("addr_gen_mode", Scope::Dev(l.index), l.mtu) {
        ipv6conf::ADDR_GEN_NONE if !link_local => ipv6conf::ADDR_GEN_EUI64,
        m => m,
    };
    let mut a = prefix.octets();
    match mode {
        ipv6conf::ADDR_GEN_EUI64 => {
            a[8..].copy_from_slice(&eui64(&l.mac));
            Some((Ipv6Addr::from(a), 0))
        }
        ipv6conf::ADDR_GEN_STABLE_PRIVACY | ipv6conf::ADDR_GEN_RANDOM => {
            if mode == ipv6conf::ADDR_GEN_RANDOM && d.links[i].conf6.secret.is_none() {
                d.links[i].conf6.secret = Some(random_secret());
            }
            let l = &d.links[i];
            let secret = l.conf6.secret.or(d.dflt.secret)?;
            stable_address(prefix, &l.mac, secret, 0).map(|a| (a, IFA_F_STABLE_PRIVACY))
        }
        _ => None,
    }
}

pub(in crate::sys) fn random_secret() -> Ipv6Addr {
    let mut b = [0u8; 16];
    // SAFETY: filling our buffer.
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    Ipv6Addr::from(b)
}
