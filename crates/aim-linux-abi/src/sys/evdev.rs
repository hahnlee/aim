//! Evdev character devices, `/dev/input/eventN` (`docs/input.md`).
//!
//! The guest's `/dev/input` is the device directory of the display server
//! (`linux-run --display SOCKET`: `SOCKET.input`,
//! `aim_host_display::input`). Each device there is a listening Unix
//! socket; opening it connects, and the connection is the open file. The
//! fd is that host socket, so poll and epoll see it readable while events
//! wait, and hung up when the device goes away; listing the directory lists
//! the devices, and inotify on it reports hotplug.
//!
//! What Linux's evdev does per open file happens here:
//! - `read` returns whole `struct input_event`s (64-bit time), in the
//!   clock the client chose (`EVIOCSCLOCKID`); `ENODEV` once the device is
//!   gone or revoked.
//! - `write` injects events into the device.
//! - What the device is (name, id, capabilities, axes, keymap) the server
//!   answers as it is now: `EVIOCSABS` and `EVIOCSKEYCODE` change it for
//!   every open file. The key, switch, LED, sound and slot state requests
//!   answer from the state the client has read so far, which is the device
//!   state minus what is still queued: Linux gets the same consistency by
//!   dropping queued events of the type it reports. After `SYN_DROPPED`,
//!   and for the codes an event mask drops, the state is the device's.
//! - Event masks (`EVIOCSMASK`) are the server's: masked events are never
//!   queued, so poll stays exact. A clock change flushes the queue and
//!   queues `SYN_DROPPED` (a [`FLUSH`] record marks the end of what goes).
//! - The open file survives exec: its socket carries a marker (the
//!   `SO_LINGER` time) and its client id, clock and access (the unused
//!   receive timeout; reads never block in `recv`), and [`adopt`] finds the
//!   device from the socket's peer name.
//! - stat shows the node as the character device `13:(64+N)`, `root:input`
//!   0660, and `/sys/dev/char`, `/sys/class/input` and
//!   `/sys/devices/virtual/input` describe it, as EventHub reads them.
//! - A node whose server died without removing it (its directory is not
//!   locked) is removed when a client finds it: opening it, listing the
//!   directory, or reading a device that hung up.

