//! Readiness of the files Darwin's poll and kqueue refuse as invalid.

use super::*;

/// A file without a poll operation (`DEFAULT_POLLMASK`), which epoll
/// refuses.
pub(in crate::sys) const DEFAULT: i16 = POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM;

/// The host devices of the guest's memory and random ones, with what Linux
/// polls them as. `random_poll` of a seeded pool is only readable;
/// `/dev/urandom` has none.
static DEVICES: std::sync::LazyLock<Vec<(libc::dev_t, i16)>> = std::sync::LazyLock::new(|| {
    [
        (c"/dev/null", DEFAULT),
        (c"/dev/zero", DEFAULT),
        (c"/dev/urandom", DEFAULT),
        (c"/dev/random", POLLIN | POLLRDNORM),
    ]
    .into_iter()
    .filter_map(|(path, events)| {
        // SAFETY: a NUL-terminated path and a local buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        (unsafe { libc::stat(path.as_ptr(), &mut st) } == 0).then_some((st.st_rdev, events))
    })
    .collect()
});

/// The events host `fd` always has, if it is a regular file, a directory or
/// such a device. Darwin adds POLLPRI to a regular file's.
pub(in crate::sys) fn always(fd: i32, kind: Option<&crate::sys::fdtab::Kind>) -> Option<i16> {
    use crate::sys::fdtab::Kind;
    if !matches!(
        kind,
        None | Some(Kind::Regular(_) | Kind::Dir(_) | Kind::Random)
    ) {
        return None;
    }
    // SAFETY: fstat into a local buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return None;
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG | libc::S_IFDIR => Some(DEFAULT),
        libc::S_IFCHR => DEVICES
            .iter()
            .find(|(device, _)| *device == st.st_rdev)
            .map(|&(_, events)| events),
        _ => None,
    }
}
