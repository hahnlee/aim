//! The child's side: receiving that state and becoming the process.

use super::snapshot::{Payload, Received, map_regions};
use super::*;

// ---- the child ----------------------------------------------------------------------

/// The parent's state, received by a `linux-run --fork-child`.
pub(super) struct Handover {
    pub(super) parent: Port,
    pub(super) blob: Vec<u8>,
    pub(super) entries: Vec<Port>,
}

impl Drop for Handover {
    fn drop(&mut self) {
        unsafe {
            mach_port_deallocate(task(), self.parent);
        }
        for &e in &self.entries {
            // SAFETY: our send rights to the memory entries.
            unsafe { mach_port_deallocate(task(), e) };
        }
    }
}

/// Ask the parent for its state.
pub(super) fn receive() -> Result<Handover, String> {
    let mut ports: *mut Port = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: the registered ports the parent gave us; the array is ours
    // to free, and none are passed on to our own children.
    let parent = unsafe {
        if mach_ports_lookup(task(), &mut ports, &mut count) != 0 || count == 0 {
            return Err("fork child: no parent port".into());
        }
        let p = *ports;
        for i in 1..count as usize {
            if *ports.add(i) != 0 {
                mach_port_deallocate(task(), *ports.add(i));
            }
        }
        mach_vm_deallocate(task(), ports as u64, count as u64 * 4);
        mach_ports_register(task(), std::ptr::null_mut(), 0);
        p
    };
    let reply = new_port().map_err(|_| "fork child: no reply port".to_string())?;
    let mut hello = Header {
        bits: MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND_ONCE << 8,
        size: std::mem::size_of::<Header>() as u32,
        remote: parent,
        local: reply,
        voucher: 0,
        id: HELLO,
    };
    let mut got: Received<Payload> = Received {
        // SAFETY: plain data, overwritten by the receive.
        msg: unsafe { std::mem::zeroed() },
        trailer: [0; 128],
    };
    // SAFETY: our messages and buffers.
    unsafe {
        let kr = mach_msg(
            &mut hello,
            MACH_SEND_MSG,
            std::mem::size_of::<Header>() as u32,
            0,
            0,
            0,
            0,
        );
        if kr != 0 {
            mach_port_deallocate(task(), parent);
            return Err(format!("fork child: cannot reach the parent (kr {kr:#x})"));
        }
        let kr = mach_msg(
            &mut got.msg.header,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            std::mem::size_of::<Received<Payload>>() as u32,
            reply,
            HANDOVER_TIMEOUT_MS,
            0,
        );
        mach_port_deallocate(task(), reply);
        mach_port_mod_refs(task(), reply, MACH_PORT_RIGHT_RECEIVE, -1);
        if kr != 0 {
            mach_port_deallocate(task(), parent);
            return Err(format!("fork child: no state from the parent (kr {kr:#x})"));
        }
        let m = got.msg;
        if m.header.bits & MACH_MSGH_BITS_COMPLEX == 0 || m.descriptors != 2 {
            mach_port_deallocate(task(), parent);
            return Err("fork child: malformed state message".into());
        }
        let (ea, en) = (m.entries.address, m.entries.count as usize);
        let entries = std::slice::from_raw_parts(ea as *const Port, en).to_vec();
        mach_vm_deallocate(task(), ea, en as u64 * 4);
        let (ba, bn) = (m.blob.address, m.blob.size as usize);
        let blob = std::slice::from_raw_parts(ba as *const u8, bn).to_vec();
        mach_vm_deallocate(task(), ba, bn as u64);
        Ok(Handover {
            parent,
            blob,
            entries,
        })
    }
}

/// Hold the fd numbers the guest's kqueues had (a comma-separated list)
/// with /dev/null until they are rebuilt, so nothing the runtime opens
/// meanwhile takes them. First thing in a `linux-run --fork-child`.
pub(super) fn validate_transfers(transfers: &[(i32, i32)]) -> Result<(), i64> {
    let mut sources = HashSet::with_capacity(transfers.len());
    let mut targets = HashSet::with_capacity(transfers.len());
    for &(source, target) in transfers {
        if source < 3
            || source >= 10240
            || target < 0
            || !sources.insert(source)
            || !targets.insert(target)
            || unsafe { libc::fcntl(source, libc::F_GETFD) } < 0
        {
            return Err(-(crate::errno::EBADF as i64));
        }
    }
    if transfers.iter().any(|(_, target)| sources.contains(target)) {
        return Err(-(crate::errno::EINVAL as i64));
    }
    Ok(())
}

