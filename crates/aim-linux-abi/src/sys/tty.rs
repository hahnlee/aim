//! Linux terminal ioctls over Darwin's line discipline.
//!
//! The native PTY owner retains the physical pair and completed output after
//! the final guest slave closes (#1259). Logical locks, open-description flags
//! and controlling sessions belong to that owner. The guest has its own devpts
//! instance, as a Linux container does: the owner numbers the guest's pairs,
//! the lowest free index first (`devpts_new_index`), and `/dev/pts/N` names
//! only the guest pair with index N, whatever the Darwin slave behind it.
//! A number no guest pair holds has no node, and the Mac's own terminals
//! (`/dev/ttysNNN`) have no name in the guest: an inherited one is reached
//! only through the descriptor it was given, and `/proc/self/fd` shows its
//! path outside the guest's devpts, as Linux shows a tty of another devpts
//! instance. termios flags, characters and speeds are translated here.
//!
//! Legacy inherited terminals retain their existing native drain behavior.

use crate::errno::{self, EINVAL, ENOTTY};
use crate::sys::pidns;
use aim_storage::pty_owner::Side;

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TCSBRK: u64 = 0x5409;
const TCFLSH: u64 = 0x540b;
const TIOCSCTTY: u64 = 0x540e;
const TIOCGPGRP: u64 = 0x540f;
const TIOCSPGRP: u64 = 0x5410;
const TIOCGWINSZ: u64 = 0x5413;
const TIOCSWINSZ: u64 = 0x5414;
const TIOCNOTTY: u64 = 0x5422;
const TIOCGSID: u64 = 0x5429;
/// `_IOR('T', 0x30, unsigned int)`.
const TIOCGPTN: u64 = 0x8004_5430;
/// `_IO('T', 0x41)`.
const TIOCGPTPEER: u64 = 0x5441;
/// Linux's `O_NOCTTY`.
const O_NOCTTY: u64 = 0o400;
/// `_IOW('T', 0x31, int)`.
const TIOCSPTLCK: u64 = 0x4004_5431;
const TIOCGPTLCK: u64 = 0x8004_5439;
/// Darwin's `TIOCPTYGNAME`, `_IOR('t', 83, char[128])`: a master's slave.
const DARWIN_TIOCPTYGNAME: libc::c_ulong = 0x4080_7453;

/// The devpts index a guest path `/dev/pts/N` names.
pub fn pts_index(guest: &str) -> Option<u32> {
    let n = guest.strip_prefix("/dev/pts/")?;
    // devpts names are the decimal index alone.
    if n.is_empty() || n.starts_with('+') || (n.len() > 1 && n.starts_with('0')) {
        return None;
    }
    n.parse().ok()
}

/// The Darwin slave behind the guest's `/dev/pts/N`, if a guest pair holds
/// index N.
pub fn pts_host(guest: &str) -> Option<String> {
    let host = super::pty_owner::slave_of_index(pts_index(guest)?)?;
    String::from_utf8(host).ok()
}

/// The guest's name of Darwin slave `host`, if it is a guest pair's.
pub fn pts_guest(host: &str) -> Option<String> {
    host_index(host)?;
    let index = super::pty_owner::index_of_slave(host.as_bytes())?;
    Some(format!("/dev/pts/{index}"))
}