use std::os::fd::{AsFd, AsRawFd, IntoRawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aim_host_display::input::codes::*;
use aim_host_display::input::{
    AbsInfo, Descriptor, FLUSH, Hello, KeyEntry, MASK_SET, Mask, OP_DESCRIBE, OP_FLUSH, OP_GRAB,
    OP_KEYCODE, OP_MASK, OP_OPEN, OP_SET_ABS, Record, State, VERSION, connect_in, is_masked,
    mask_codes, record_bytes, server, test_bit,
};
use aim_host_display::wire;
use aim_storage::private_fd::PrivateFd;

use super::clock::Base;
use super::dir::{self, Entry};
use super::fdtab::{self, Kind};
use super::procfs::Node;
use crate::errno::{self, EAGAIN, EBADF, EFAULT, EINVAL, ENODEV, ENOENT, ENOSYS};
use crate::vfs::{self, Area, Resolved};

mod hotplug;
pub(super) use hotplug::refresh as refresh_hotplug;
pub(super) use hotplug::{restart_child, watch};

mod request;
mod sysfs;

use request::as_device;
pub use request::ioctl;
#[cfg(test)]
use request::{
    EVIOCGEFFECTS, EVIOCGID, EVIOCGKEYCODE, EVIOCGKEYCODE_V2, EVIOCGMASK, EVIOCGRAB, EVIOCGREP,
    EVIOCGVERSION, EVIOCREVOKE, EVIOCRMFF, EVIOCSCLOCKID, EVIOCSKEYCODE, EVIOCSKEYCODE_V2,
    EVIOCSMASK, EVIOCSREP, IOC_READ, IOC_WRITE, KEYMAP_ENTRY,
};
#[cfg(test)]
use sysfs::bitmap;
use sysfs::{event_device, input_device};
pub use sysfs::{sys_node, uevent_device};

/// `INPUT_MAJOR`, and the first minor of the evdev nodes.
const INPUT_MAJOR: u32 = 13;
const EVDEV_MINOR_BASE: u32 = 64;
/// `AID_INPUT`: `ueventd.rc` gives `/dev/input/*` to root:input 0660.
const AID_INPUT: u32 = 1004;

/// `sizeof(struct input_event)` on arm64.
const EVENT: usize = 24;

const O_ACCMODE: u64 = 0o3;
const O_NONBLOCK: u64 = 0o4000;
const O_CLOEXEC: u64 = 0o2000000;

// Linux clock ids EVIOCSCLOCKID accepts.
const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;
const CLOCK_BOOTTIME: i32 = 7;

/// The `SO_LINGER` time marking an evdev socket (lingering stays off).
pub const MARK: i32 = 0x4556;

/// One open file of a device.
pub struct Evdev {
    /// As the device was at open; what changes is asked of the server.
    desc: Descriptor,
    /// The device directory on the host, for control connections.
    dir: PathBuf,
    writable: bool,
    client: Mutex<Client>,
    /// Cache the transport, never mutable device capabilities or axis values.
    description: Mutex<Description>,
}

enum Description {
    New,
    Connected(PrivateFd),
    Gone,
}

impl Description {
    fn connect(dir: &std::path::Path, index: u32) -> std::io::Result<PrivateFd> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let socket = PrivateFd::allocate(|| {
            let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
            if raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let s = std::os::unix::net::UnixStream::from(unsafe { OwnedFd::from_raw_fd(raw) });
            if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            s.set_write_timeout(Some(Duration::from_secs(5)))?;
            let on = 1i32;
            // A removed device must return ENODEV, not signal the guest.
            if unsafe {
                libc::setsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&on as *const i32).cast(),
                    size_of::<i32>() as libc::socklen_t,
                )
            } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(s.into())
        })?;
        // Register the private allocation before any blocking IPC.
        aim_host_display::unixsock::connect_fd_at(
            socket.as_raw_fd(),
            dir,
            &format!("event{index}"),
        )?;
        Ok(socket)
    }

    fn query(&mut self, dir: &std::path::Path, index: u32) -> Result<Descriptor, i64> {
        if matches!(self, Self::New) {
            let socket = Self::connect(dir, index).map_err(|e| match e.raw_os_error() {
                // The node may outlive its device, just as an evdev fd can.
                Some(libc::ENOENT | libc::ECONNREFUSED) => neg(ENODEV),
                e => neg(errno::from_darwin(e.unwrap_or(libc::EIO))),
            })?;
            *self = Self::Connected(socket);
        }
        let Self::Connected(s) = self else {
            return Err(neg(ENODEV));
        };
        let hello = Hello {
            version: VERSION,
            op: OP_DESCRIBE,
            ..Default::default()
        };
        match wire::send(s.as_fd(), wire::bytes(&hello), None)
            .and_then(|()| wire::recv_record::<Descriptor>(s.as_fd()))
        {
            Ok(Some(d)) if d.index == index => Ok(d),
            _ => {
                // A disconnected device is ENODEV in evdev_ioctl. Never
                // reconnect this open file to a replacement at the same node.
                *self = Self::Gone;
                Err(neg(ENODEV))
            }
        }
    }
}

struct Client {
    state: State,
    clock: i32,
    revoked: bool,
    /// `SYN_DROPPED` was read: the state is the device's again once asked.
    stale: bool,
    /// Event masks set through this file, by type; None: unknown (after
    /// exec), ask the server.
    masks: Option<Vec<Option<Mask>>>,
}

fn neg(e: errno::Errno) -> i64 {
    -(e as i64)
}