pub fn reserve_fds(list: &str) -> Result<(), crate::errno::Errno> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let fields = list.split(';').collect::<Vec<_>>();
    if fields.len() > 3 {
        return Err(crate::errno::EINVAL);
    }
    let queues = fdtab::parse_guest_fds(fields[0])?;
    let relocations = fields.get(1).copied().unwrap_or("");
    let private = fdtab::parse_guest_fds(fields.get(2).copied().unwrap_or(""))?;
    if private.iter().any(|fd| queues.contains(fd)) {
        return Err(crate::errno::EINVAL);
    }
    let mut transfers = Vec::new();
    if !relocations.is_empty() {
        for record in relocations.split(',') {
            let (source, target) = record.split_once(':').ok_or(crate::errno::EINVAL)?;
            let source = source.parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            let target = target.parse::<i32>().map_err(|_| crate::errno::EINVAL)?;
            if target < 10240 || queues.contains(&target) {
                return Err(crate::errno::EINVAL);
            }
            transfers.push((source, target));
        }
    }
    validate_transfers(&transfers).map_err(|error| (-error) as i32)?;
    if private
        .iter()
        .any(|fd| *fd >= 10240 && !transfers.iter().any(|(_, target)| target == fd))
    {
        return Err(crate::errno::EINVAL);
    }
    for &(_, target) in &transfers {
        if unsafe { libc::fcntl(target, libc::F_GETFD) } >= 0 {
            return Err(crate::errno::EBADF);
        }
    }
    let mut installed = Vec::<OwnedFd>::new();
    for &(source, target) in &transfers {
        if unsafe { libc::dup2(source, target) } < 0 {
            return Err(crate::errno::last());
        }
        installed.push(unsafe { OwnedFd::from_raw_fd(target) });
        if unsafe { libc::fcntl(target, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(crate::errno::last());
        }
    }
    if !queues.is_empty() {
        let raw = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(crate::errno::last());
        }
        let null = unsafe { OwnedFd::from_raw_fd(raw) };
        for fd in &queues {
            // Rust may have filled a missing standard stream before main.
            // Only accept the same null device as our placeholder.
            if *fd == raw
                || (*fd < 3
                    && crate::xrt::fd_path(*fd).as_deref()
                        == Some(std::path::Path::new("/dev/null")))
            {
                continue;
            }
            if unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0 {
                return Err(crate::errno::EBADF);
            }
            if unsafe { libc::dup2(raw, *fd) } < 0 {
                return Err(crate::errno::last());
            }
            installed.push(unsafe { OwnedFd::from_raw_fd(*fd) });
            if unsafe { libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(crate::errno::last());
            }
        }
        if queues.contains(&raw) {
            installed.push(null);
        }
    }
    for &fd in &private {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(crate::errno::EBADF);
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(crate::errno::last());
        }
    }
    // No target is made guest-visible here. A malformed/failed receipt closes
    // only targets installed by this operation; existing child slots are never replaced.
    let mut marked = Vec::new();
    for &fd in &private {
        if let Err(error) = crate::sys::fd_visibility::hide(fd) {
            for fd in marked {
                crate::sys::fd_visibility::private_closed(fd);
            }
            return Err(error);
        }
        marked.push(fd);
    }
    for &fd in &private {
        fdtab::keep_hidden(fd);
    }
    for &(source, _) in &transfers {
        if unsafe { libc::close(source) } < 0 {
            return Err(crate::errno::last());
        }
    }
    for fd in installed {
        use std::os::fd::IntoRawFd;
        let _ = fd.into_raw_fd();
    }
    Ok(())
}

/// Give fd `fd` its close-on-exec flag and, for a kqueue made again here,
/// its status flags (O_NONBLOCK and O_ASYNC, host bits).
pub(in crate::sys) fn restore_descriptor_flags(
    fd: i32,
    cloexec: bool,
    status: i32,
) -> Result<(), errno::Errno> {
    let flags = if cloexec { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: plain fcntl.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(errno::last());
    }
    if status != 0 {
        fdtab::set_status_flags(fd, status)?;
    }
    Ok(())
}

/// Become the child of the fork that spawned this process: map the
/// parent's memory, take over its state and resume the forking thread.
/// Returns only on failure. The runtime (vfs, heap window, binder) is set
/// up already.
pub fn child_main() -> String {
    match receive() {
        Ok(h) => become_child(h),
        Err(e) => e,
    }
}

