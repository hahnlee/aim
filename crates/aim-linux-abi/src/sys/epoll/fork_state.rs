//! Epoll instances across fork and exec.

use super::ctl::needs_peer;
use super::interest::{apply, changes, pty_changes};
use super::*;

/// Fork: an epoll is its interest list (its kqueue is made again in the
/// child, by [`after_fork_child`]).
pub(in crate::sys) fn save(ep: &Epoll, w: &mut crate::sys::fork_state::Writer) {
    w.u64(ep.id);
    w.opt(ep.group.get(), |w, group| w.i32(group.fd()));
    let interest = ep.interest.lock().unwrap();
    w.bool(needs_peer(ep, &interest));
    let live: Vec<_> = interest.iter().filter(|(fd, i)| i.current(**fd)).collect();
    w.seq(live.into_iter(), |w, (fd, i)| {
        w.i32(*fd);
        w.u32(i.events);
        w.u64(i.data);
        w.bool(i.disabled);
    });
    drop(interest);
    let ptys = ep.ptys.lock().unwrap();
    w.seq(ptys.iter(), |w, pty| {
        w.i32(pty.fd);
        w.u64(pty.tag);
        w.bytes(&pty.identity.to_bytes());
        w.u32(pty.interest.events);
        w.u64(pty.interest.data);
        w.bool(pty.interest.disabled);
        pty.watch.save(w);
    });
}

pub(in crate::sys) fn load(r: &mut crate::sys::fork_state::Reader) -> Arc<Epoll> {
    let id = r.u64();
    let group = r.opt(|r| Queue::load(r.i32(), id));
    let remote = AtomicBool::new(r.bool());
    let interest = r.seq(|r| {
        let fd = r.i32();
        (
            fd,
            Interest {
                generation: generation(fd),
                events: r.u32(),
                data: r.u64(),
                disabled: r.bool(),
                seen: 0,
                reported: None,
                stalled: false,
            },
        )
    });
    let ptys = r.seq(|r| {
        let fd = r.i32();
        let tag = r.u64();
        let identity = aim_storage::inode_lease::Identity::from_bytes(&r.bytes());
        let interest = Interest {
            generation: generation(fd),
            events: r.u32(),
            data: r.u64(),
            disabled: r.bool(),
            seen: 0,
            reported: None,
            stalled: false,
        };
        let watch = crate::sys::pty_owner::Watch::restore(r);
        let valid = match (identity, watch) {
            (Ok(identity), Ok(watch)) if tag > 0 && tag < u64::MAX => {
                match aim_storage::inode_lease::Identity::from_fd(
                    watch.observation.status.descriptor(),
                ) {
                    Ok(actual) if actual == identity => {
                        NEXT_PTY_TAG.fetch_max(tag + 1, std::sync::atomic::Ordering::Relaxed);
                        Some(PtyInterest {
                            fd,
                            tag,
                            identity,
                            interest,
                            watch: Arc::new(watch),
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if valid.is_none() {
            r.invalidate();
        }
        valid
    });
    Arc::new(Epoll {
        id,
        group: group.map(Into::into).unwrap_or_default(),
        remote,
        turn: AtomicU64::new(0),
        next: AtomicI32::new(-1),
        waiting: AtomicU64::new(0),
        interest: Mutex::new(interest.into_iter().collect()),
        reaps: Mutex::new(HashMap::new()),
        ptys: Mutex::new(ptys.into_iter().flatten().collect()),
    })
}

pub(in crate::sys) fn discard_reap_aliases(ep: &Epoll) {
    for (_, alias) in ep.reaps.lock().unwrap().drain() {
        alias.discard();
    }
}

/// Fork child: kqueues are not inherited. Make each epoll again on its fd
/// numbers, then re-register the interests (after all kqueues exist, since
/// an epoll may watch another).
pub fn after_fork_child() -> Result<(), errno::Errno> {
    rebuild(
        fdtab::fds_where(|k| matches!(k, Kind::Epoll(_)))
            .into_iter()
            .filter_map(|(fd, k)| match k {
                Kind::Epoll(ep) => Some((fd, ep)),
                _ => None,
            })
            .collect(),
    )
}

pub(super) fn rebuild(epolls: Vec<(i32, Arc<Epoll>)>) -> Result<(), errno::Errno> {
    // One kqueue per epoll, duplicated onto every fd that refers to it.
    let mut made: Vec<(i32, Arc<Epoll>)> = Vec::new();
    for (fd, ep) in epolls {
        let src = made.iter().find(|(_, e)| Arc::ptr_eq(e, &ep)).map(|m| m.0);
        // SAFETY: fd numbers the parent used for epolls, held by
        // placeholders (`fork::spawn::reserve_fds`).
        unsafe {
            let kq = match src {
                Some(s) => s,
                None => libc::kqueue(),
            };
            if kq < 0 {
                return Err(errno::last());
            }
            let result = fdtab::restore_kqueue(fd, kq);
            if kq != fd && src.is_none() {
                libc::close(kq);
            }
            result?;
        }
        if src.is_none() {
            made.push((fd, ep));
        }
    }
    for (fd, ep) in made {
        if let Some(group) = ep.group.get() {
            group.join()?;
        }
        let mut interest = ep.interest.lock().unwrap_or_else(|e| e.into_inner());
        let mut reaps = ep.reaps.lock().unwrap_or_else(|e| e.into_inner());
        let before = interest.len();
        interest.retain(|&fd, i| fdtab::visible(fd) && i.current(fd));
        if before != interest.len() && ep.group.get().is_some() {
            ep.remote.store(true, Ordering::Release);
        }
        for &t in interest.keys() {
            if let Some(alias) = ReapAlias::new(t).transpose()? {
                reaps.insert(t, alias);
            }
        }
        interest.retain(|&t, i| {
            let reap = reaps.get(&t).map(ReapAlias::fd);
            apply(fd, &changes(t, reap, None, Some(i))) == 0
        });
        reaps.retain(|t, _| interest.contains_key(t));
        drop(reaps);
        drop(interest);
        for pty in ep.ptys.lock().unwrap().iter() {
            let result = apply(
                fd,
                &pty_changes(&pty.watch, pty.tag, None, Some(&pty.interest)),
            );
            if result < 0 {
                return Err(-result as errno::Errno);
            }
        }
    }
    Ok(())
}
