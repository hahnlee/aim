//! sched_yield, randomness and prctl.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::errno::{EFAULT, EINVAL};

pub fn sched_yield() -> i64 {
    // SAFETY: trivial.
    unsafe { libc::sched_yield() as i64 }
}

pub fn getrandom(a: [u64; 6]) -> i64 {
    let (buf, len) = (a[0], a[1] as usize);
    let mut done = 0;
    while done < len {
        let n = (len - done).min(256);
        let mut bytes = [0u8; 256];
        // SAFETY: getentropy writes only our owned buffer.
        if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), n) } < 0 {
            return if done > 0 {
                done as i64
            } else {
                -(crate::errno::last() as i64)
            };
        }
        if let Err(error) = buf
            .checked_add(done as u64)
            .ok_or(EFAULT)
            .and_then(|address| super::user_memory::write_exact(address, &bytes[..n]))
        {
            return if done > 0 {
                done as i64
            } else {
                -(error as i64)
            };
        }
        done += n;
    }
    len as i64
}

const PR_SET_PDEATHSIG: u64 = 1;
const PR_GET_PDEATHSIG: u64 = 2;
const PR_GET_DUMPABLE: u64 = 3;
const PR_SET_DUMPABLE: u64 = 4;
const PR_GET_KEEPCAPS: u64 = 7;
const PR_SET_KEEPCAPS: u64 = 8;
const PR_SET_NAME: u64 = 15;
const PR_GET_NAME: u64 = 16;
const PR_GET_SECCOMP: u64 = 21;
const PR_SET_SECCOMP: u64 = 22;
const SECCOMP_MODE_FILTER: u64 = 2;
const PR_GET_TIMERSLACK: u64 = 30;
const PR_SET_TIMERSLACK: u64 = 29;
const PR_SET_NO_NEW_PRIVS: u64 = 38;
const PR_GET_NO_NEW_PRIVS: u64 = 39;
const PR_SET_TAGGED_ADDR_CTRL: u64 = 55;
const PR_GET_TAGGED_ADDR_CTRL: u64 = 56;
const PR_SET_VMA: u64 = 0x53564d41;
const PR_SET_PTRACER: u64 = 0x59616d61;

/// Per-process prctl state that only reads back.
static PDEATHSIG: AtomicU64 = AtomicU64::new(0);
static KEEPCAPS: AtomicU64 = AtomicU64::new(0);
static DUMPABLE: AtomicU64 = AtomicU64::new(1);
static SECCOMP: AtomicU64 = AtomicU64::new(0);

/// Whether the process is dumpable (PR_SET_DUMPABLE), which ptrace needs.
pub fn dumpable() -> bool {
    DUMPABLE.load(Relaxed) == 1
}

/// execve in place: the keep-capabilities flag clears and the process is
/// dumpable again (Linux's `setup_new_exec` for a program that gains no
/// privileges).
pub(super) fn exec_reset() {
    KEEPCAPS.store(0, Relaxed);
    DUMPABLE.store(1, Relaxed);
}

/// Fork: what a child inherits (not the parent-death signal, which
/// Linux clears).
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    for v in [&KEEPCAPS, &DUMPABLE, &SECCOMP] {
        w.u64(v.load(Relaxed));
    }
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    for v in [&KEEPCAPS, &DUMPABLE, &SECCOMP] {
        v.store(r.u64(), Relaxed);
    }
}

pub fn prctl(a: [u64; 6]) -> i64 {
    if let Some(r) = super::cred::prctl(a) {
        return r;
    }
    match a[0] {
        // Only PR_TAGGED_ADDR_ENABLE is supported, not MTE control bits.
        PR_SET_TAGGED_ADDR_CTRL if a[1] <= 1 && a[2..5] == [0; 3] => {
            super::thread::current()
                .unwrap()
                .tagged_addr
                .store(a[1] != 0, Relaxed);
            0
        }
        PR_GET_TAGGED_ADDR_CTRL if a[1..5] == [0; 4] => {
            super::thread::current().unwrap().tagged_addr.load(Relaxed) as i64
        }
        PR_SET_VMA => super::vma_names::prctl_set_vma(a[1], a[2], a[3], a[4]),
        PR_SET_NO_NEW_PRIVS | PR_SET_PTRACER => 0,
        PR_GET_NO_NEW_PRIVS => 0,
        PR_SET_DUMPABLE if a[1] <= 1 => {
            DUMPABLE.store(a[1], Relaxed);
            0
        }
        PR_GET_DUMPABLE => DUMPABLE.load(Relaxed) as i64,
        PR_SET_PDEATHSIG if a[1] <= 64 => {
            PDEATHSIG.store(a[1], Relaxed);
            0
        }
        PR_GET_PDEATHSIG => {
            // SAFETY: guest int.
            user_write!(a[1], i32, PDEATHSIG.load(Relaxed) as i32);
            0
        }
        PR_SET_KEEPCAPS if a[1] <= 1 => {
            KEEPCAPS.store(a[1], Relaxed);
            0
        }
        PR_GET_KEEPCAPS => KEEPCAPS.load(Relaxed) as i64,
        PR_SET_TIMERSLACK => {
            super::thread::current().unwrap().timer_slack(Some(a[1]));
            0
        }
        PR_GET_TIMERSLACK => super::thread::current()
            .unwrap()
            .timer_slack(None)
            .min(i32::MAX as u64) as i64,
        // minijail installs a filter in the media services and aborts when
        // it cannot. Darwin has no seccomp: the filter is accepted and not
        // enforced.
        PR_SET_SECCOMP if a[1] == SECCOMP_MODE_FILTER => {
            SECCOMP.store(SECCOMP_MODE_FILTER, Relaxed);
            0
        }
        PR_GET_SECCOMP => SECCOMP.load(Relaxed) as i64,
        PR_SET_NAME => {
            // SAFETY: guest string (at most 16 bytes used).
            let s = match super::user_memory::read_cstr(a[1], 15) {
                Ok(bytes) => bytes,
                Err(36) => match super::user_memory::read_exact(a[1], 15) {
                    Ok(bytes) => bytes,
                    Err(error) => return -(error as i64),
                },
                Err(error) => return -(error as i64),
            };
            let len = s.len().min(15);
            let mut b = [0u8; 16];
            b[..len].copy_from_slice(&s[..len]);
            super::thread::set_name(b);
            if let Ok(c) = std::ffi::CString::new(&s[..len]) {
                // SAFETY: naming the current thread.
                unsafe { libc::pthread_setname_np(c.as_ptr()) };
            }
            0
        }
        PR_GET_NAME => {
            let n = super::thread::name();
            // SAFETY: guest 16-byte buffer.
            user_try!(unsafe {
                crate::sys::user_memory::copy_bytes(n.as_ptr() as *const u8, a[1] as *mut u8, 16)
            });
            0
        }
        _ => -(EINVAL as i64),
    }
}
