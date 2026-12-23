//! The interface `ioctl`s.

use super::*;

/// A Linux `sockaddr_in` of `a` (16 bytes).
fn sockaddr_in(a: Ipv4Addr) -> [u8; 16] {
    let mut s = [0u8; 16];
    s[..2].copy_from_slice(&2u16.to_le_bytes());
    s[4..8].copy_from_slice(&a.octets());
    s
}

pub(super) fn prefix_mask(p: u8) -> Ipv4Addr {
    Ipv4Addr::from(u32::MAX.checked_shl(32 - p as u32).unwrap_or(0))
}

fn is_socket(fd: i32) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fstat into a local buffer.
    let host =
        unsafe { libc::fstat(fd, &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFSOCK };
    host && !crate::sys::net::hidden_socket(fd)
}

/// The socket ioctls on interfaces. None: not one of them (or not a
/// socket).
pub fn ioctl(fd: i32, req: u64, arg: u64) -> Option<i64> {
    if !(SIOCGIFNAME..=SIOCGIFINDEX).contains(&req) || !is_socket(fd) {
        return None;
    }
    if arg == 0 {
        return Some(-(EFAULT as i64));
    }
    let r = match req {
        SIOCGIFCONF => ifconf(arg),
        SIOCGIFNAME => ifreq(arg, |req| {
            let index = i32::from_le_bytes(req[16..20].try_into().unwrap());
            let l = by_index(index as u32).ok_or(ENODEV)?;
            req[..IFNAMSIZ].fill(0);
            req[..l.name.len()].copy_from_slice(l.name.as_bytes());
            Ok(())
        }),
        SIOCGIFFLAGS | SIOCSIFFLAGS | SIOCGIFADDR | SIOCSIFADDR | SIOCGIFBRDADDR
        | SIOCGIFNETMASK | SIOCSIFNETMASK | SIOCGIFMTU | SIOCSIFMTU | SIOCGIFHWADDR
        | SIOCGIFINDEX => ifreq(arg, |r| named(req, r)),
        _ => return None,
    };
    Some(match r {
        Ok(()) => 0,
        Err(e) => -(e as i64),
    })
}

/// Run `f` on the guest's `struct ifreq`, copied in and back out.
fn ifreq(arg: u64, f: impl FnOnce(&mut [u8; IFREQ]) -> Result<(), Errno>) -> Result<(), Errno> {
    let mut req = [0u8; IFREQ];
    // SAFETY: the guest's struct ifreq.
    user_try!(unsafe {
        crate::sys::user_memory::copy_bytes(arg as *const u8, req.as_mut_ptr() as *mut u8, IFREQ)
    });
    f(&mut req)?;
    // SAFETY: as above.
    user_try!(unsafe {
        crate::sys::user_memory::copy_bytes(req.as_ptr() as *const u8, arg as *mut u8, IFREQ)
    });
    Ok(())
}

fn ifreq_ipv4(req: &[u8; IFREQ]) -> Result<Ipv4Addr, Errno> {
    if u16::from_le_bytes([req[16], req[17]]) != 2 {
        return Err(EINVAL);
    }
    Ok(Ipv4Addr::new(req[20], req[21], req[22], req[23]))
}

/// The ioctls on one interface named in `ifr_name`.
fn named(cmd: u64, req: &mut [u8; IFREQ]) -> Result<(), Errno> {
    let end = req[..IFNAMSIZ]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(IFNAMSIZ);
    let name = std::str::from_utf8(&req[..end]).map_err(|_| ENODEV)?;
    // An alias label (eth0:1) names its device.
    let dev = name.split(':').next().unwrap_or(name);
    let l = by_name(dev).ok_or(ENODEV)?;
    let admin = || {
        if crate::sys::cred::capable(CAP_NET_ADMIN) {
            Ok(())
        } else {
            Err(EPERM)
        }
    };
    let v4 = l.primary_v4().map(|i| (l.addrs[i].ip, l.addrs[i].prefix));
    let data = &mut req[16..];
    match cmd {
        // ifr_flags is a short: IFF_LOWER_UP does not fit.
        SIOCGIFFLAGS => data[..2].copy_from_slice(&(l.live_flags() as u16).to_le_bytes()),
        SIOCSIFFLAGS => {
            admin()?;
            let f = u16::from_le_bytes([data[0], data[1]]) as u32;
            change_link(l.index, SETTABLE, f, None)?;
        }
        SIOCGIFADDR | SIOCGIFBRDADDR | SIOCGIFNETMASK => {
            let Some((IpAddr::V4(a), p)) = v4 else {
                return Err(EADDRNOTAVAIL);
            };
            let v = match cmd {
                SIOCGIFADDR => a,
                SIOCGIFNETMASK => prefix_mask(p),
                _ => Addr::new(a.into(), p)
                    .broadcast()
                    .unwrap_or(Ipv4Addr::UNSPECIFIED),
            };
            data[..16].copy_from_slice(&sockaddr_in(v));
        }
        SIOCSIFADDR => {
            admin()?;
            set_primary_v4(l.index, ifreq_ipv4(req)?)?;
        }
        SIOCSIFNETMASK => {
            admin()?;
            set_netmask_v4(l.index, ifreq_ipv4(req)?)?;
        }
        SIOCGIFMTU => data[..4].copy_from_slice(&l.mtu.to_le_bytes()),
        SIOCSIFMTU => {
            admin()?;
            let m = u32::from_le_bytes(data[..4].try_into().unwrap());
            change_link(l.index, 0, 0, Some(m))?;
        }
        SIOCGIFHWADDR => {
            data[..16].fill(0);
            data[..2].copy_from_slice(&l.arphrd().to_le_bytes());
            data[2..8].copy_from_slice(&l.mac);
        }
        SIOCGIFINDEX => data[..4].copy_from_slice(&(l.index as i32).to_le_bytes()),
        _ => return Err(EINVAL),
    }
    Ok(())
}

/// `SIOCGIFCONF`: an ifreq with the address of each interface that has an
/// IPv4 address; with no buffer, the length needed.
fn ifconf(arg: u64) -> Result<(), Errno> {
    // Linux arm64 struct ifconf: int ifc_len, then the buffer pointer at 8.
    // SAFETY: the guest's struct ifconf.
    let (len, buf) = { (user_read!(arg, i32), user_read!(arg + 8, u64)) };
    let mut out = Vec::new();
    for l in links() {
        for a in &l.addrs {
            if let IpAddr::V4(v) = a.ip {
                let mut r = [0u8; IFREQ];
                r[..l.name.len()].copy_from_slice(l.name.as_bytes());
                r[16..32].copy_from_slice(&sockaddr_in(v));
                out.extend_from_slice(&r);
                break;
            }
        }
    }
    let n = if buf == 0 {
        out.len()
    } else {
        let fit = (len.max(0) as usize / IFREQ * IFREQ).min(out.len());
        // SAFETY: the guest's buffer of ifc_len bytes.
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(out.as_ptr() as *const u8, buf as *mut u8, fit)
        });
        fit
    };
    // SAFETY: as above.
    user_write!(arg, i32, n as i32);
    Ok(())
}
