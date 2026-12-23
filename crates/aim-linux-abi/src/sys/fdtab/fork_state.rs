//! The table a forked child restores.

use super::fork_files::RESTORED_PRIVATE;
use super::*;

#[cfg(test)]
pub(in crate::sys) fn fork_save(w: &mut crate::sys::fork_state::Writer) {
    fork_save_slots(w, &crate::sys::fd_visibility::visible())
}

/// Fork: every fd's kind, with fds that share an object (dup'ed ones)
/// sharing it again in the child, and the layer's hidden fds. The fds
/// themselves are inherited. Knobs retain their typed owners.
/// Evdev and binder fds stay plain fds because
/// an input device is opened again, and a binder file is the parent's
/// process of the driver.
pub(in crate::sys) fn fork_save_slots(w: &mut crate::sys::fork_state::Writer, slots: &[i32]) {
    save_kinds(w, slots);
    // Private targets are installed from the explicit fork receipt before the
    // runtime starts. Parent-only guards and transient pins are not inherited.
    w.seq(std::iter::empty::<i32>(), |w, fd| w.i32(fd));
    w.seq(slots.iter(), |w, &fd| w.i32(fd));
    crate::sys::fasync::fork_save_slots(w, slots);
}

pub(in crate::sys) fn save_kinds(w: &mut crate::sys::fork_state::Writer, slots: &[i32]) {
    let table = TABLE.read();
    let mut objects: Vec<*const ()> = Vec::new();
    let mut entries: Vec<(i32, &Kind, usize, bool)> = Vec::new();
    for fd in slots {
        let Some(k) = table.get(fd) else { continue };
        let p = match k {
            Kind::Regular(a) => Arc::as_ptr(a) as *const (),
            Kind::Pty(a) => Arc::as_ptr(a) as *const (),
            Kind::Event(a) => Arc::as_ptr(a) as *const (),
            Kind::Timer(a) => Arc::as_ptr(a) as *const (),
            Kind::Signal(a) => Arc::as_ptr(a) as *const (),
            Kind::Sock(a) => Arc::as_ptr(a) as *const (),
            Kind::Epoll(a) => Arc::as_ptr(a) as *const (),
            Kind::Inotify(a) => Arc::as_ptr(a) as *const (),
            Kind::Dir(a) => Arc::as_ptr(a) as *const (),
            Kind::Kmsg(a) => Arc::as_ptr(a) as *const (),
            Kind::Cgroup(a) => Arc::as_ptr(a) as *const (),
            Kind::PidFd(a) => Arc::as_ptr(a) as *const (),
            Kind::Snapshot(a) => Arc::as_ptr(a) as *const (),
            Kind::Control(a) => Arc::as_ptr(a) as *const (),
            Kind::TracePipe(a) => Arc::as_ptr(a) as *const (),
            Kind::Memory(o) => Arc::as_ptr(o).cast(),
            Kind::Bpf(o) => Arc::as_ptr(o).cast(),
            Kind::Ashmem(o) => Arc::as_ptr(o).cast(),
            Kind::SyncFile | Kind::Random | Kind::ProcMem(_) | Kind::Path(_) => std::ptr::null(),
            Kind::Evdev(_) | Kind::Binder(_) => continue,
        };
        let (i, new) = match objects.iter().position(|&o| !p.is_null() && o == p) {
            Some(i) => (i, false),
            None => {
                objects.push(p);
                (objects.len() - 1, true)
            }
        };
        entries.push((*fd, k, i, new));
    }
    // Objects first seen at a lower index come first in the child too.
    entries.sort_by_key(|e| (e.2, !e.3));
    w.seq(entries.into_iter(), |w, (fd, k, i, new)| {
        w.i32(fd);
        w.u64(i as u64);
        w.bool(new);
        if !new {
            return;
        }
        match k {
            Kind::Regular(description) => {
                w.u32(11);
                w.u64(description.flags);
                w.opt(description.writer.as_ref(), |w, writer| {
                    use std::os::fd::AsRawFd;
                    let target = writer.descriptor().as_raw_fd();
                    w.retain_private(target);
                    w.i32(target);
                });
            }
            Kind::Pty(description) => {
                use std::os::fd::AsRawFd;
                w.u32(12);
                match description.carrier() {
                    Ok(carrier) => {
                        let fd = carrier.as_raw_fd();
                        w.retain_private(fd);
                        w.i32(fd);
                    }
                    Err(error) => {
                        w.error(error);
                        w.i32(-1);
                    }
                }
            }
            Kind::Event(e) => {
                w.u32(0);
                event::save_event(e, w);
            }
            Kind::Timer(t) => {
                w.u32(1);
                event::save_timer(t, w);
            }
            Kind::Signal(description) => {
                use std::os::fd::AsRawFd;
                w.u32(18);
                let shared = crate::sys::signalfd::shared(description).as_raw_fd();
                w.retain_private(shared);
                w.i32(shared);
            }
            Kind::Sock(s) => {
                w.u32(2);
                net::save_sock(s, w);
            }
            Kind::Epoll(e) => {
                w.u32(3);
                epoll::save(e, w);
            }
            Kind::Inotify(i) => {
                w.u32(4);
                inotify::save(i, w);
            }
            Kind::Dir(d) => {
                w.u32(5);
                crate::sys::dir::save(&d.lock().unwrap(), w);
            }
            Kind::Memory(_) => w.u32(28),
            Kind::SyncFile => w.u32(7),
            Kind::Random => w.u32(8),
            Kind::Ashmem(open) => {
                w.u32(13);
                w.u64(open.id);
            }
            Kind::Bpf(_) => w.u32(22),
            Kind::ProcMem(_) => w.u32(16),
            Kind::Path(path) => {
                w.u32(10);
                w.u64(path.flags);
                w.opt(path.mount.as_ref(), |w, mount| w.str(mount));
                w.opt(path.reference.as_ref(), |w, reference| {
                    w.bytes(&reference.encode())
                });
            }
            Kind::TracePipe(open) => {
                w.u32(20);
                open.save(w);
            }
            Kind::Kmsg(open) => {
                w.u32(14);
                w.bool(matches!(**open, crate::sys::kmsg::Open::Proc));
            }
            Kind::Control(owner) => {
                w.u32(17);
                w.path(owner);
            }
            Kind::Cgroup(open) => {
                w.u32(15);
                crate::sys::cgroup::save_open(w, open);
            }
            Kind::PidFd(pidfd) => {
                w.u32(21);
                pidfd.save(w);
            }
            Kind::Snapshot(open) => {
                w.u32(23);
                w.str(&open.name);
            }
            Kind::Evdev(_) | Kind::Binder(_) => unreachable!(),
        }
    });
}

