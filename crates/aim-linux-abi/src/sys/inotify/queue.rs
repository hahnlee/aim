//! Decoding the host's events and reading the queue.

use super::*;

/// Decode what the knote of watch `wd` reported.
fn decode(fd: i32, s: &mut State, wd: i32, notes: u32) {
    let mirror = s.mirror();
    let Some(w) = s.watches.get_mut(&wd) else {
        return;
    };
    let mut out = Vec::new();
    let mut touched = None;
    let dir_flag = if w.dir.is_some() { IN_ISDIR } else { 0 };
    if let Some(old) = &mut w.dir {
        if notes & (libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_ATTRIB) != 0 {
            if let Some(changes) = direct::take(w.fd) {
                use std::os::unix::ffi::OsStrExt;
                use std::os::unix::fs::MetadataExt;
                let base = std::path::Path::new(std::ffi::OsStr::from_bytes(w.host.as_bytes()));
                let mut names = HashMap::new();
                for c in changes {
                    names.insert(c.name.clone(), c.mask);
                    out.push((c.mask, c.name, c.cookie));
                }
                for (name, last) in &names {
                    old.remove(name);
                    if let Ok(m) = base
                        .join(std::ffi::OsStr::from_bytes(name))
                        .symlink_metadata()
                    {
                        old.insert(
                            name.clone(),
                            (
                                m.ino(),
                                m.size() as i64,
                                m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                                m.is_dir(),
                            ),
                        );
                        if m.is_file() && m.len() > 0 && last & IN_CREATE != 0 {
                            out.push((IN_MODIFY, name.clone(), 0));
                            out.push((IN_CLOSE_WRITE, name.clone(), 0));
                        }
                    }
                }
                touched = Some(names);
            } else {
                let new = snapshot(&w.host);
                for (name, e) in &new {
                    let isdir = if e.3 { IN_ISDIR } else { 0 };
                    match old.get(name) {
                        None => {
                            out.push((IN_CREATE | isdir, name.clone(), 0));
                            // Written before its knote could see it.
                            if !e.3 && e.1 > 0 {
                                out.push((IN_MODIFY, name.clone(), 0));
                                out.push((IN_CLOSE_WRITE, name.clone(), 0));
                            }
                        }
                        Some(o) if o.0 == e.0 && (o.1, o.2) != (e.1, e.2) && !e.3 => {
                            out.push((IN_MODIFY, name.clone(), 0));
                            out.push((IN_CLOSE_WRITE, name.clone(), 0));
                        }
                        Some(o) if o.0 != e.0 => {
                            out.push((IN_DELETE | if o.3 { IN_ISDIR } else { 0 }, name.clone(), 0));
                            out.push((IN_CREATE | isdir, name.clone(), 0));
                        }
                        _ => {}
                    }
                }
                for (name, o) in old.iter() {
                    if !new.contains_key(name) {
                        out.push((IN_DELETE | if o.3 { IN_ISDIR } else { 0 }, name.clone(), 0));
                    }
                }
                *old = new;
            }
        }
    } else if notes & (libc::NOTE_WRITE | libc::NOTE_EXTEND) != 0 {
        out.push((IN_MODIFY, Vec::new(), 0));
        out.push((IN_CLOSE_WRITE, Vec::new(), 0));
    }
    if let Some(names) = touched {
        if w.mask & (IN_MODIFY | IN_CLOSE_WRITE) != 0 {
            for name in names.into_keys() {
                if let Some(entry) = w.entries.remove(&name) {
                    if let Err(error) = fdtab::close_fork_private(entry) {
                        crate::diag!("inotify private entry close: errno {error}");
                    }
                }
                if w.dir.as_ref().unwrap().get(&name).is_some_and(|e| !e.3) {
                    watch_entry(fd, wd, w, mirror, &name);
                }
            }
        }
    } else if w.dir.is_some() {
        sync_entries(fd, wd, w, mirror);
    }
    if notes & libc::NOTE_ATTRIB != 0 {
        out.push((IN_ATTRIB | dir_flag, Vec::new(), 0));
    }
    if notes & libc::NOTE_RENAME != 0 {
        out.push((IN_MOVE_SELF | dir_flag, Vec::new(), 0));
    }
    let gone = notes & (libc::NOTE_DELETE | libc::NOTE_REVOKE) != 0;
    if gone {
        out.push((IN_DELETE_SELF | dir_flag, Vec::new(), 0));
    }
    let mask = w.mask;
    let mut fired = false;
    for (m, name, cookie) in out {
        if m & mask & IN_ALL_EVENTS != 0 {
            let mut e = event(wd, m, &name);
            e[8..12].copy_from_slice(&cookie.to_ne_bytes());
            s.push(e);
            fired = true;
        }
    }
    if gone || (fired && mask & IN_ONESHOT != 0) {
        remove(fd, s, wd);
    }
}

