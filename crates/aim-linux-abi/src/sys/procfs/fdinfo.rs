//! `/proc/<pid>/fdinfo/<fd>` (fs/proc/fd.c).

use super::process::fd_link;
use super::*;

/// This process's `fdinfo/<fd>`: `seq_show`'s lines, then the file's own
/// (`show_fdinfo`). None: no such fd.
pub(in crate::sys) fn fdinfo(fd: i32) -> Option<String> {
    const F_GETFD: u64 = 1;
    const F_GETFL: u64 = 3;
    const FD_CLOEXEC: i64 = 1;
    let link = fd_link(fd)?;
    let st = crate::sys::fs::stat_fd(fd).ok()?;
    let fcntl = |cmd| crate::sys::fs::fcntl([fd as u64, cmd, 0, 0, 0, 0]);
    let (flags, fd_flags) = (fcntl(F_GETFL), fcntl(F_GETFD));
    if flags < 0 || fd_flags < 0 {
        return None;
    }
    let cloexec = if fd_flags & FD_CLOEXEC != 0 {
        crate::sys::fs::O_CLOEXEC
    } else {
        0
    };
    let pos = crate::sys::fs::position(fd);
    let own = match fdtab::get(fd) {
        Some(Kind::Event(event)) => Some(event.fdinfo(st.st_ino)),
        Some(Kind::Timer(timer)) => timer.fdinfo(),
        Some(Kind::Signal(signal)) => Some(signal.fdinfo()),
        Some(Kind::Epoll(epoll)) => Some(epoll.fdinfo()),
        Some(Kind::Inotify(inotify)) => Some(inotify.fdinfo()),
        Some(Kind::PidFd(pidfd)) => Some(pidfd.fdinfo()),
        Some(Kind::Bpf(_)) => crate::sys::bpf::fdinfo(fd),
        _ => crate::sys::dma_heap::fdinfo(fd),
    };
    let internal =
        own.is_some() || !link.starts_with('/') || matches!(fdtab::get(fd), Some(Kind::Memory(_)));
    let mount = if internal { 0 } else { mount_id(&link)? };
    Some(format!(
        "pos:\t{pos}\nflags:\t0{:o}\nmnt_id:\t{mount}\nino:\t{}\n{}",
        flags as u64 | cloexec,
        st.st_ino,
        own.unwrap_or_default()
    ))
}

/// The mount that shows `guest`, as `mountinfo` numbers it. The kernel's
/// internal mounts (anonymous inodes, sockets, pipes, dma-bufs) are not in
/// that table; theirs is 0.
fn mount_id(guest: &str) -> Option<u64> {
    let at = vfs::mount_point(guest)?;
    let points = process_mount_points(pid()).ok()?;
    Some((points.iter().rev().find(|point| point.guest == at)).map_or(0, |point| point.id))
}