/// The device index of a node name, `eventN`.
fn index_of(name: &str) -> Option<u32> {
    name.strip_prefix("event")?.parse().ok()
}

/// The indices of the devices present, sorted.
fn present() -> Vec<u32> {
    let Some(dir) = vfs::input_dir() else {
        return Vec::new();
    };
    let mut v: Vec<u32> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| index_of(e.file_name().to_str()?))
        .collect();
    v.sort();
    v
}

impl Evdev {
    pub fn path(&self) -> String {
        format!("/dev/input/event{}", self.desc.index)
    }

    /// `read(2)`: whole events, as many as fit.
    fn read(&self, fd: i32, buf: u64, len: usize) -> i64 {
        if len != 0 && len < EVENT {
            return neg(EINVAL);
        }
        let want = (len / EVENT).clamp(1, 256);
        let mut recs = vec![Record::default(); want];
        loop {
            let mut c = self.client.lock().unwrap();
            if c.revoked {
                return neg(ENODEV);
            }
            let bytes = if len == 0 {
                1
            } else {
                want * size_of::<Record>()
            };
            let flags = libc::MSG_DONTWAIT | if len == 0 { libc::MSG_PEEK } else { 0 };
            // SAFETY: receives into our record buffer.
            let n = unsafe { libc::recv(fd, recs.as_mut_ptr().cast(), bytes, flags) };
            if n == 0 {
                self.gone();
                return neg(ENODEV);
            }
            if n < 0 {
                let e = errno::last();
                if e != EAGAIN {
                    return neg(e);
                }
                drop(c);
                if fdtab::nonblocking(fd) {
                    return neg(EAGAIN);
                }
                let r = fdtab::wait_for(fd, libc::POLLIN);
                if r < 0 {
                    return r;
                }
                continue;
            }
            if len == 0 {
                return 0;
            }
            let Some(n) = complete(fd, &mut recs, n as usize) else {
                return neg(ENODEV);
            };
            let offset = clock_offset(c.clock);
            let mut out = 0;
            for r in &recs[..n] {
                // A flush the requester did not drain: nothing to deliver.
                if r.kind == FLUSH {
                    continue;
                }
                self.desc.apply(&mut c.state, r);
                c.stale |= r.kind == EV_SYN && r.code == SYN_DROPPED;
                let t = r.time_ns + offset;
                let ev = [
                    t.div_euclid(1_000_000_000),
                    t.rem_euclid(1_000_000_000) / 1000,
                    (r.kind as i64) | ((r.code as i64) << 16) | ((r.value as i64) << 32),
                ];
                // SAFETY: guest buffer of `len` bytes, room for `want`.
                user_write!(buf + out as u64 * 24, [i64; 3], ev);
                out += 1;
            }
            if out == 0 {
                continue;
            }
            return (out * EVENT) as i64;
        }
    }

    /// `write(2)`: whole events, injected into the device.
    fn write(&self, fd: i32, buf: u64, len: usize) -> i64 {
        if !self.writable {
            return neg(EBADF);
        }
        if len != 0 && len < EVENT {
            return neg(EINVAL);
        }
        if self.client.lock().unwrap().revoked {
            return neg(ENODEV);
        }
        let recs = (0..len / EVENT)
            .map(|i| {
                // SAFETY: guest buffer of `len` bytes.
                let ev = user_read!(buf + i as u64 * 24, [i64; 3]);
                Ok(Record {
                    time_ns: 0,
                    kind: ev[2] as u16,
                    code: (ev[2] >> 16) as u16,
                    value: (ev[2] >> 32) as i32,
                })
            })
            // Not events: the server's own records.
            .collect::<Result<Vec<Record>, i32>>();
        let recs: Vec<Record> = user_try!(recs)
            .into_iter()
            .filter(|r| (r.kind as usize) < EV_CNT)
            .collect();
        // SAFETY: the fd is our socket for the duration of the call.
        let sock = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        match wire::send(sock, record_bytes(&recs), None) {
            Ok(()) => (len / EVENT * EVENT) as i64,
            Err(_) => neg(ENODEV),
        }
    }

