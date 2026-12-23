//! User and group ids.

use super::*;

pub fn getuid(nr: u64) -> i64 {
    read(|id| match nr {
        174 => id.uid[0],
        175 => id.uid[1],
        176 => id.gid[0],
        _ => id.gid[1],
    }) as i64
}

const KEEP: u32 = u32::MAX;

/// setuid (146) / setgid (144).
pub fn setid(nr: u64, a: [u64; 6]) -> i64 {
    let v = a[0] as u32;
    if v == KEEP {
        return -(EINVAL as i64);
    }
    let is_uid = nr == 146;
    with(|id| {
        let privileged = id.capable(if is_uid { CAP_SETUID } else { CAP_SETGID });
        let ids = if is_uid { &mut id.uid } else { &mut id.gid };
        let old = *ids;
        if privileged {
            *ids = [v; 4];
        } else if v == old[0] || v == old[2] {
            ids[1] = v;
            ids[3] = v;
        } else {
            return -(EPERM as i64);
        }
        if is_uid {
            id.fix_setuid(old);
        }
        0
    })
}

/// setreuid (145) / setregid (143).
pub fn setreid(nr: u64, a: [u64; 6]) -> i64 {
    let (r, e) = (a[0] as u32, a[1] as u32);
    let is_uid = nr == 145;
    with(|id| {
        let privileged = id.capable(if is_uid { CAP_SETUID } else { CAP_SETGID });
        let ids = if is_uid { &mut id.uid } else { &mut id.gid };
        let old = *ids;
        if !privileged
            && ((r != KEEP && r != old[0] && r != old[1])
                || (e != KEEP && e != old[0] && e != old[1] && e != old[2]))
        {
            return -(EPERM as i64);
        }
        if r != KEEP {
            ids[0] = r;
        }
        if e != KEEP {
            ids[1] = e;
        }
        if r != KEEP || (e != KEEP && e != old[0]) {
            ids[2] = ids[1];
        }
        ids[3] = ids[1];
        if is_uid {
            id.fix_setuid(old);
        }
        0
    })
}

/// setresuid (147) / setresgid (149).
pub fn setresid(nr: u64, a: [u64; 6]) -> i64 {
    let new = [a[0] as u32, a[1] as u32, a[2] as u32];
    let is_uid = nr == 147;
    with(|id| {
        let privileged = id.capable(if is_uid { CAP_SETUID } else { CAP_SETGID });
        let ids = if is_uid { &mut id.uid } else { &mut id.gid };
        let old = *ids;
        if !privileged && !new.iter().all(|&v| v == KEEP || old[..3].contains(&v)) {
            return -(EPERM as i64);
        }
        for (i, v) in new.into_iter().enumerate() {
            if v != KEEP {
                ids[i] = v;
            }
        }
        ids[3] = ids[1];
        if is_uid {
            id.fix_setuid(old);
        }
        0
    })
}

/// getresuid (148) / getresgid (150).
pub fn getresid(nr: u64, a: [u64; 6]) -> i64 {
    let ids = read(|id| if nr == 148 { id.uid } else { id.gid });
    if a[..3].contains(&0) {
        return -(EFAULT as i64);
    }
    for (i, p) in a[..3].iter().enumerate() {
        // SAFETY: guest uid_t/gid_t pointers.
        user_write!(*p, u32, ids[i]);
    }
    0
}

/// setfsuid (151) / setfsgid (152): returns the previous value, and
/// changes it only when allowed.
pub fn setfsid(nr: u64, a: [u64; 6]) -> i64 {
    let v = a[0] as u32;
    let is_uid = nr == 151;
    with(|id| {
        let privileged = id.capable(if is_uid { CAP_SETUID } else { CAP_SETGID });
        let ids = if is_uid { &mut id.uid } else { &mut id.gid };
        let old = ids[3];
        if v != KEEP && (privileged || ids.contains(&v)) {
            ids[3] = v;
            if is_uid {
                id.fix_setfsuid(old);
            }
        }
        old as i64
    })
}

pub fn getgroups(a: [u64; 6]) -> i64 {
    let (size, list) = (a[0] as i32, a[1]);
    if size < 0 {
        return -(EINVAL as i64);
    }
    read(|id| {
        let n = id.groups.len();
        if size == 0 {
            return n as i64;
        }
        if (size as usize) < n {
            return -(EINVAL as i64);
        }
        // SAFETY: guest gid_t array of `size` entries.
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(id.groups.as_ptr().cast(), list as *mut u8, n * 4)
        });
        n as i64
    })
}

pub fn setgroups(a: [u64; 6]) -> i64 {
    let (size, list) = (a[0] as i32, a[1]);
    if size < 0 || size as usize > NGROUPS_MAX {
        return -(EINVAL as i64);
    }
    let mut groups = vec![0u32; size as usize];
    if size > 0 {
        // SAFETY: guest gid_t array of `size` entries.
        unsafe {
            user_try!(crate::sys::user_memory::copy_bytes(
                list as *const u8,
                groups.as_mut_ptr().cast(),
                groups.len() * 4
            ))
        };
    }
    with(|id| {
        if !id.capable(CAP_SETGID) {
            return -(EPERM as i64);
        }
        id.groups = groups;
        0
    })
}

pub(super) const CAP_V1: u32 = 0x1998_0330;

pub(super) const CAP_V2: u32 = 0x2007_1026;

pub(super) const CAP_V3: u32 = 0x2008_0522;
