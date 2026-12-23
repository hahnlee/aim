//! Capabilities and `prctl`.

use super::ids::{CAP_V1, CAP_V2, CAP_V3};
use super::*;

/// Validate a `cap_user_header_t`; returns the number of 32-bit data sets
/// and the pid.
fn cap_header(hdr: u64) -> Result<(usize, i32), i64> {
    if hdr == 0 {
        return Err(-(EFAULT as i64));
    }
    // SAFETY: guest header { u32 version; i32 pid; }.
    let (version, pid) = { (user_read!(hdr, u32), user_read!(hdr + 4, i32)) };
    let n = match version {
        CAP_V1 => 1,
        CAP_V2 | CAP_V3 => 2,
        _ => {
            // SAFETY: as above.
            user_write!(hdr, u32, CAP_V3);
            return Err(-(EINVAL as i64));
        }
    };
    Ok((n, pid))
}

pub(super) fn is_self(pid: i32) -> bool {
    pid == 0 || pid as i64 == crate::sys::process::getpid()
}

pub fn capget(a: [u64; 6]) -> i64 {
    let (n, pid) = match cap_header(a[0]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if a[1] == 0 {
        return 0;
    }
    if pid < 0 {
        return -(EINVAL as i64);
    }
    let (eff, perm, inh) = if is_self(pid) {
        read(|id| (id.cap_eff, id.cap_perm, id.cap_inh))
    } else {
        let host = match crate::sys::pidns::syscall_pid(pid) {
            Ok(host) => host,
            Err(error) => return error,
        };
        if let Err(e) = crate::sys::pidns::check(host) {
            return e;
        }
        let entry = identity_of(host).unwrap_or_default();
        (entry.cap_eff, entry.cap_perm, entry.cap_inh)
    };
    for i in 0..n {
        let set = [
            (eff >> (32 * i)) as u32,
            (perm >> (32 * i)) as u32,
            (inh >> (32 * i)) as u32,
        ];
        // SAFETY: guest array of `n` cap_user_data_t.
        user_write!(a[1] + 12 * i as u64, [u32; 3], set);
    }
    0
}

pub fn capset(a: [u64; 6]) -> i64 {
    let (n, pid) = match cap_header(a[0]) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !is_self(pid) {
        return -(EPERM as i64);
    }
    if a[1] == 0 {
        return -(EFAULT as i64);
    }
    let (mut eff, mut perm, mut inh) = (0u64, 0u64, 0u64);
    for i in 0..n {
        // SAFETY: guest array of `n` cap_user_data_t.
        let [e, p, h] = user_read!(a[1] + 12 * i as u64, [u32; 3]);
        eff |= (e as u64) << (32 * i);
        perm |= (p as u64) << (32 * i);
        inh |= (h as u64) << (32 * i);
    }
    let (eff, perm, inh) = (eff & CAP_FULL, perm & CAP_FULL, inh & CAP_FULL);
    with(|id| {
        if !id.capable(CAP_SETPCAP) && inh & !(id.cap_inh | id.cap_perm) != 0 {
            return -(EPERM as i64);
        }
        if inh & !(id.cap_inh | id.cap_bset) != 0 || perm & !id.cap_perm != 0 || eff & !perm != 0 {
            return -(EPERM as i64);
        }
        id.cap_eff = eff;
        id.cap_perm = perm;
        id.cap_inh = inh;
        id.cap_amb &= perm & inh;
        0
    })
}

const PR_GET_KEEPCAPS: u64 = 7;

const PR_SET_KEEPCAPS: u64 = 8;

const PR_CAPBSET_READ: u64 = 23;

const PR_CAPBSET_DROP: u64 = 24;

const PR_GET_SECUREBITS: u64 = 27;

const PR_SET_SECUREBITS: u64 = 28;

const PR_CAP_AMBIENT: u64 = 47;

const PR_CAP_AMBIENT_IS_SET: u64 = 1;

const PR_CAP_AMBIENT_RAISE: u64 = 2;

const PR_CAP_AMBIENT_LOWER: u64 = 3;

const PR_CAP_AMBIENT_CLEAR_ALL: u64 = 4;

/// The capability prctl options, or None for any other option.
pub fn prctl(a: [u64; 6]) -> Option<i64> {
    let cap_bit = |c: u64| (c <= CAP_LAST_CAP as u64).then(|| 1u64 << c);
    let r = match a[0] {
        PR_GET_KEEPCAPS => read(|id| (id.securebits & SECBIT_KEEP_CAPS != 0) as i64),
        PR_SET_KEEPCAPS => match a[1] {
            0 | 1 => with(|id| {
                id.securebits &= !SECBIT_KEEP_CAPS;
                id.securebits |= a[1] as u32 * SECBIT_KEEP_CAPS;
                0
            }),
            _ => -(EINVAL as i64),
        },
        PR_CAPBSET_READ => match cap_bit(a[1]) {
            Some(b) => read(|id| (id.cap_bset & b != 0) as i64),
            None => -(EINVAL as i64),
        },
        PR_CAPBSET_DROP => match cap_bit(a[1]) {
            Some(b) => with(|id| {
                if !id.capable(CAP_SETPCAP) {
                    return -(EPERM as i64);
                }
                id.cap_bset &= !b;
                0
            }),
            None => -(EINVAL as i64),
        },
        PR_GET_SECUREBITS => read(|id| id.securebits as i64),
        PR_SET_SECUREBITS => with(|id| {
            let bits = a[1] as u32;
            if bits & !SECBITS_MASK != 0 {
                return -(EINVAL as i64);
            }
            // A locked bit (the one above each flag) freezes its flag.
            let locked = (id.securebits >> 1) & 0x15;
            if (bits ^ id.securebits) & (locked | locked << 1) != 0 || !id.capable(CAP_SETPCAP) {
                return -(EPERM as i64);
            }
            id.securebits = bits;
            0
        }),
        PR_CAP_AMBIENT => match (a[1], cap_bit(a[2])) {
            (PR_CAP_AMBIENT_CLEAR_ALL, _) if a[2] == 0 => with(|id| {
                id.cap_amb = 0;
                0
            }),
            (PR_CAP_AMBIENT_IS_SET, Some(b)) => read(|id| (id.cap_amb & b != 0) as i64),
            (PR_CAP_AMBIENT_LOWER, Some(b)) => with(|id| {
                id.cap_amb &= !b;
                0
            }),
            (PR_CAP_AMBIENT_RAISE, Some(b)) => with(|id| {
                if id.cap_perm & id.cap_inh & b == 0 {
                    return -(EPERM as i64);
                }
                id.cap_amb |= b;
                0
            }),
            _ => -(EINVAL as i64),
        },
        _ => return None,
    };
    Some(r)
}