    /// A control connection to the device with request `op`, `arg`, and
    /// `payload` after it.
    fn control(&self, op: u32, arg: u64, payload: &[u8]) -> Option<std::os::unix::net::UnixStream> {
        let s = connect_in(&self.dir, &format!("event{}", self.desc.index)).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let hello = Hello {
            version: VERSION,
            op,
            client: self.desc.client,
            arg,
        };
        wire::send(s.as_fd(), wire::bytes(&hello), None).ok()?;
        if !payload.is_empty() {
            wire::send(s.as_fd(), payload, None).ok()?;
        }
        Some(s)
    }

    /// A request answered with an `i32` and, when it is 0, a `T`.
    fn request<T: Copy + Default>(&self, op: u32, arg: u64, payload: &[u8]) -> Result<T, i64> {
        let s = self.control(op, arg, payload).ok_or(neg(ENODEV))?;
        let mut r = [0u8; 4];
        std::io::Read::read_exact(&mut &s, &mut r).map_err(|_| neg(ENODEV))?;
        match i32::from_ne_bytes(r) {
            0 => wire::recv_record::<T>(s.as_fd())
                .ok()
                .flatten()
                .ok_or(neg(ENODEV)),
            e => Err(e as i64),
        }
    }

    /// A request answered with an `i32` alone.
    fn command(&self, op: u32, arg: u64, payload: &[u8]) -> i64 {
        let Some(s) = self.control(op, arg, payload) else {
            return neg(ENODEV);
        };
        let mut r = [0u8; 4];
        match std::io::Read::read_exact(&mut &s, &mut r) {
            Ok(()) => i32::from_ne_bytes(r) as i64,
            Err(_) => neg(ENODEV),
        }
    }

    /// The device as it is now, its state the device's.
    fn live(&self) -> Result<Descriptor, i64> {
        self.description
            .lock()
            .unwrap()
            .query(&self.dir, self.desc.index)
    }

    /// The masks of event type `kind` and of the types (0), as this file
    /// set them.
    fn masks(&self, c: &mut Client, kind: u16) -> Result<[Option<Mask>; 2], i64> {
        if c.masks.is_none() {
            let mut all = vec![None; EV_CNT];
            for k in 0..EV_CNT as u16 {
                if mask_codes(k as u32) > 0 {
                    let m: Mask = self.request(OP_MASK, k as u64, &[])?;
                    all[k as usize] = (m != Mask([0xff; 96])).then_some(m);
                }
            }
            c.masks = Some(all);
        }
        let m = c.masks.as_ref().unwrap();
        Ok([m[0], m.get(kind as usize).copied().flatten()])
    }

    /// The state the state requests of type `kind` answer from: what the
    /// client has read, the device's after `SYN_DROPPED`, and the device's
    /// for the codes its masks drop.
    fn state(&self, c: &mut Client, kind: u16) -> Result<State, i64> {
        if c.stale {
            c.state = self.live()?.state;
            c.stale = false;
        }
        let [types, codes] = self.masks(c, kind)?;
        if types.is_none() && codes.is_none() {
            return Ok(c.state);
        }
        let live = self.live()?.state;
        let mut masks = vec![None; EV_CNT];
        masks[0] = types;
        masks[kind as usize] = codes;
        let mut st = c.state;
        match kind {
            EV_ABS => {
                for code in 0..ABS_CNT as u16 {
                    if is_masked(&masks, EV_ABS, code) {
                        st.abs[code as usize] = live.abs[code as usize];
                        if is_mt_axis(code) {
                            let i = (code - ABS_MT_TOUCH_MAJOR) as usize;
                            for (slot, l) in st.mt.iter_mut().zip(&live.mt) {
                                slot[i] = l[i];
                            }
                        }
                    }
                }
            }
            _ => {
                let (Some(mine), Some(theirs)) = (st.bits_mut(kind), live.bits(kind)) else {
                    return Ok(st);
                };
                for code in 0..=max_code(kind).unwrap_or(0) {
                    if is_masked(&masks, kind, code) {
                        let (byte, bit) = (code as usize / 8, 1 << (code % 8));
                        mine[byte] = (mine[byte] & !bit) | (theirs[byte] & bit);
                    }
                }
            }
        }
        Ok(st)
    }