fn become_child(h: Handover) -> String {
    let mut r = Reader::new(&h.blob);
    let stack = r.u64();
    let shares_memory = r.bool();
    let tls = r.opt(|r| r.u64());
    let set_tid = r.u64();
    let clear_tid = r.u64();
    let vfork = r.opt(|r| (r.i32(), r.i32()));
    let traced = r.opt(|r| (r.i32(), r.u64()));
    let thread_of = r.opt(|r| r.i32());
    let shared_files = r.opt(|r| r.i32());
    let ctx = context::init_thread();
    // Traced before the agent serves (`state::restore`), and stopped before
    // the first guest instruction.
    if let Some((tracer, options)) = traced {
        // SAFETY: trivial.
        crate::sys::ptrace::born_traced(unsafe { libc::getpid() }, tracer, options);
    }
    crate::diag::install_signal_handlers();
    // SAFETY: this thread's fresh context.
    let c = unsafe { &mut *ctx };
    load_context(&mut r, c);
    let tp = r.u64();
    let scs = r.bytes();
    crate::vfs::restore_cwd((r.str(), r.bool()));
    if let Err(error) = crate::vfs::load_own_mounts(&r.str()) {
        return format!("fork mount namespace: errno {error}");
    }
    if let Err(e) = map_regions(&mut r, &h.entries) {
        return e;
    }
    if !state::restore(&mut r) {
        if let Some(error) = r.owner_error() {
            return format!(
                "fork child: owner restore errno={error} ({})",
                r.diagnostic()
            );
        }
        return format!("fork child: damaged state ({})", r.diagnostic());
    }
    r.stage("epoll-edges");
    let cleared = crate::sys::epoll::load_edges(&mut r);
    let mut consumed = fdtab::take_restored_private_targets();
    r.stage("verity-pager");
    match crate::sys::verity_pager::ForkSnapshot::restore(&mut r) {
        Ok(targets) => consumed.extend(targets),
        Err(error) => return format!("fork verity pager: {error}"),
    }
    consumed.sort_unstable();
    consumed.dedup();
    for fd in consumed {
        if let Err(error) = fdtab::close_fork_private(fd) {
            return format!("fork private receipt close: errno {error}");
        }
    }
    r.stage("descriptor-flags");
    for (fd, cloexec, status) in r.seq(|r| (r.i32(), r.bool(), r.i32())) {
        // F_SETFD also checks that the inherited descriptor exists.
        if let Err(error) = restore_descriptor_flags(fd, cloexec, status) {
            if error == errno::EBADF {
                return "fork inherited descriptor missing".into();
            }
            return format!("fork descriptor flags: errno {error}");
        }
    }
    if !r.ok() {
        return format!("fork child: damaged state tail ({})", r.diagnostic());
    }
    if let Err(error) = crate::diag::retain_exec_fd() {
        return format!("fork diagnostics descriptor: errno {error}");
    }
    if let Err(error) = crate::sys::verity_pager::restore_memberships() {
        return format!("fork restored mapping publication: {error}");
    }
    if let Err(error) = crate::sys::epoll::restore_edges(&cleared) {
        return format!("fork epoll edges: errno {error}");
    }
    if let Err(error) = crate::sys::shared_files::child(shared_files) {
        return format!("fork shared files: errno {error}");
    }
    if let Err(error) = confirm_ready(
        h.parent,
        crate::started_verity_client()
            .map(|client| client.member)
            .unwrap_or(0),
    ) {
        return error;
    }
    drop(h);
    if let Some((rd, wr)) = vfork {
        crate::sys::fork::hold_vfork(wr);
        // SAFETY: the parent's end of its wait pipe, inherited.
        if let Err(error) = fdtab::close_fork_private(rd) {
            return format!("vfork reader close: errno {error}");
        }
    }

    // The forking thread, now this process's main thread.
    let base = context::guest_scs();
    // SAFETY: our fresh shadow stack is larger than any parent's in use.
    unsafe { std::ptr::copy_nonoverlapping(scs.as_ptr(), base as *mut u8, scs.len()) };
    context::set_guest_scs(base + scs.len() as u64);
    context::set_guest_tp(tls.unwrap_or(tp));
    if let Err(error) = crate::sys::fork::child_started(c, stack, shares_memory, set_tid, clear_tid)
    {
        return format!("fork advised memory: errno {error}");
    }
    if let Some(p) = thread_of {
        crate::sys::procrec::set_tgid(p);
    }
    // SAFETY: this thread's context, holding the forking thread's registers.
    unsafe { context::resume(ctx) }
}

pub(super) fn confirm_ready(parent: Port, member: u64) -> Result<(), String> {
    let ready_reply = new_port().map_err(|error| format!("fork child ready reply: {error}"))?;
    let mut ready = Ready {
        header: Header {
            bits: MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND_ONCE << 8,
            size: std::mem::size_of::<Ready>() as u32,
            remote: parent,
            local: ready_reply,
            id: READY,
            ..Header::default()
        },
        member,
    };
    let sent = unsafe {
        mach_msg(
            &mut ready.header,
            MACH_SEND_MSG,
            std::mem::size_of::<Ready>() as u32,
            0,
            0,
            0,
            0,
        )
    };
    let mut ack = Received {
        msg: ReadyAck::default(),
        trailer: [0; 128],
    };
    let received = if sent == 0 {
        unsafe {
            mach_msg(
                &mut ack.msg.header,
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                std::mem::size_of::<Received<ReadyAck>>() as u32,
                ready_reply,
                HANDOVER_TIMEOUT_MS,
                0,
            )
        }
    } else {
        sent
    };
    unsafe {
        mach_port_deallocate(task(), ready_reply);
        mach_port_mod_refs(task(), ready_reply, MACH_PORT_RIGHT_RECEIVE, -1);
    }
    if received != 0 || ack.msg.header.id != READY_ACK {
        return Err(format!(
            "fork child ready acknowledgement: kr {received:#x}"
        ));
    }
    let error = ack.msg.error;
    if error != 0 {
        return Err(format!("fork child verity handoff rejected: errno {error}"));
    }
    Ok(())
}
