//! Setting and tuning the wall clock: clock_settime, settimeofday, adjtimex
//! and clock_adjtime.
//!
//! The wall clock is the Mac's, as a container's is its host's: Linux lets
//! only CAP_SYS_TIME in the initial user namespace set it, so root here gets
//! EPERM too. Reading its discipline needs no privilege and answers with
//! the Mac's (`ntp_adjtime`).

use super::*;

const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
const ADJ_OFFSET_SS_READ: u32 = 0xa001;
const STA_NANO: i32 = 0x2000;
/// `TICK_USEC` at USER_HZ=100.
const TICK_USEC: i64 = 10_000;
/// `TIME_SETTOD_SEC_MAX`: 30 years of uptime before ktime overflows.
const SETTOD_SEC_MAX: i64 = i64::MAX / 1_000_000_000 - 30 * 365 * 24 * 3600;

/// The guest's struct timex.
#[repr(C)]
#[derive(Clone, Copy)]
struct Timex {
    modes: u32,
    _pad0: u32,
    offset: i64,
    freq: i64,
    maxerror: i64,
    esterror: i64,
    status: i32,
    _pad1: u32,
    constant: i64,
    precision: i64,
    tolerance: i64,
    time: [i64; 2],
    tick: i64,
    /// PPS statistics, none without a PPS source.
    pps: [i64; 8],
    tai: i32,
    _reserved: [u32; 11],
}
const _: () = assert!(size_of::<Timex>() == 208);

/// What `do_sys_settimeofday64` answers for a time in seconds and
/// nanoseconds.
fn set_realtime(sec: i64, nsec: i64) -> i64 {
    if !(0..SETTOD_SEC_MAX).contains(&sec) || !(0..1_000_000_000).contains(&nsec) {
        return -(EINVAL as i64);
    }
    -(EPERM as i64)
}

pub fn clock_settime(a: [u64; 6]) -> i64 {
    let id = a[0] as i32 as i64 as u64;
    // Of the clocks with an id of their own, only REALTIME has a clock_set.
    let cpu = (cpu_clock(id)).filter(|_| (id as i64) < 0);
    if id != REALTIME && cpu.is_none() {
        return -(EINVAL as i64);
    }
    let [sec, nsec] = user_read!(a[1], [i64; 2]);
    match cpu {
        // `posix_cpu_clock_set`: never, once the clock is known to exist.
        Some(clock) => cpu_ns(clock, false).map_or_else(|error| error, |_| -(EPERM as i64)),
        None => set_realtime(sec, nsec),
    }
}

pub fn settimeofday(a: [u64; 6]) -> i64 {
    let time = match a[0] {
        0 => None,
        address => Some(user_read!(address, [i64; 2])),
    };
    if time.is_some_and(|[_, usec]| !(0..=1_000_000).contains(&usec)) {
        return -(EINVAL as i64);
    }
    if a[1] != 0 {
        user_read!(a[1], [i32; 2]);
    }
    match time {
        Some([sec, usec]) => set_realtime(sec, usec * 1000),
        None => -(EPERM as i64),
    }
}

pub fn adjtimex(a: [u64; 6]) -> i64 {
    adjust(a[0], user_read!(a[0], Timex))
}

pub fn clock_adjtime(a: [u64; 6]) -> i64 {
    let timex = user_read!(a[1], Timex);
    match a[0] as i32 as i64 as u64 {
        REALTIME => adjust(a[1], timex),
        id if cpu_clock(id).is_some_and(|c| c.2 <= CPUCLOCK_SCHED) || read(id).is_ok() => {
            -EOPNOTSUPP
        }
        _ => -(EINVAL as i64),
    }
}

/// `do_adjtimex`, with the answer written to `address`.
fn adjust(address: u64, mut timex: Timex) -> i64 {
    match timex.modes {
        0 | ADJ_OFFSET_SS_READ => {}
        // The old adjtime's flag without its mode.
        modes if modes & ADJ_OFFSET_SINGLESHOT == ADJ_OFFSET_SINGLESHOT & !1 => {
            return -(EINVAL as i64);
        }
        _ => return -(EPERM as i64),
    }
    // SAFETY: plain data; no modes set only reads.
    let mut mac: libc::timex = unsafe { std::mem::zeroed() };
    let state = unsafe { libc::ntp_adjtime(&mut mac) };
    if state < 0 {
        return -(crate::errno::last() as i64);
    }
    let now = realtime_ns();
    let nano = mac.status & STA_NANO != 0;
    timex = Timex {
        // The rest of an old adjtime's slew is not told by the Mac.
        offset: if timex.modes == 0 { mac.offset } else { 0 },
        freq: mac.freq,
        maxerror: mac.maxerror,
        esterror: mac.esterror,
        status: mac.status,
        constant: mac.constant,
        precision: mac.precision,
        tolerance: mac.tolerance,
        time: [
            now / 1_000_000_000,
            now % 1_000_000_000 / if nano { 1 } else { 1000 },
        ],
        tick: TICK_USEC,
        pps: [0; 8],
        tai: 0,
        ..timex
    };
    user_write!(address, Timex, timex);
    state as i64
}