    /// `EVIOCSCLOCKID`: a new clock flushes what is queued, which ends with
    /// `SYN_DROPPED` (`evdev_set_clk_type`).
    fn set_clock(&self, fd: i32, c: &mut Client, clock: i32) -> i64 {
        if c.clock == clock {
            return 0;
        }
        c.clock = clock;
        mark(fd, &self.desc, c.clock, self.writable);
        let mut b = 0u8;
        // SAFETY: peeks one byte into a local.
        let queued = unsafe {
            libc::recv(
                fd,
                (&mut b as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        } > 0;
        if !queued {
            return 0;
        }
        let r = self.command(OP_FLUSH, 0, &[]);
        if r < 0 {
            return r;
        }
        // Drop everything up to the server's FLUSH record; the events still
        // change the state, as they did the device's.
        let mut rec = [Record::default(); 1];
        loop {
            // SAFETY: one record into a local.
            let n = unsafe {
                libc::recv(
                    fd,
                    rec.as_mut_ptr().cast(),
                    size_of::<Record>(),
                    libc::MSG_DONTWAIT,
                )
            };
            let n = match n {
                n if n > 0 => n as usize,
                0 => return neg(ENODEV),
                _ if errno::last() == EAGAIN => {
                    fdtab::wait_for(fd, libc::POLLIN);
                    continue;
                }
                _ => return neg(errno::last()),
            };
            if complete(fd, &mut rec, n).is_none() {
                return neg(ENODEV);
            }
            if rec[0].kind == FLUSH {
                return 0;
            }
            self.desc.apply(&mut c.state, &rec[0]);
        }
    }

    /// The device hung up: if its server died, its nodes go too.
    fn gone(&self) {
        server::remove_stale(&self.dir);
    }
}

/// Complete the records of which `n` bytes arrived in `recs`: the server
/// writes whole packets, so the rest of a cut record is on its way.
/// Returns the number of records.
fn complete(fd: i32, recs: &mut [Record], mut n: usize) -> Option<usize> {
    while n % size_of::<Record>() != 0 {
        let rest = size_of::<Record>() - n % size_of::<Record>();
        // SAFETY: completes the record inside the buffer.
        let m = unsafe {
            libc::recv(
                fd,
                recs.as_mut_ptr().cast::<u8>().add(n).cast(),
                rest,
                libc::MSG_DONTWAIT,
            )
        };
        match m {
            0 => return None,
            m if m > 0 => n += m as usize,
            _ if errno::last() == EAGAIN => {
                fdtab::wait_for(fd, libc::POLLIN);
            }
            _ => return None,
        }
    }
    Some(n / size_of::<Record>())
}

/// Mark `fd` as an open file of the device `desc` for [`adopt`]: the
/// `SO_LINGER` marker, and the client id, clock and access in the receive
/// timeout.
fn mark(fd: i32, desc: &Descriptor, clock: i32, writable: bool) {
    let l = libc::linger {
        l_onoff: 0,
        l_linger: MARK,
    };
    let tv = libc::timeval {
        tv_sec: desc.client as libc::time_t,
        tv_usec: (clock + 1) | (writable as i32) << 4,
    };
    // SAFETY: socket options on our socket from locals.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&l as *const libc::linger).cast(),
            size_of::<libc::linger>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
}

/// An evdev socket that arrived across exec (or `SCM_RIGHTS`): its open
/// file again, the device as it is now.
pub fn adopt(fd: i32) {
    let Some(dir) = vfs::input_dir() else { return };
    let mut sa: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut tl = size_of::<libc::timeval>() as libc::socklen_t;
    // SAFETY: the peer's name and a socket option into locals.
    let ok = unsafe {
        libc::getpeername(fd, (&mut sa as *mut libc::sockaddr_un).cast(), &mut len) == 0
            && libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&mut tv as *mut libc::timeval).cast(),
                &mut tl,
            ) == 0
    };
    let name: Vec<u8> = sa
        .sun_path
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let Some(index) = std::str::from_utf8(&name)
        .ok()
        .and_then(|n| n.rsplit('/').next())
        .and_then(index_of)
    else {
        return;
    };
    if !ok {
        return;
    }
    let Some(live) = describe(dir, index) else {
        return;
    };
    let e = Evdev {
        desc: Descriptor {
            client: tv.tv_sec as u64,
            ..live
        },
        dir: dir.to_owned(),
        writable: tv.tv_usec >> 4 & 1 != 0,
        description: Mutex::new(Description::New),
        client: Mutex::new(Client {
            state: live.state,
            clock: (tv.tv_usec & 0xf) - 1,
            revoked: false,
            stale: false,
            masks: None,
        }),
    };
    fdtab::insert(fd, Kind::Evdev(Arc::new(e)));
}