/// Whether directory `fd` is the guest's `/dev/pts`.
pub(super) fn is_pts_dir(fd: i32) -> bool {
    let (host, _) = crate::vfs::lookup("/dev/pts");
    let Ok(path) = std::ffi::CString::new(host.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let (mut a, mut b): (libc::stat, libc::stat) = unsafe { std::mem::zeroed() };
    // SAFETY: stats into local buffers.
    let both = unsafe { libc::fstat(fd, &mut a) == 0 && libc::stat(path.as_ptr(), &mut b) == 0 };
    both && (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

/// devpts' entries for the guest's pairs: each index, a character device
/// with its node's inode.
pub(super) fn pts_entries() -> Result<Vec<super::dir::Entry>, crate::errno::Errno> {
    const DT_CHR: u8 = 2;
    let mut entries = Vec::new();
    for index in super::pty_owner::indices()? {
        let Some(host) = super::pty_owner::slave_of_index(index) else {
            // Released since the listing.
            continue;
        };
        let Ok(host) = std::ffi::CString::new(host) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: stat into a local buffer.
        if unsafe { libc::stat(host.as_ptr(), &mut st) } < 0 {
            continue;
        }
        entries.push(super::dir::Entry::new(st.st_ino, DT_CHR, index.to_string()));
    }
    Ok(entries)
}

/// The number of a Darwin slave name (`ptsname`'s `/dev/ttys%03d`).
fn host_index(host: &str) -> Option<u32> {
    host.strip_prefix("/dev/ttys")?.parse().ok()
}

/// Linux devpts_new_index uses the allocating filesystem identity. Pinned
/// first_stage_init mounts devpts with NULL options, whose slave mode is 0600.
/// Darwin grantpt prepares the physical node; guest attributes belong to its
/// actual allocated inode, not the host user's uid or reusable slave number.
pub(super) fn allocated_master(
    fd: i32,
    identity: &super::cred::Identity,
) -> Result<(), crate::errno::Errno> {
    allocated_attributes(fd, identity, true)
}
pub(super) fn allocated_owned_master(
    fd: i32,
    identity: &super::cred::Identity,
) -> Result<(), crate::errno::Errno> {
    allocated_attributes(fd, identity, false)
}
fn allocated_attributes(
    fd: i32,
    identity: &super::cred::Identity,
    grant: bool,
) -> Result<(), crate::errno::Errno> {
    if !super::attrs::recording() {
        return Ok(());
    }
    let mut name = [0 as libc::c_char; 128];
    if unsafe { libc::ioctl(fd, DARWIN_TIOCPTYGNAME, name.as_mut_ptr()) } != 0 {
        return Err(errno::last());
    }
    if grant && unsafe { libc::grantpt(fd) } != 0 {
        return Err(errno::last());
    }
    let host = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    host_index(host.to_str().map_err(|_| EINVAL)?).ok_or(EINVAL)?;
    super::attrs::allocated_character(
        super::attrs::Host::Path(host),
        super::attrs::Attr {
            uid: Some(identity.uid[3]),
            gid: Some(identity.gid[3]),
            mode: Some(0o600),
        },
    )
}

/// The terminal ioctls; None for a request that is not one.
pub fn ioctl(fd: i32, req: u64, arg: u64) -> Option<i64> {
    if let Some(super::fdtab::Kind::Pty(description)) = super::fdtab::get(fd) {
        if matches!(
            req,
            TCSETS | TCSETSW | TCSETSF | TCSBRK | TCFLSH | TIOCSPGRP | TIOCSWINSZ
        ) {
            if let Err(error) = description.job_control(true, true) {
                return Some(-(error as i64));
            }
        }
        let result = match req {
            TIOCSCTTY => Some(description.claim_tty(arg == 1).map(|_| 0)),
            TIOCNOTTY => Some(description.detach_tty().map(|_| 0)),
            TIOCGSID | TIOCGPGRP => Some(description.tty_session().and_then(|(sid, pgrp)| {
                let id = pidns::guest_pid(if req == TIOCGSID { sid } else { pgrp })
                    .map_err(|error| -error as crate::errno::Errno)?;
                super::user_memory::write_exact(arg, &id.to_le_bytes()).map(|_| 0)
            })),
            TIOCSPGRP => Some(super::user_memory::read_exact(arg, 4).and_then(|bytes| {
                let pgrp = i32::from_le_bytes(bytes.try_into().unwrap());
                if pgrp < 0 {
                    return Err(crate::errno::EINVAL);
                }
                let pgrp =
                    pidns::syscall_pid(pgrp).map_err(|error| -error as crate::errno::Errno)?;
                description.set_foreground(pgrp).map(|_| 0)
            })),
            TIOCGPTN => Some(if description.side() == Side::Master {
                description.index().and_then(|index| {
                    super::user_memory::write_exact(arg, &index.to_le_bytes()).map(|_| 0)
                })
            } else {
                Err(ENOTTY)
            }),
            // ptm_open_peer: the slave of this master, as an open of its
            // devpts node with O_NOCTTY.
            TIOCGPTPEER => Some(if description.side() == Side::Master {
                let flags = arg | O_NOCTTY;
                description
                    .open_slave(flags)
                    .and_then(|slave| super::pty_owner::publish(slave, flags))
                    .map(i64::from)
            } else {
                Err(errno::EIO)
            }),
            TIOCGPTLCK => Some(description.slave_lock(None).and_then(|locked| {
                super::user_memory::write_exact(arg, &i32::from(locked).to_le_bytes()).map(|_| 0)
            })),
            TIOCSPTLCK => Some(super::user_memory::read_exact(arg, 4).and_then(|bytes| {
                description
                    .slave_lock(Some(i32::from_le_bytes(bytes.try_into().unwrap()) != 0))
                    .map(|_| 0)
            })),
            _ => None,
        };
        if let Some(result) = result {
            return Some(result.unwrap_or_else(|error| -(error as i64)));
        }
    }
    if !matches!(
        req,
        TCGETS
            | TCSETS
            | TCSETSW
            | TCSETSF
            | TCSBRK
            | TCFLSH
            | TIOCSCTTY
            | TIOCGPGRP
            | TIOCSPGRP
            | TIOCGWINSZ
            | TIOCSWINSZ
            | TIOCNOTTY
            | TIOCGSID
            | TIOCGPTN
            | TIOCSPTLCK
    ) {
        return None;
    }
    // SAFETY: host terminal calls on a guest fd; `arg` is the guest's
    // buffer for the request, as the kernel would read or write it.
    Some(unsafe {
        if libc::isatty(fd) != 1 {
            return Some(-(ENOTTY as i64));
        }
        match req {
            TCGETS => {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut t) < 0 {
                    return Some(-(errno::last() as i64));
                }
                super::user_memory::write_exact(arg, &to_linux(&t))
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            TCSETS | TCSETSW | TCSETSF => {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut t) < 0 {
                    return Some(-(errno::last() as i64));
                }
                let bytes = match super::user_memory::read_exact(arg, LINUX_TERMIOS) {
                    Ok(bytes) => bytes,
                    Err(error) => return Some(-(error as i64)),
                };
                from_linux(bytes.as_slice().try_into().unwrap(), &mut t);
                let when = match req {
                    TCSETS => libc::TCSANOW,
                    TCSETSW => libc::TCSADRAIN,
                    _ => libc::TCSAFLUSH,
                };
                errno::check(libc::tcsetattr(fd, when, &t) as i64)
            }
            // tcdrain is TCSBRK with a non-zero argument; zero sends a break.
            TCSBRK if arg != 0 => errno::check(libc::tcdrain(fd) as i64),
            TCSBRK => errno::check(libc::tcsendbreak(fd, 0) as i64),
            TCFLSH => match arg {
                0..=2 => errno::check(libc::tcflush(
                    fd,
                    [libc::TCIFLUSH, libc::TCOFLUSH, libc::TCIOFLUSH][arg as usize],
                ) as i64),
                _ => -(EINVAL as i64),
            },
            TIOCSCTTY => {
                errno::check(libc::ioctl(fd, libc::TIOCSCTTY.into(), arg as libc::c_int) as i64)
            }
            TIOCNOTTY => errno::check(libc::ioctl(fd, libc::TIOCNOTTY) as i64),
            TIOCGPGRP => {
                let pgrp = libc::tcgetpgrp(fd);
                if pgrp < 0 {
                    return Some(-(errno::last() as i64));
                }
                super::user_memory::write_exact(arg, &pidns::id_in_ns(pgrp).to_le_bytes())
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            TIOCGSID => {
                let sid = libc::tcgetsid(fd);
                if sid < 0 {
                    return Some(-(errno::last() as i64));
                }
                super::user_memory::write_exact(arg, &pidns::id_in_ns(sid).to_le_bytes())
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            TIOCSPGRP => {
                let bytes = match super::user_memory::read_exact(arg, 4) {
                    Ok(bytes) => bytes,
                    Err(error) => return Some(-(error as i64)),
                };
                errno::check(
                    libc::tcsetpgrp(fd, i32::from_le_bytes(bytes.try_into().unwrap())) as i64,
                )
            }
            TIOCGWINSZ | TIOCSWINSZ => {
                // struct winsize has the same layout on both kernels.
                let host = if req == TIOCGWINSZ {
                    libc::TIOCGWINSZ
                } else {
                    libc::TIOCSWINSZ
                };
                let mut size: libc::winsize = std::mem::zeroed();
                if req == TIOCSWINSZ {
                    let bytes = match super::user_memory::read_exact(
                        arg,
                        std::mem::size_of::<libc::winsize>(),
                    ) {
                        Ok(bytes) => bytes,
                        Err(error) => return Some(-(error as i64)),
                    };
                    size = std::ptr::read_unaligned(bytes.as_ptr().cast());
                }
                let result = errno::check(libc::ioctl(fd, host, &mut size) as i64);
                if result < 0 || req == TIOCSWINSZ {
                    result
                } else {
                    let bytes = std::slice::from_raw_parts(
                        (&size as *const libc::winsize).cast::<u8>(),
                        std::mem::size_of::<libc::winsize>(),
                    );
                    super::user_memory::write_exact(arg, bytes)
                        .map(|_| 0)
                        .unwrap_or_else(|error| -(error as i64))
                }
            }
            TIOCGPTN => {
                let mut name = [0 as libc::c_char; 128];
                if libc::ioctl(fd, DARWIN_TIOCPTYGNAME, name.as_mut_ptr()) != 0 {
                    // Not a master.
                    return Some(-(ENOTTY as i64));
                }
                // A Darwin master the owner does not hold is another devpts
                // instance's; its index is that instance's.
                let name = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy();
                let Some(n) = host_index(&name) else {
                    return Some(-(ENOTTY as i64));
                };
                super::user_memory::write_exact(arg, &n.to_le_bytes())
                    .map(|_| 0)
                    .unwrap_or_else(|error| -(error as i64))
            }
            // TIOCSPTLCK with 0 unlocks; the host has no way to lock again.
            _ => {
                let bytes = match super::user_memory::read_exact(arg, 4) {
                    Ok(bytes) => bytes,
                    Err(error) => return Some(-(error as i64)),
                };
                if i32::from_le_bytes(bytes.try_into().unwrap()) != 0 {
                    return Some(-(EINVAL as i64));
                }
                // Darwin's slave opens only after grantpt; devpts needs none.
                let mut name = [0 as libc::c_char; 128];
                let allocated = if super::attrs::recording()
                    && libc::ioctl(fd, DARWIN_TIOCPTYGNAME, name.as_mut_ptr()) == 0
                {
                    match super::attrs::character_attributes(super::attrs::Host::Path(
                        std::ffi::CStr::from_ptr(name.as_ptr()),
                    )) {
                        Ok(attributes) => attributes.is_some(),
                        Err(error) => return Some(-(error as i64)),
                    }
                } else {
                    false
                };
                // Allocation already performed grantpt. Repeating it would
                // change the devfs cookie after guest ownership was recorded.
                if !allocated && libc::grantpt(fd) != 0 {
                    return Some(-(errno::last() as i64));
                }
                errno::check(libc::unlockpt(fd) as i64)
            }
        }
    })
}

/// Native-owned PTYs retain their output after this process exits. For
/// legacy terminals, output still held for a pty master
/// is read first. Linux keeps a slave's output for the master after the
/// slave's last close; Darwin's master reads end-of-file once its slave is
/// closed or its session leader exits, and the output is lost (an adbd
/// subprocess's, when it exits before adbd reads). So the process waits
/// until the master has read it, or closed.
pub fn drain_on_exit() {
    for fd in super::fd_visibility::visible() {
        if matches!(super::fdtab::get(fd), Some(super::fdtab::Kind::Pty(_))) {
            continue;
        }
        let mut queued: libc::c_int = 0;
        // SAFETY: host terminal calls on this process's own fds.
        unsafe {
            if libc::isatty(fd) == 1
                && libc::ioctl(fd, libc::TIOCOUTQ, &mut queued) == 0
                && queued > 0
            {
                libc::tcdrain(fd);
            }
        }
    }
}

/// `sizeof(struct termios)` on arm64 Linux: four `tcflag_t`, `c_line` and
/// 19 control characters.
const LINUX_TERMIOS: usize = 36;

/// (Linux bit, Darwin bit) of each mode flag that both have.
const IFLAG: &[(u32, libc::tcflag_t)] = &[
    (0o1, libc::IGNBRK),
    (0o2, libc::BRKINT),
    (0o4, libc::IGNPAR),
    (0o10, libc::PARMRK),
    (0o20, libc::INPCK),
    (0o40, libc::ISTRIP),
    (0o100, libc::INLCR),
    (0o200, libc::IGNCR),
    (0o400, libc::ICRNL),
    (0o2000, libc::IXON),
    (0o4000, libc::IXANY),
    (0o10000, libc::IXOFF),
    (0o20000, libc::IMAXBEL),
    (0o40000, libc::IUTF8),
];
const OFLAG: &[(u32, libc::tcflag_t)] = &[
    (0o1, libc::OPOST),
    (0o4, libc::ONLCR),
    (0o10, libc::OCRNL),
    (0o20, libc::ONOCR),
    (0o40, libc::ONLRET),
    (0o100, libc::OFILL),
    (0o200, libc::OFDEL),
];
const CFLAG: &[(u32, libc::tcflag_t)] = &[
    (0o100, libc::CSTOPB),
    (0o200, libc::CREAD),
    (0o400, libc::PARENB),
    (0o1000, libc::PARODD),
    (0o2000, libc::HUPCL),
    (0o4000, libc::CLOCAL),
    (0o20000000000, libc::CRTSCTS),
];
const LFLAG: &[(u32, libc::tcflag_t)] = &[
    (0o1, libc::ISIG),
    (0o2, libc::ICANON),
    (0o10, libc::ECHO),
    (0o20, libc::ECHOE),
    (0o40, libc::ECHOK),
    (0o100, libc::ECHONL),
    (0o200, libc::NOFLSH),
    (0o400, libc::TOSTOP),
    (0o1000, libc::ECHOCTL),
    (0o2000, libc::ECHOPRT),
    (0o4000, libc::ECHOKE),
    (0o10000, libc::FLUSHO),
    (0o40000, libc::PENDIN),
    (0o100000, libc::IEXTEN),
    (0o200000, libc::EXTPROC),
];
/// Linux's `CSIZE` (`CS5` to `CS8` in steps of 0o20).
const LINUX_CSIZE: u32 = 0o60;
/// Linux's `CBAUD`: the speed's code in `c_cflag`.
const LINUX_CBAUD: u32 = 0o10017;
/// (Linux speed code, speed).
const SPEEDS: &[(u32, libc::speed_t)] = &[
    (0, 0),
    (0o1, 50),
    (0o2, 75),
    (0o3, 110),
    (0o4, 134),
    (0o5, 150),
    (0o6, 200),
    (0o7, 300),
    (0o10, 600),
    (0o11, 1200),
    (0o12, 1800),
    (0o13, 2400),
    (0o14, 4800),
    (0o15, 9600),
    (0o16, 19200),
    (0o17, 38400),
    (0o10001, 57600),
    (0o10002, 115200),
    (0o10003, 230400),
];
/// (Linux index, Darwin index) of each control character both have:
/// VINTR, VQUIT, VERASE, VKILL, VEOF, VTIME, VMIN, VSTART, VSTOP, VSUSP,
/// VEOL, VREPRINT, VDISCARD, VWERASE, VLNEXT, VEOL2.
const CC: &[(usize, usize)] = &[
    (0, libc::VINTR),
    (1, libc::VQUIT),
    (2, libc::VERASE),
    (3, libc::VKILL),
    (4, libc::VEOF),
    (5, libc::VTIME),
    (6, libc::VMIN),
    (8, libc::VSTART),
    (9, libc::VSTOP),
    (10, libc::VSUSP),
    (11, libc::VEOL),
    (12, libc::VREPRINT),
    (13, libc::VDISCARD),
    (14, libc::VWERASE),
    (15, libc::VLNEXT),
    (16, libc::VEOL2),
];

fn flags_to_linux(host: libc::tcflag_t, table: &[(u32, libc::tcflag_t)]) -> u32 {
    table
        .iter()
        .filter(|(_, h)| host & h == *h)
        .fold(0, |linux, (l, _)| linux | l)
}

/// `host` with the bits of `table` replaced by those `linux` has.
fn flags_from_linux(
    linux: u32,
    host: libc::tcflag_t,
    table: &[(u32, libc::tcflag_t)],
) -> libc::tcflag_t {
    table.iter().fold(
        host,
        |host, (l, h)| {
            if linux & l != 0 { host | h } else { host & !h }
        },
    )
}

fn to_linux(t: &libc::termios) -> [u8; LINUX_TERMIOS] {
    let size = (t.c_cflag & libc::CSIZE) >> libc::CSIZE.trailing_zeros();
    let speed = SPEEDS
        .iter()
        .find(|(_, s)| *s == t.c_ospeed)
        .map_or(0o17, |(code, _)| *code);
    let words = [
        flags_to_linux(t.c_iflag, IFLAG),
        flags_to_linux(t.c_oflag, OFLAG),
        flags_to_linux(t.c_cflag, CFLAG) | (size as u32) << 4 | speed,
        flags_to_linux(t.c_lflag, LFLAG),
    ];
    let mut out = [0u8; LINUX_TERMIOS];
    for (i, w) in words.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
    }
    // c_line (N_TTY) stays 0.
    for &(l, h) in CC {
        out[17 + l] = t.c_cc[h];
    }
    out
}

fn from_linux(linux: &[u8; LINUX_TERMIOS], t: &mut libc::termios) {
    let word = |i: usize| u32::from_ne_bytes(linux[i * 4..i * 4 + 4].try_into().unwrap());
    let cflag = word(2);
    t.c_iflag = flags_from_linux(word(0), t.c_iflag, IFLAG);
    t.c_oflag = flags_from_linux(word(1), t.c_oflag, OFLAG);
    t.c_cflag = flags_from_linux(cflag, t.c_cflag, CFLAG) & !libc::CSIZE
        | ((cflag & LINUX_CSIZE) as libc::tcflag_t >> 4) << libc::CSIZE.trailing_zeros();
    t.c_lflag = flags_from_linux(word(3), t.c_lflag, LFLAG);
    if let Some((_, speed)) = SPEEDS.iter().find(|(code, _)| *code == cflag & LINUX_CBAUD) {
        t.c_ispeed = *speed;
        t.c_ospeed = *speed;
    }
    for &(l, h) in CC {
        t.c_cc[h] = linux[17 + l];
    }
}

#[cfg(test)]
mod tests;