pub(in crate::sys) fn restore_kinds(r: &mut crate::sys::fork_state::Reader) {
    let mut objects: Vec<Kind> = Vec::new();
    let mut inherited_writers = Vec::new();
    let entries = r.seq(|r| {
        let fd = r.i32();
        let i = r.u64() as usize;
        if !r.bool() {
            return (fd, objects.get(i).cloned());
        }
        let k = match r.u32() {
            0 => match event::load_event(r) {
                Some(e) => Kind::Event(e),
                None => return (fd, None),
            },
            1 => Kind::Timer(event::load_timer(r)),
            2 => Kind::Sock(net::load_sock(r)),
            3 => Kind::Epoll(epoll::load(r)),
            4 => Kind::Inotify(inotify::load(r)),
            5 => Kind::Dir(Arc::new(Mutex::new(crate::sys::dir::load(r)))),
            7 => Kind::SyncFile,
            8 => Kind::Random,
            13 => Kind::Ashmem(crate::sys::ashmem::Open::new(r.u64())),
            22 => match crate::sys::bpf::Description::from_fd(fd) {
                Some(open) => Kind::Bpf(open),
                None => {
                    r.fail_descriptor("bpf", fd, crate::errno::EBADF);
                    return (fd, None);
                }
            },
            18 => {
                let shared = r.i32();
                if !inherited_writers.contains(&shared) {
                    inherited_writers.push(shared);
                }
                match crate::sys::signalfd::load(shared) {
                    Ok(description) => Kind::Signal(description),
                    Err(error) => {
                        r.fail_descriptor("signalfd", fd, error);
                        return (fd, None);
                    }
                }
            }
            16 => match crate::sys::proc_mem::Open::load(fd) {
                Ok(open) => Kind::ProcMem(open),
                Err(error) => {
                    r.fail_descriptor("proc-mem", fd, error);
                    return (fd, None);
                }
            },
            20 => match crate::sys::tracefs::Open::load(r) {
                Ok(open) => Kind::TracePipe(open),
                Err(error) => {
                    r.fail_descriptor("trace-pipe", fd, error);
                    return (fd, None);
                }
            },
            23 => Kind::Snapshot(crate::sys::control::Snapshot::named(&r.str())),
            21 => Kind::PidFd(crate::sys::wait::PidFd::load(r)),
            14 => Kind::Kmsg(Arc::new(crate::sys::kmsg::Open::restore(r.bool()))),
            // A group removed since keeps its open files as plain ones.
            15 => match crate::sys::cgroup::restore_open(r) {
                Some(open) => Kind::Cgroup(open),
                None => return (fd, None),
            },
            17 => Kind::Control(Arc::new(r.path())),
            10 => {
                let flags = r.u64();
                let mount = r.opt(|r| r.str());
                let reference =
                    r.opt(|r| aim_binder_host::path_file::PathReference::decode(&r.bytes()));
                let reference = match reference.transpose() {
                    Ok(reference) => reference,
                    Err(error) => {
                        eprintln!("path reference fork restore: {error}");
                        r.invalidate();
                        return (fd, None);
                    }
                };
                Kind::Path(Arc::new(PathDescription {
                    flags,
                    mount,
                    reference,
                    proof: Mutex::new(None),
                }))
            }
            11 => {
                let flags = r.u64();
                let writer = r.opt(|r| r.i32());
                if let Some(fd) = writer {
                    if !inherited_writers.contains(&fd) {
                        inherited_writers.push(fd);
                    }
                }
                match crate::sys::regular_file::restore(fd, flags, writer) {
                    Ok(description) => Kind::Regular(description),
                    Err(error) => {
                        r.fail_descriptor("regular", fd, error);
                        return (fd, None);
                    }
                }
            }
            12 => {
                let carrier = r.i32();
                if !inherited_writers.contains(&carrier) {
                    inherited_writers.push(carrier);
                }
                match crate::sys::pty_owner::restore(unsafe {
                    std::os::fd::BorrowedFd::borrow_raw(carrier)
                }) {
                    Ok(description) => Kind::Pty(description),
                    Err(error) => {
                        r.fail_descriptor("pty", fd, error);
                        return (fd, None);
                    }
                }
            }
            28 => match memfd::native::resolve(fd) {
                Ok(o) => Kind::Memory(o),
                Err(e) => {
                    r.fail_descriptor("memfd", fd, e);
                    return (fd, None);
                }
            },
            _ => {
                r.fail_descriptor("unknown", fd, crate::errno::EINVAL);
                return (fd, None);
            }
        };
        objects.push(k.clone());
        (fd, Some(k))
    });
    for (fd, k) in entries {
        if let Some(k) = k {
            if let Kind::Signal(description) = &k
                && let Err(error) = crate::sys::signalfd::install(fd, description)
            {
                r.fail_descriptor("signalfd", fd, error);
                continue;
            }
            insert(fd, k);
        }
    }
    RESTORED_PRIVATE.with(|targets| targets.borrow_mut().extend(inherited_writers));
}