/// A write into entry `efd` of directory watch `wd`: IN_MODIFY and
/// IN_CLOSE_WRITE for its name, and its snapshot entry updated so the next
/// rescan does not report it again. Its removal and renames come from the
/// directory's own knote.
fn decode_entry(fd: i32, s: &mut State, wd: i32, efd: i32, notes: u32) {
    if notes & (libc::NOTE_WRITE | libc::NOTE_EXTEND) == 0 {
        return;
    }
    let Some(w) = s.watches.get_mut(&wd) else {
        return;
    };
    let Some(name) = w
        .entries
        .iter()
        .find(|(_, f)| **f == efd)
        .map(|(n, _)| n.clone())
    else {
        return;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: our entry fd, local buffer.
    if unsafe { libc::fstat(efd, &mut st) } == 0
        && let Some(e) = w.dir.as_mut().and_then(|d| d.get_mut(&name))
    {
        e.1 = st.st_size;
        e.2 = st.st_mtime * 1_000_000_000 + st.st_mtime_nsec;
    }
    let mask = w.mask;
    let mut fired = false;
    for m in [IN_MODIFY, IN_CLOSE_WRITE] {
        if m & mask != 0 {
            s.push(event(wd, m, &name));
            fired = true;
        }
    }
    if fired && mask & IN_ONESHOT != 0 {
        remove(fd, s, wd);
    }
}

/// Move all pending knote events into the queue; wait for one when
/// `block`.
pub(super) fn collect(fd: i32, s: &mut State, mut block: bool) -> i64 {
    loop {
        let n = collect_some(fd, s, block);
        if n < 32 {
            return n.min(0);
        }
        block = false;
    }
}

/// Up to 32 knote events into the queue: their count, or a negative errno.
fn collect_some(fd: i32, s: &mut State, block: bool) -> i64 {
    let mut evs = [libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }; 32];
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: output array we own.
    let n = unsafe {
        libc::kevent(
            fd,
            std::ptr::null(),
            0,
            evs.as_mut_ptr(),
            evs.len() as i32,
            if block { std::ptr::null() } else { &zero },
        )
    };
    if n < 0 {
        return -(errno::last() as i64);
    }
    for e in &evs[..n as usize] {
        let udata = e.udata as usize;
        if e.filter == libc::EVFILT_VNODE && udata & ENTRY != 0 {
            decode_entry(
                fd,
                s,
                (udata >> 32) as i32 & 0x3fff_ffff,
                udata as u32 as i32,
                e.fflags,
            );
        } else if e.filter == libc::EVFILT_VNODE {
            decode(fd, s, udata as i32, e.fflags);
        }
    }
    n as i64
}

// A sibling read these events. Match whole records before removing
// anything so a delayed notification never consumes an unrelated one.
pub(in crate::sys) fn consume(fd: i32, events: &[u8]) -> i64 {
    if !fdtab::visible(fd) {
        return -(EBADF as i64);
    }
    let ino = match inotify_of(fd) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let mut s = ino.state.lock().unwrap();
    let r = collect(fd, &mut s, false);
    if r < 0 {
        return r;
    }
    let mut remaining = events;
    let mut count = 0;
    for e in &s.queue {
        if remaining.is_empty() {
            break;
        }
        let Some(rest) = remaining.strip_prefix(e.as_slice()) else {
            return -(errno::EIO as i64);
        };
        remaining = rest;
        count += 1;
    }
    if !remaining.is_empty() {
        return -(errno::EIO as i64);
    }
    for _ in 0..count {
        s.pop();
    }
    signal_pending(fd, !s.queue.is_empty());
    ino.unlock(s);
    0
}