/// Device `index` in `dir` as it is now, its state the device's.
fn describe(dir: &std::path::Path, index: u32) -> Option<Descriptor> {
    let s = connect_in(dir, &format!("event{index}")).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let hello = Hello {
        version: VERSION,
        op: OP_DESCRIBE,
        ..Default::default()
    };
    wire::send(s.as_fd(), wire::bytes(&hello), None).ok()?;
    wire::recv_record::<Descriptor>(s.as_fd()).ok().flatten()
}

/// Nanoseconds to add to a `CLOCK_MONOTONIC` time for `clock`.
fn clock_offset(clock: i32) -> i64 {
    let base = match clock {
        CLOCK_REALTIME => Base::Realtime,
        CLOCK_BOOTTIME => Base::Boottime,
        _ => return 0,
    };
    // A preemption between the two reads would move the offset by its
    // length: take the closest pair.
    let sample = || {
        let before = Base::Monotonic.now() as i64;
        let now = base.now() as i64;
        let gap = Base::Monotonic.now() as i64 - before;
        (gap, now - before - gap / 2)
    };
    let mut best = sample();
    for _ in 0..8 {
        if best.0 < 500 {
            break;
        }
        best = best.min(sample());
    }
    best.1
}

fn evdev_of(fd: i32) -> Option<Arc<Evdev>> {
    match fdtab::get(fd)? {
        Kind::Evdev(e) => Some(e),
        _ => None,
    }
}