pub(in crate::sys) fn fork_restore(r: &mut crate::sys::fork_state::Reader) {
    restore_kinds(r);
    keep_inherited_hidden(r.seq(|r| r.i32()));
    let visible = r.seq(|r| r.i32());
    for fd in visible {
        if let Err(error) = publish_existing(fd) {
            r.fail_descriptor("publish", fd, error);
        }
    }
    crate::sys::fasync::fork_restore(r);
    for fd in crate::sys::fd_visibility::visible() {
        if crate::sys::fuse_device::adopt(fd) {
            continue;
        }
        if !is_hidden(fd) && crate::sys::fuse::marker(fd) == Some(crate::sys::fuse::FILE_MARKER) {
            if let Err(error) = crate::sys::fuse_client::adopt(fd) {
                set_slow(fd, true);
                eprintln!("inherited FUSE descriptor adoption failed: {error}");
            }
        }
    }
}

/// Fork child: hide the parent's hidden fds that came along, beside this
/// process's own. One that did not (a kqueue, such as the timer kqueue)
/// is a free number the guest may get.
pub(super) fn keep_inherited_hidden(parent: Vec<i32>) {
    let mut hidden = HIDDEN.lock().unwrap();
    for fd in parent {
        // SAFETY: plain fcntl on a possibly closed fd.
        if !hidden.contains(&fd) && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0 {
            hidden.push(fd);
        }
    }
}
