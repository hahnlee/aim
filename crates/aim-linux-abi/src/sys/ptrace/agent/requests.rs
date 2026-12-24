//! The tracer's requests, answered in the traced process.

use super::*;

// ---- requests -----------------------------------------------------------------

pub(super) fn handle(op: u32, r: &mut Reader, peer: i32) -> Vec<u8> {
    use crate::errno::{EINVAL, EIO, ENOENT, EPERM, ESRCH};
    match op {
        MEMFD_REVALIDATE => {
            let k = (r.u64(), r.u64());
            if !r.ok() || !crate::sys::pidns::contains(peer) {
                return err(EPERM);
            }
            crate::sys::memfd::eof::revalidate(k).map_or_else(err, |()| reply(0, |_| {}))
        }
        CONSUMED => {
            let fd = r.i32();
            let events = r.bytes();
            if !r.ok() {
                return err(EINVAL);
            }
            if let Err(e) = crate::sys::shared_files::authorize(peer) {
                return err(e);
            }
            reply(crate::sys::inotify::consume(fd, &events), |_| {})
        }
        INOTIFY_ASYNC => {
            let (id, guest, on) = (r.u64(), r.i32(), r.bool());
            if !r.ok() || guest < 0 {
                return err(EINVAL);
            }
            crate::sys::inotify::peer_async(peer, id, guest, on)
                .map_or_else(err, |()| reply(0, |_| {}))
        }
        EPOLL_TAKE => {
            let group = r.u64();
            let limit = r.i32();
            if !r.ok() || group == 0 || limit <= 0 {
                return err(EINVAL);
            }
            let epfd = match crate::sys::epoll::peer_slot(peer, group, -1) {
                Ok(fd) => fd,
                Err(e) => return err(e),
            };
            match crate::sys::epoll::take(epfd, limit as usize) {
                Ok(events) => reply(0, |w| {
                    w.seq(events.iter(), |w, e| {
                        w.i32(e.fd);
                        w.u32(e.bits);
                        w.u64(e.data);
                        w.i32(e.key.0);
                        w.u64(e.key.1);
                        w.u32(e.oneshot as u32);
                        w.seq(e.filters.iter(), |w, f| w.i32(*f as i32));
                    })
                }),
                Err(e) => err(e),
            }
        }
        EPOLL_PEEK => {
            let group = r.u64();
            if !r.ok() || group == 0 {
                return err(EINVAL);
            }
            crate::sys::epoll::peer_slot(peer, group, -1)
                .and_then(crate::sys::epoll::peek)
                .map_or_else(err, |ready| reply(ready as i64, |_| {}))
        }
        EPOLL_EDGES => {
            let group = r.u64();
            let epfd = r.i32();
            let edges = r.seq(|r| ((r.i32(), r.u64()), r.i32(), r.i32() as i16));
            if !r.ok() {
                return err(EINVAL);
            }
            let epfd = match crate::sys::epoll::peer_slot(peer, group, epfd) {
                Ok(fd) => fd,
                Err(e) => return err(e),
            };
            // A process without the watched file has no local knote to drain.
            let edges = edges
                .into_iter()
                .filter_map(|(key, fd, filter)| {
                    crate::sys::epoll::peer_target(group, fd, key).map(|fd| (fd, filter))
                })
                .collect::<Vec<_>>();
            if edges.is_empty() {
                return reply(0, |_| {});
            }
            reply(crate::sys::epoll::consume_edges(epfd, &edges), |_| {})
        }
        EPOLL_CHANGE => {
            let key = (r.i32(), r.u64());
            let group = r.u64();
            let (epfd, op, fd, raw) = (r.i32(), r.u64(), r.i32(), [r.u64(), r.u64()]);
            if !r.ok() {
                return err(EINVAL);
            }
            let epfd = match crate::sys::epoll::peer_slot(peer, group, epfd) {
                Ok(fd) => fd,
                Err(e) => return err(e),
            };
            let Some(fd) = crate::sys::epoll::peer_target(group, fd, key) else {
                return reply(crate::sys::epoll::missing_target(epfd, op), |_| {});
            };
            reply(crate::sys::epoll::remote(epfd, op, fd, raw), |_| {})
        }
        PIDFD => {
            let (target, nonblock) = (r.i32(), r.u32());
            let file = crate::sys::wait::PidFd::load(r);
            if !r.ok() || nonblock > 1 {
                return err(EINVAL);
            }
            crate::sys::shared_files::install_pidfd(peer, target, nonblock != 0, file)
                .map_or_else(err, |()| reply(0, |_| {}))
        }
        FILE_CHANGE => {
            let change = [r.i32(), r.i32(), r.i32()];
            if !r.ok() {
                return err(EINVAL);
            }
            match crate::sys::shared_files::receive(peer, change) {
                Ok(()) => reply(0, |_| {}),
                Err(e) => err(e),
            }
        }
        CGROUP_POLICY => {
            let policies = r.seq(|r| {
                (
                    r.i32(),
                    crate::sys::cgroup::Policy {
                        min: r.i32(),
                        max: r.i32(),
                        fair_max: r.i32(),
                        io: r.i32(),
                    },
                )
            });
            // A thread may have exited since the caller listed it: a move
            // leaves it out (cgroup_migrate_add_task), as installing does.
            if !r.ok()
                || policies.iter().any(|(_, p)| {
                    ![0, 9, 17, 21, 25, 33].contains(&p.min)
                        || ![9, 17, 21, 25, 33].contains(&p.max)
                        || ![9, 17, 33].contains(&p.fair_max)
                        || p.min > p.max
                        || ![0, 1, 3, 4].contains(&p.io)
                })
            {
                return err(EINVAL);
            }
            match crate::sys::cgroup::apply_policy(&policies) {
                Ok(before) => reply(0, |w| {
                    w.seq(before.iter(), |w, (tid, p)| {
                        w.i32(*tid);
                        w.i32(p.min);
                        w.i32(p.max);
                        w.i32(p.fair_max);
                        w.i32(p.io);
                    })
                }),
                Err(e) => err(e),
            }
        }
        SEIZE => {
            let (tid, options, privileged) = (r.i32(), r.u64(), r.bool());
            let mut g = tracee::lock();
            if thread::find(tid).is_none() {
                return err(ESRCH);
            }
            if g.traced.contains_key(&tid) || !(misc::dumpable() || privileged) {
                return err(EPERM);
            }
            g.attach(
                tid,
                Traced {
                    tracer: peer,
                    options,
                    trap: false,
                    stopped: None,
                    report: None,
                    message: 0,
                },
            );
            reply(0, |_| {})
        }
        INTERRUPT => {
            let tid = r.i32();
            let mut g = tracee::lock();
            let Some(t) = g.of(tid, peer, false) else {
                return err(ESRCH);
            };
            if t.stopped.is_none() {
                t.trap = true;
                drop(g);
                crate::sys::signal::poke(tid);
            }
            reply(0, |_| {})
        }
        RESUME => {
            let (tid, detach, valid) = (r.i32(), r.bool(), r.bool());
            let mut g = tracee::lock();
            let Some(t) = g.of(tid, peer, true) else {
                return err(ESRCH);
            };
            if !valid {
                return err(EIO);
            }
            // No signal-delivery-stops are made, so a resume signal has
            // no stop to replace the signal of (Linux ignores it after an
            // event stop).
            t.stopped = None;
            t.report = None;
            if detach {
                g.detach(tid);
            }
            tracee::CHANGED.notify_all();
            reply(0, |_| {})
        }
        OPTIONS => {
            let (tid, options, valid) = (r.i32(), r.u64(), r.bool());
            match tracee::lock().of(tid, peer, true) {
                Some(_) if !valid => err(EINVAL),
                Some(t) => {
                    t.options = options;
                    reply(0, |_| {})
                }
                None => err(ESRCH),
            }
        }
        STOPPED => match tracee::lock().of(r.i32(), peer, true) {
            Some(_) => reply(0, |_| {}),
            None => err(ESRCH),
        },
        REGSET => {
            let (tid, nt) = (r.i32(), r.u32());
            let mut g = tracee::lock();
            let Some(regs) = g.of(tid, peer, true).and_then(|t| t.stopped.as_ref()) else {
                return err(ESRCH);
            };
            let set = match nt {
                NT_PRSTATUS => &regs.gp,
                NT_PRFPREG => &regs.fp,
                NT_ARM_TLS => &regs.tls,
                _ => return err(EINVAL),
            };
            reply(0, |w| w.bytes(set))
        }
        MESSAGE => match tracee::lock().of(r.i32(), peer, true) {
            Some(t) => {
                let m = t.message;
                reply(0, |w| w.u64(m))
            }
            None => err(ESRCH),
        },
        PEEK => {
            let (tid, addr) = (r.i32(), r.u64());
            if tracee::lock().of(tid, peer, true).is_none() {
                return err(ESRCH);
            }
            let mut word = [0u8; 8];
            if read_mem(addr, &mut word) {
                reply(0, |w| w.u64(u64::from_le_bytes(word)))
            } else {
                err(EIO)
            }
        }
        MEM_OPEN => {
            if !(misc::dumpable() || r.bool()) {
                return err(crate::errno::EACCES);
            }
            reply(0, |w| w.bytes(&crate::sys::proc_mem::epoch()))
        }
        MEM_IO => {
            let Ok(epoch) = r.bytes().try_into() else {
                return err(EINVAL);
            };
            let (address, count, write, data) = (r.u64(), r.u32() as usize, r.bool(), r.bytes());
            if count > crate::sys::mem::PAGE as usize || write && data.len() != count {
                return err(EINVAL);
            }
            let (n, bytes) = crate::sys::proc_mem::transfer(epoch, address, count, write, &data);
            reply(n, |w| w.bytes(&bytes))
        }
        VM => vm(r),
        MAPS => reply(0, |w| w.str(&procfs::maps())),
        PRIVATE_FILE => reply(0, |w| w.bytes(&procfs::private_file(&r.str()))),
        SMAPS => reply(0, |w| w.str(&smaps::smaps(r.bool()))),
        CPU_TIMES => {
            if !crate::sys::pidns::contains(peer) {
                return err(ESRCH);
            }
            match thread::process_cpu_times() {
                Some((user, system)) => reply(0, |w| {
                    w.u64(user);
                    w.u64(system);
                }),
                None => err(crate::errno::EIO),
            }
        }
        TIMER_SLACK => {
            let (tid, ns) = (r.i32(), r.opt(|r| r.u64()));
            if !crate::sys::pidns::contains(peer) {
                return err(ESRCH);
            }
            let Some(caller) = crate::sys::cred::identity_of(peer) else {
                return err(ESRCH);
            };
            if !caller.capable(crate::sys::cred::CAP_SYS_NICE) {
                return err(crate::errno::EPERM);
            }
            let Some(th) = thread::find(tid) else {
                return err(ESRCH);
            };
            reply(0, |w| w.u64(th.timer_slack(ns)))
        }
        PRIORITY => {
            let (tid, nice) = (r.i32(), r.opt(|r| r.i32()));
            if !crate::sys::pidns::contains(peer) {
                return err(ESRCH);
            }
            let Some(caller) = crate::sys::cred::identity_of(peer) else {
                return err(ESRCH);
            };
            reply(crate::sys::cred::own_priority(tid, nice, &caller), |_| {})
        }
        SCHED => {
            let (tid, nr, policy, prio) = (r.i32(), r.u64(), r.i32(), r.i32());
            if !crate::sys::pidns::contains(peer) {
                return err(ESRCH);
            }
            let Some(caller) = crate::sys::cred::identity_of(peer) else {
                return err(ESRCH);
            };
            reply(
                crate::sys::process::own_sched(tid, nr, policy, prio, &caller),
                |_| {},
            )
        }
        RLIMIT => {
            let res = r.u32();
            let new = [r.u64(), r.u64()];
            match crate::sys::cred::own_rlimit(res, Some(new), r.bool()) {
                Ok(old) => reply(0, |w| {
                    w.u64(old[0]);
                    w.u64(old[1]);
                }),
                Err(e) => reply(e, |_| {}),
            }
        }
        FDS => {
            let fds = crate::sys::fd_visibility::visible();
            reply(0, |w| w.seq(fds.into_iter(), |w, fd| w.i32(fd)))
        }
        UNIX_SOCKET_METADATA => {
            if !crate::sys::pidns::contains(peer) {
                return err(EPERM);
            }
            let sockets = match crate::sys::net::unix_metadata() {
                Ok(sockets) => sockets,
                Err(error) => return err(error),
            };
            reply(0, |w| {
                w.seq(sockets.into_iter(), |w, s| {
                    w.u64(s.inode);
                    w.u32(s.kind);
                    w.u32(s.flags);
                    w.u32(s.state);
                    w.bytes(&s.name);
                })
            })
        }
        NET_SOCKET_METADATA => {
            if !crate::sys::pidns::contains(peer) {
                return err(EPERM);
            }
            let sockets = match crate::sys::net::proc_metadata() {
                Ok(sockets) => sockets,
                Err(error) => return err(error),
            };
            reply(0, |w| {
                w.seq(sockets.into_iter(), |w, (owner, info)| {
                    w.bytes(&info.0);
                    w.i32(owner.fd);
                    w.u32(owner.uid);
                    w.u64(owner.inode);
                    w.u64(owner.cookie);
                    w.opt(owner.local, |w, value| w.bytes(&value));
                    w.opt(owner.peer, |w, value| w.bytes(&value));
                    w.bool(owner.port_zero);
                    w.opt(owner.tcp, |w, tcp| {
                        w.u32(tcp.rto);
                        w.u32(tcp.cwnd);
                        w.i32(tcp.ssthresh);
                    });
                })
            })
        }
        FD_LINK => match procfs::fd_link(r.i32()) {
            Some(l) => reply(0, |w| w.str(&l)),
            None => err(ENOENT),
        },
        FDINFO => match procfs::fdinfo(r.i32()) {
            Some(text) => reply(0, |w| w.str(&text)),
            None => err(ENOENT),
        },
        _ => err(EINVAL),
    }
}