/// read(2) on an inotify fd; None when `fd` is not one.
pub fn read(fd: i32, buf: u64, len: usize) -> Option<i64> {
    read_with(fd, buf, len, || fdtab::wait_for(fd, libc::POLLIN))
}

pub(in crate::sys) fn read_with(
    fd: i32,
    buf: u64,
    len: usize,
    mut wait: impl FnMut() -> i64,
) -> Option<i64> {
    let mut ino;
    let (txn, mut s) = loop {
        let Kind::Inotify(queue) = fdtab::get(fd)? else {
            return None;
        };
        ino = queue;
        let txn = match crate::sys::shared_files::begin(false) {
            Ok(t) => t,
            Err(e) => return Some(-(e as i64)),
        };
        let mut s = ino.state.lock().unwrap();
        let r = collect(fd, &mut s, false);
        if r < 0 {
            ino.unlock(s);
            return Some(r);
        }
        if !s.queue.is_empty() {
            break (txn, s);
        }
        if fdtab::nonblocking(fd) {
            signal_pending(fd, false);
            ino.unlock(s);
            return Some(-(EAGAIN as i64));
        }
        ino.unlock(s);
        drop(txn);
        // A vanished reader leaves no extra queue reference on its stack.
        drop(ino);
        let r = wait();
        if r < 0 {
            return Some(r);
        }
    };
    let mut consumed = Vec::new();
    let mut off = 0usize;
    let mut fault = None;
    while let Some(e) = s.queue.front() {
        if off + e.len() > len {
            break;
        }
        // SAFETY: guest buffer of `len` bytes.
        if let Err(error) = unsafe {
            crate::sys::user_memory::copy_bytes(
                e.as_ptr() as *const u8,
                buf.wrapping_add(off as u64) as *mut u8,
                e.len(),
            )
        } {
            fault = Some(error);
            break;
        }
        if txn.is_some() {
            consumed.extend_from_slice(e);
        }
        off += e.len();
        s.pop();
    }
    signal_pending(fd, !s.queue.is_empty());
    ino.unlock(s);
    if let Some(txn) = txn
        && !consumed.is_empty()
    {
        // read holds a private pin. Find a live shared alias of this queue.
        let aliases =
            fdtab::fds_where(|k| matches!(k,Kind::Inotify(other) if Arc::ptr_eq(other,&ino)));
        if let Some((slot, _)) = aliases.into_iter().find(|(slot, _)| fdtab::visible(*slot))
            && let Err(error) = txn.each(|peer| crate::sys::ptrace::consumed(peer, slot, &consumed))
        {
            return Some(-(error as i64));
        }
    }
    if let Some(error) = fault {
        return crate::sys::user_memory::CopyError::copy_error(error);
    }
    Some(if off == 0 {
        -(EINVAL as i64)
    } else {
        off as i64
    })
}

/// Drain vnode notes before Darwin discards the original kqueue.
pub(in crate::sys) fn collect_for_exec(fd: i32, ino: &Inotify) -> Result<(), errno::Errno> {
    let mut s = ino.state.lock().unwrap();
    let result = collect(fd, &mut s, false);
    let ready = s.queue.is_empty() || signal_pending(fd, true);
    let error = (!ready).then(errno::last);
    ino.unlock(s);
    if result < 0 {
        return Err(-result as i32);
    }
    error.map_or(Ok(()), Err)
}

/// FIONREAD: bytes of decoded events ready.
pub fn pending_bytes(fd: i32) -> Option<i64> {
    let Kind::Inotify(ino) = fdtab::get(fd)? else {
        return None;
    };
    let mut s = ino.state.lock().unwrap();
    collect(fd, &mut s, false);
    signal_pending(fd, !s.queue.is_empty());
    let bytes = s.queue.iter().map(|e| e.len() as i64).sum();
    ino.unlock(s);
    Some(bytes)
}

/// inotify_poll: whether inotify fd `fd` has an event to read, None when
/// `fd` is not one. Its kqueue is readable on any vnode note, and a note
/// may decode to nothing (a rescan that finds what an earlier one
/// reported, an event outside the mask); Linux is readable only while
/// events are queued. Collecting clears those notes, so the kqueue stays
/// readable only while the queue is not empty and a level-triggered wait
/// on it sleeps.
pub fn readable(fd: i32) -> Option<bool> {
    pending_bytes(fd).map(|bytes| bytes > 0)
}