/// `openat` of a device node; None for any other path.
pub fn open(r: &Resolved, flags: u64) -> Option<i64> {
    if r.area != Area::Input {
        return None;
    }
    let name = r.guest.rsplit('/').next()?;
    let index = index_of(name)?;
    let dir = PathBuf::from(r.host.to_str().ok()?).parent()?.to_owned();
    let stream = match connect_in(&dir, name) {
        Ok(s) => s,
        // A node whose server has gone is a device that no longer exists,
        // and goes.
        Err(e) if e.raw_os_error() == Some(libc::ECONNREFUSED) => {
            server::remove_stale(&dir);
            return Some(neg(ENODEV));
        }
        Err(e) => {
            return Some(neg(errno::from_darwin(
                e.raw_os_error().unwrap_or(libc::EIO),
            )));
        }
    };
    let on: libc::c_int = 1;
    // SAFETY: setsockopt on our socket with a local int.
    unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(&stream),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&on as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    let hello = Hello {
        version: VERSION,
        op: OP_OPEN,
        ..Default::default()
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let desc = match wire::send(stream.as_fd(), wire::bytes(&hello), None)
        .and_then(|()| wire::recv_record::<Descriptor>(stream.as_fd()))
    {
        Ok(Some(d)) if d.index == index => d,
        _ => return Some(neg(ENODEV)),
    };
    let fd = stream.into_raw_fd();
    let writable = flags & O_ACCMODE != 0;
    mark(fd, &desc, CLOCK_REALTIME, writable);
    // SAFETY: fcntl on the fd we just made (std opens it close-on-exec).
    unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
    fdtab::set_flags(fd, flags & O_NONBLOCK != 0, flags & O_CLOEXEC != 0);
    fdtab::insert(
        fd,
        Kind::Evdev(Arc::new(Evdev {
            desc,
            dir,
            writable,
            description: Mutex::new(Description::New),
            client: Mutex::new(Client {
                state: desc.state,
                clock: CLOCK_REALTIME,
                revoked: false,
                stale: false,
                masks: Some(vec![None; EV_CNT]),
            }),
        })),
    );
    if let Err(error) = fdtab::publish_guest(fd) {
        fdtab::on_close(fd);
        unsafe {
            libc::close(fd);
        }
        return Some(-(error as i64));
    }
    Some(fd as i64)
}

/// read(2) on an evdev fd; None when `fd` is not one.
pub fn read(fd: i32, buf: u64, len: usize) -> Option<i64> {
    Some(evdev_of(fd)?.read(fd, buf, len))
}

/// write(2) on an evdev fd; None when `fd` is not one.
pub fn write(fd: i32, buf: u64, len: usize) -> Option<i64> {
    Some(evdev_of(fd)?.write(fd, buf, len))
}

/// stat of a path under `/dev/input`: a device node is shown as one.
pub fn stat(r: &Resolved, st: &mut libc::stat) {
    if r.area != Area::Input || st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return;
    }
    if let Some(index) = r.guest.rsplit('/').next().and_then(index_of) {
        as_device(st, index);
    }
}

/// fstat of an evdev fd; None when `fd` is not one.
pub fn fstat(fd: i32, st: &mut libc::stat) -> Option<()> {
    let e = evdev_of(fd)?;
    as_device(st, e.desc.index);
    Some(())
}

/// Whether directory fd `fd` is the device directory (its sockets list as
/// character devices).
pub fn is_device_dir(fd: i32) -> bool {
    let Some(dir) = vfs::input_dir() else {
        return false;
    };
    let (mut a, mut b): (libc::stat, libc::stat) = unsafe { std::mem::zeroed() };
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: stats into local buffers.
    let both = unsafe { libc::fstat(fd, &mut a) == 0 && libc::stat(c.as_ptr(), &mut b) == 0 };
    both && (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

/// Directory entries of the device directory: sockets are devices, and
/// the nodes of a server that died are gone.
pub fn fix_types(entries: &mut Vec<Entry>) {
    const DT_SOCK: u8 = 12;
    const DT_CHR: u8 = 2;
    if vfs::input_dir().is_some_and(server::remove_stale) {
        entries.retain(|e| !e.name.starts_with(b"event"));
    }
    for e in entries {
        if e.ty == DT_SOCK {
            e.ty = DT_CHR;
        }
    }
}

/// Resolve a modeled sysfs link used as an ancestor, preserving a link
/// at the end of a path for readlink/lstat.
pub fn canonical(guest: &str) -> Option<String> {
    let rest = guest.strip_prefix("/sys/")?;
    let prefix = ["class/input/", "dev/char/"]
        .into_iter()
        .find(|p| rest.starts_with(p))?;
    let (name, tail) = rest.strip_prefix(prefix)?.split_once('/')?;
    let Node::Link(target) = sys_node(&format!("{prefix}{name}"))? else {
        return None;
    };
    Some(format!("{target}/{tail}"))
}

#[cfg(test)]
mod tests;
