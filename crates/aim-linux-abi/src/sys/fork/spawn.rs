//! A guest fork as a fresh `linux-run` (`docs/fork.md`).
//!
//! A Darwin `fork()` without exec leaves the child unable to reach XPC
//! services (launchd refuses its lookups), so Metal cannot compile shaders
//! there, among others. A guest fork is therefore made the way Cygwin makes
//! one on Windows: the parent saves its descriptors' state and spawns
//! `linux-run --fork-child` with them, then copies its guest memory and
//! saves the rest of its layer state (the records of that memory among it)
//! while the child starts. The child maps the memory at the same
//! addresses, rebuilds the state and resumes the forking thread's
//! registers with 0 in x0. The child is the parent's real Darwin child, so
//! waitpid, pidfds and SIGCHLD work as for any child.
//!
//! - **Memory.** Every VM entry of the guest range (`arena`) becomes a Mach
//!   memory entry: a copy-on-write copy (`MAP_MEM_VM_COPY`) of private
//!   memory, the memory itself (`MAP_MEM_VM_SHARE`) for shared mappings
//!   (MAP_SHARED files and memory, memfds, ashmem, binder buffers), and
//!   nothing for memory never touched, which the child allocates afresh.
//!   Adjacent copies are taken as one entry, which the child maps once and
//!   protects part by part.
//!   The copies are taken before the parent returns, so what it writes
//!   afterwards stays its own.
//! - **Handover.** The parent gives the child a send right to a port of its
//!   own (the child's registered ports) and serves it on the caller. The
//!   child sends its reply port, gets the memory entries and state blob
//!   (`state`) in one message, and acknowledges that it restored them before
//!   the parent's `fork` returns. When the child dies first, the no-senders
//!   notification ends the wait. A parent that exits or execs first waits
//!   for its handovers ([`wait_handovers`]), since the child cannot start
//!   without it.
//! - **Descriptors** are inherited by `posix_spawn` (all but kqueues, which
//!   Darwin cannot pass; the layer rebuilds its epoll, inotify and pidfd
//!   kqueues from its state), and each fd's close-on-exec flag set again,
//!   with a rebuilt kqueue's O_NONBLOCK and O_ASYNC.
//! - **The thread.** Its registers, thread pointer and shadow call stack (a
//!   host mapping, copied) go in the blob.

use parking_lot::{RwLock, RwLockReadGuard};
use std::collections::HashSet;
use std::ffi::CString;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use super::state::{self, Reader, Writer};
use crate::context::{self, GuestContext};
use crate::errno::{self, EAGAIN, ENOMEM};
use crate::sys::{arena, fdtab, vmmap, window};

type Port = u32;
type Kr = i32;

const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MOVE_SEND: u32 = 17;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_SEND_MSG: i32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_TIMEOUT: i32 = 0x100;
const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_VIRTUAL_COPY: u8 = 1;
const MACH_NOTIFY_NO_SENDERS: i32 = 0o106;
const MAP_MEM_VM_COPY: i32 = 0x20_0000;
const MAP_MEM_VM_SHARE: i32 = 0x40_0000;
const VM_PROT_READ: i32 = 1;
const VM_PROT_EXECUTE: i32 = 4;
const VM_PROT_DEFAULT: i32 = 3;
const VM_PROT_ALL: i32 = 7;
const VM_FLAGS_FIXED: i32 = 0;
const VM_FLAGS_ANYWHERE: i32 = 1;
const VM_FLAGS_OVERWRITE: i32 = 0x4000;
const VM_INHERIT_SHARE: u32 = 0;
const VM_INHERIT_COPY: u32 = 1;

/// The id of the child's request message.
const HELLO: i32 = 0x666f_726b;
const READY: i32 = 0x666f_726c;
const READY_ACK: i32 = 0x666f_726d;
#[repr(C, packed(4))]
#[derive(Default)]
struct ReadyAck {
    header: Header,
    error: i32,
}
#[repr(C, packed(4))]
#[derive(Default)]
struct Ready {
    header: Header,
    member: u64,
}
/// How long the child has to ask for its state.
const HANDOVER_TIMEOUT_MS: u32 = 60_000;

unsafe extern "C" {
    static mach_task_self_: Port;
    fn mach_port_allocate(task: Port, right: u32, name: *mut Port) -> Kr;
    fn mach_port_insert_right(task: Port, name: Port, poly: Port, kind: u32) -> Kr;
    fn mach_port_deallocate(task: Port, name: Port) -> Kr;
    fn mach_port_mod_refs(task: Port, name: Port, right: u32, delta: i32) -> Kr;
    fn mach_port_request_notification(
        task: Port,
        name: Port,
        id: i32,
        sync: u32,
        notify: Port,
        kind: u32,
        previous: *mut Port,
    ) -> Kr;
    fn mach_msg(
        msg: *mut Header,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: Port,
        timeout: u32,
        notify: Port,
    ) -> Kr;
    fn mach_ports_lookup(task: Port, ports: *mut *mut Port, count: *mut u32) -> Kr;
    fn mach_ports_register(task: Port, ports: *mut Port, count: u32) -> Kr;
    fn mach_make_memory_entry_64(
        task: Port,
        size: *mut u64,
        offset: u64,
        permission: i32,
        handle: *mut Port,
        parent: Port,
    ) -> Kr;
    fn mach_vm_map(
        task: Port,
        address: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        object: Port,
        offset: u64,
        copy: i32,
        cur: i32,
        max: i32,
        inheritance: u32,
    ) -> Kr;
    fn mach_vm_allocate(task: Port, address: *mut u64, size: u64, flags: i32) -> Kr;
    fn mach_vm_protect(task: Port, address: u64, size: u64, set_max: i32, prot: i32) -> Kr;
    fn mach_vm_deallocate(task: Port, address: u64, size: u64) -> Kr;
    fn posix_spawnattr_set_registered_ports_np(
        attr: *mut libc::posix_spawnattr_t,
        ports: *mut Port,
        count: u32,
    ) -> i32;
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: i32,
    ) -> i32;
    fn _NSGetEnviron() -> *const *const *const libc::c_char;
}

fn task() -> Port {
    // SAFETY: reading the task port global.
    unsafe { mach_task_self_ }
}

#[repr(C, packed(4))]
#[derive(Clone, Copy, Default)]
struct Header {
    bits: u32,
    size: u32,
    remote: Port,
    local: Port,
    voucher: Port,
    id: i32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct OolPorts {
    address: u64,
    deallocate: u8,
    copy: u8,
    disposition: u8,
    kind: u8,
    count: u32,
}

#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct Ool {
    address: u64,
    deallocate: u8,
    copy: u8,
    pad: u8,
    kind: u8,
    size: u32,
}

/// The handover message: the memory entries and the state blob.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct Payload {
    header: Header,
    descriptors: u32,
    entries: OolPorts,
    blob: Ool,
}

#[repr(C, packed(4))]
struct Received<T> {
    msg: T,
    trailer: [u8; 128],
}

// ---- memory -----------------------------------------------------------------------

/// How the child gets one VM entry of the parent's guest range.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Backing {
    /// A copy-on-write copy (memory entry).
    Copy,
    /// The same memory (memory entry).
    Share,
    /// Fresh zero-filled memory: the entry was never touched.
    Fresh,
}

struct Region {
    start: u64,
    len: u64,
    prot: i32,
    max_prot: i32,
    backing: Backing,
    /// A copy that the previous region's memory entry covers too, or
    /// fresh memory allocated with the previous region's: adjacent entries
    /// of either are taken as one, one memory entry and one mapping (or
    /// allocation) instead of one per VM entry, and each keeps its own
    /// protection.
    joined: bool,
}

/// Memory entries of every guest mapping, with their table. The ports are
/// ours until they are sent.
struct Snapshot {
    regions: Vec<Region>,
    entries: Vec<Port>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        for &e in &self.entries {
            // SAFETY: our send rights to the memory entries.
            unsafe { mach_port_deallocate(task(), e) };
        }
    }
}

fn in_window(addr: u64) -> bool {
    (window::BASE..window::BASE + window::SIZE).contains(&addr)
}

/// Whether region `r` may be copied or allocated with the region before
/// it, `prev`: adjacent copies or adjacent fresh memory, neither of them
/// JIT memory (`map_jit`), both in the heap window or both outside it.
fn joins(prev: &Region, r: &Region) -> bool {
    prev.backing == r.backing
        && r.backing != Backing::Share
        && prev.prot != VM_PROT_ALL
        && r.prot != VM_PROT_ALL
        && prev.start + prev.len == r.start
        && in_window(prev.start) == in_window(r.start)
}

/// The regions from `i` that one memory entry (or allocation) covers:
/// `regions[i]` and the regions joined to it.
fn run(regions: &[Region], i: usize) -> usize {
    1 + regions[i + 1..].iter().take_while(|r| r.joined).count()
}

fn snapshot() -> Result<Snapshot, i64> {
    let mut s = Snapshot {
        regions: Vec::new(),
        entries: Vec::new(),
    };
    let mut at = arena::LO;
    while let Some(i) = vmmap::info_at(at) {
        if i.start >= arena::HI {
            break;
        }
        at = i.end;
        let start = i.start.max(arena::LO);
        let len = i.end.min(arena::HI) - start;
        if i.tag == window::TAG {
            // Reserved heap window pages: the child reserves its own.
            continue;
        }
        // The string pages are the process's stack, mapped from its record.
        let backing = if i.shared && !super::super::procrec::is_strings(start) {
            Backing::Share
        } else if i.empty {
            Backing::Fresh
        } else {
            Backing::Copy
        };
        let mut region = Region {
            start,
            len,
            prot: i.prot as i32 & VM_PROT_ALL,
            max_prot: i.max_prot as i32 & VM_PROT_ALL,
            backing,
            joined: false,
        };
        region.joined = s.regions.last().is_some_and(|prev| joins(prev, &region));
        s.regions.push(region);
    }
    let mut i = 0;
    while i < s.regions.len() {
        let n = run(&s.regions, i);
        if s.regions[i].backing != Backing::Fresh {
            let (port, max_prot) = entry(&s.regions[i..i + n])?;
            s.entries.push(port);
            s.regions[i].max_prot = max_prot;
        }
        i += n;
    }
    Ok(s)
}

/// A memory entry for `regions` (one shared region, or a run of adjacent
/// copies), with the maximum protection the child's mapping of it may
/// have.
///
/// A copy may become anything. The memory itself allows what its mapping
/// here allows at most, but Darwin refuses some of those for an entry (a
/// file mapped shared refuses the execute permission it may be given with
/// mprotect), so less is asked for until the protection it has now.
fn entry(regions: &[Region]) -> Result<(Port, i32), i64> {
    let first = &regions[0];
    let (start, prot, max_prot, backing) = (first.start, first.prot, first.max_prot, first.backing);
    let len = regions.iter().map(|r| r.len).sum::<u64>();
    let perms: &[i32] = match backing {
        Backing::Share => &[max_prot, max_prot & !VM_PROT_EXECUTE, prot],
        _ => &[VM_PROT_ALL],
    };
    let flag = match backing {
        Backing::Share => MAP_MEM_VM_SHARE,
        _ => MAP_MEM_VM_COPY,
    };
    // A copy needs to read the pages.
    let unreadable: Vec<&Region> = regions
        .iter()
        .filter(|r| r.backing == Backing::Copy && r.prot & VM_PROT_READ == 0)
        .collect();
    let restore = |opened: &[&Region]| {
        for r in opened {
            // SAFETY: restoring the protection of our own guest memory.
            unsafe { mach_vm_protect(task(), r.start, r.len, 0, r.prot) };
        }
    };
    for (n, r) in unreadable.iter().enumerate() {
        // SAFETY: changing the protection of our own guest memory, restored
        // below.
        if unsafe { mach_vm_protect(task(), r.start, r.len, 0, r.prot | VM_PROT_READ) } != 0 {
            restore(&unreadable[..n]);
            return Err(-(ENOMEM as i64));
        }
    }
    let (mut size, mut port, mut kr, mut max) = (len, 0, -1, 0);
    for &perm in perms.iter().filter(|&&p| p & prot == prot) {
        size = len;
        max = perm;
        // SAFETY: a memory entry for our own mappings.
        kr = unsafe {
            mach_make_memory_entry_64(task(), &mut size, start, perm | flag, &mut port, 0)
        };
        if kr == 0 {
            break;
        }
    }
    restore(&unreadable);
    if kr != 0 || size < len {
        crate::diag!(
            "[linux-abi] fork: no memory entry for {start:#x}..{:#x} (kr {kr:#x})",
            start + len
        );
        if kr == 0 {
            // SAFETY: the entry we just made.
            unsafe { mach_port_deallocate(task(), port) };
        }
        return Err(-(ENOMEM as i64));
    }
    Ok((port, max))
}

fn save_regions(w: &mut Writer, regions: &[Region]) {
    w.seq(regions.iter(), |w, r| {
        w.u64(r.start);
        w.u64(r.len);
        w.i32(r.prot);
        w.i32(r.max_prot);
        w.u32(r.backing as u32);
        w.bool(r.joined);
    });
}

/// Map the parent's guest memory at its addresses.
fn map_regions(r: &mut Reader, entries: &[Port]) -> Result<(), String> {
    let regions = r.seq(|r| Region {
        start: r.u64(),
        len: r.u64(),
        prot: r.i32(),
        max_prot: r.i32(),
        backing: match r.u32() {
            0 => Backing::Copy,
            1 => Backing::Share,
            _ => Backing::Fresh,
        },
        joined: r.bool(),
    });
    let mut entries = entries.iter();
    let mut i = 0;
    while i < regions.len() {
        let n = run(&regions, i);
        let all = &regions[i..i + n];
        let (g, joined) = (&all[0], &all[1..]);
        i += n;
        // Only the heap window is mapped (reserved) here already.
        let overwrite = if in_window(g.start) {
            VM_FLAGS_OVERWRITE
        } else {
            0
        };
        let flags = VM_FLAGS_FIXED | overwrite;
        if g.prot == VM_PROT_ALL {
            let src = if g.backing == Backing::Fresh {
                None
            } else {
                let Some(&e) = entries.next() else {
                    return Err("fork: fewer memory entries than regions".into());
                };
                Some(e)
            };
            map_jit(g.start, g.len, src)?;
            continue;
        }
        let mut addr = g.start;
        let len = g.len + joined.iter().map(|r| r.len).sum::<u64>();
        // SAFETY (all arms): mapping the parent's memory into our own guest
        // range, which nothing else of ours uses.
        let kr = unsafe {
            match g.backing {
                Backing::Fresh => {
                    let kr = mach_vm_allocate(task(), &mut addr, len, flags);
                    if kr == 0 {
                        reprotect(VM_PROT_DEFAULT, all)
                    } else {
                        kr
                    }
                }
                b => {
                    let Some(&e) = entries.next() else {
                        return Err("fork: fewer memory entries than regions".into());
                    };
                    let inherit = match b {
                        Backing::Share => VM_INHERIT_SHARE,
                        _ => VM_INHERIT_COPY,
                    };
                    let kr = map_entry(&mut addr, len, flags, e, g.prot, g.max_prot, inherit);
                    if kr == 0 && !joined.is_empty() {
                        // The mapping has the first region's protection.
                        reprotect(g.prot, joined)
                    } else {
                        kr
                    }
                }
            }
        };
        if kr != 0 {
            return Err(format!(
                "fork: cannot map {:#x}..{:#x} (kr {kr:#x})",
                g.start,
                g.start + len
            ));
        }
    }
    Ok(())
}

/// Give each of `regions`, mapped with protection `mapped`, its own,
/// one call for each span of adjacent regions of one protection.
fn reprotect(mapped: i32, regions: &[Region]) -> Kr {
    let mut i = 0;
    while i < regions.len() {
        let (start, prot) = (regions[i].start, regions[i].prot);
        let n = regions[i..].iter().take_while(|r| r.prot == prot).count();
        let len = regions[i..i + n].iter().map(|r| r.len).sum::<u64>();
        i += n;
        if prot == mapped {
            continue;
        }
        // SAFETY: our own mapping of the parent's copy.
        let kr = unsafe { mach_vm_protect(task(), start, len, 0, prot) };
        if kr != 0 {
            return kr;
        }
    }
    0
}

/// Map memory entry `e` at `addr` with protection `prot`. Execute is
/// added after the mapping: a page faulted through an entry mapped
/// executable is taken from every other mapping of it on each fault, so
/// the processes sharing a library's code would refault it endlessly
/// (#444). Code made executable with mprotect has no such cost.
fn map_entry(
    addr: &mut u64,
    len: u64,
    flags: i32,
    e: Port,
    prot: i32,
    max: i32,
    inherit: u32,
) -> Kr {
    // SAFETY: the caller owns the target range.
    unsafe {
        let kr = mach_vm_map(
            task(),
            addr,
            len,
            0,
            flags,
            e,
            0,
            0,
            prot & !VM_PROT_EXECUTE,
            max,
            inherit,
        );
        if kr == 0 && prot & VM_PROT_EXECUTE != 0 {
            mach_vm_protect(task(), *addr, len, 0, prot)
        } else {
            kr
        }
    }
}

/// JIT memory (RWX, `jit`): a fresh `MAP_JIT` mapping at the parent's
/// address, filled from the parent's copy `src`.
fn map_jit(start: u64, len: u64, src: Option<Port>) -> Result<(), String> {
    let mut tmp = 0;
    if let Some(e) = src {
        // SAFETY: mapping the parent's copy anywhere, to read it.
        let kr = unsafe {
            mach_vm_map(
                task(),
                &mut tmp,
                len,
                0,
                VM_FLAGS_ANYWHERE,
                e,
                0,
                0,
                VM_PROT_READ,
                VM_PROT_READ,
                VM_INHERIT_COPY,
            )
        };
        if kr != 0 {
            return Err(format!(
                "fork: cannot read JIT memory at {start:#x} (kr {kr:#x})"
            ));
        }
    }
    let r = crate::sys::jit::map_at(start, len, (tmp != 0).then_some(tmp as *const u8));
    if tmp != 0 {
        // SAFETY: the view mapped above.
        unsafe { mach_vm_deallocate(task(), tmp, len) };
    }
    r.map_err(|e| format!("fork: cannot map JIT memory at {start:#x} ({e})"))
}

// ---- descriptors --------------------------------------------------------------------

/// Native operations may hold process-owned lock descriptions while a fork
/// captures its explicit owner receipts. Keep those operations out of that
/// capture; unrelated host descriptors are never selected for inheritance.
static OWN_FDS: RwLock<()> = RwLock::new(());

/// Keep forks out while the layer has a locked fd of its own open.
pub fn own_fds() -> RwLockReadGuard<'static, ()> {
    OWN_FDS.read()
}

// ---- the parent ---------------------------------------------------------------------

/// What the forking `clone` asked for, as the child applies it.
pub struct ChildSetup {
    pub shared_files: Option<i32>,
    pub new_mount_namespace: bool,
    /// New stack pointer (0: the parent's).
    pub stack: u64,
    /// CLONE_SETTLS's thread pointer.
    pub tls: Option<u64>,
    /// CLONE_CHILD_SETTID's word.
    pub set_tid: u64,
    /// CLONE_CHILD_CLEARTID's word.
    pub clear_tid: u64,
    /// A vfork parent's wait pipe (read end, write end): the child keeps
    /// the write end until it execs or exits.
    pub vfork: Option<(i32, i32)>,
    /// The tracer and options the child starts traced with (a clone event).
    pub traced: Option<(i32, u64)>,
    /// For an own-files thread: the process it is a thread of.
    pub thread_of: Option<i32>,
}

fn save_context(w: &mut Writer, ctx: &GuestContext) {
    for v in ctx.x {
        w.u64(v);
    }
    for v in [ctx.sp, ctx.pc, ctx.nzcv, ctx.fpcr, ctx.fpsr, ctx.stub_ret] {
        w.u64(v);
    }
    for v in ctx.v {
        w.u64(v as u64);
        w.u64((v >> 64) as u64);
    }
}

fn load_context(r: &mut Reader, ctx: &mut GuestContext) {
    for v in &mut ctx.x {
        *v = r.u64();
    }
    for v in [
        &mut ctx.sp,
        &mut ctx.pc,
        &mut ctx.nzcv,
        &mut ctx.fpcr,
        &mut ctx.fpsr,
        &mut ctx.stub_ret,
    ] {
        *v = r.u64();
    }
    for v in &mut ctx.v {
        *v = r.u64() as u128 | (r.u64() as u128) << 64;
    }
}

/// The used part of the calling thread's shadow call stack (a mapping of
/// its own between guard pages, filled upwards).
fn shadow_stack() -> Vec<u8> {
    let scs = context::guest_scs();
    match vmmap::info_at(scs) {
        // SAFETY: the used part of this thread's shadow stack.
        Some(i) if i.start <= scs && scs < i.end => unsafe {
            std::slice::from_raw_parts(i.start as *const u8, (scs - i.start) as usize).to_vec()
        },
        _ => Vec::new(),
    }
}

pub(super) fn mapping_lease() -> Result<
    (
        Option<aim_storage::verity_control::ForkLease>,
        super::super::verity_pager::VmExclusive,
    ),
    i64,
> {
    let io = |error: std::io::Error| {
        -(crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
    };
    // From here until the memory and its records are copied, no mapping
    // changes, as Linux holds mmap_lock for writing while it copies the
    // mappings. The lease is taken first: it waits for enables in
    // progress, which hold the epoch; a verified mapping made or removed
    // meanwhile needs another one.
    loop {
        let tracked = super::super::verity_pager::tracked_identities().map_err(io)?;
        let identity_count = tracked.len();
        // Without verified mappings there is nothing to hand over.
        let fork_lease = (!tracked.is_empty())
            .then(crate::verity_client)
            .flatten()
            .map(|client| client.fork_lease(tracked.iter().copied()))
            .transpose()
            .map_err(|error| {
                crate::diag!(
                    "[linux-abi] fork mapping admission ({identity_count} identities): {error}"
                );
                io(error)
            })?;
        let epoch = super::super::verity_pager::exclusive_mutation();
        // The child is registered for exactly what it maps.
        if super::super::verity_pager::tracked_identities().map_err(io)? == tracked {
            return Ok((fork_lease, epoch));
        }
        drop(epoch);
        if let Some(lease) = fork_lease {
            lease.abort().map_err(io)?;
        }
    }
}

fn save_vfork(w: &mut Writer, pipe: Option<(i32, i32)>) {
    w.opt(pipe, |w, (rd, wr)| {
        w.retain_private(rd);
        w.retain_private(wr);
        w.i32(rd);
        w.i32(wr)
    });
}
/// Fork the calling guest thread's process; the child's pid.
pub fn fork(ctx: &GuestContext, setup: &ChildSetup, runtime: &[CString]) -> Result<i32, i64> {
    let exe = super::super::exec::launch_exe().ok_or(-(libc::ENOEXEC as i64))?;
    let mount_text =
        crate::vfs::fork_mounts_text(setup.new_mount_namespace).map_err(|error| -(error as i64))?;
    let mut w = Writer::default();
    w.u64(setup.stack);
    w.opt(setup.tls, |w, v| w.u64(v));
    w.u64(setup.set_tid);
    w.u64(setup.clear_tid);
    save_vfork(&mut w, setup.vfork);
    w.opt(setup.traced, |w, (tracer, options)| {
        w.i32(tracer);
        w.u64(options);
    });
    w.opt(setup.thread_of, |w, p| w.i32(p));
    w.opt(setup.shared_files, |w, fd| w.i32(fd));
    save_context(&mut w, ctx);
    w.u64(context::guest_tp());
    w.bytes(&shadow_stack());
    w.str(&crate::vfs::cwd());
    w.str(&mount_text);
    // The memory regions and the process's state (`state::save_process`)
    // follow the head in the blob. They are taken once the child has been
    // started, so they are put in place last.
    let head = w.written();
    let io = |error: std::io::Error| {
        -(crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)) as i64)
    };
    let (fork_lease, epoch) = mapping_lease()?;
    let mut pager = super::super::verity_pager::ForkSnapshot::capture().map_err(io)?;
    let own = OWN_FDS.write();
    let fd_guard = fdtab::lifecycle();
    let files = fdtab::fork_guest_snapshot().map_err(|error| -(error as i64))?;
    state::save_files(&mut w, &mount_text, &files.slots);
    crate::sys::epoll::save_edges(&mut w).map_err(|error| -(error as i64))?;
    let diag = crate::diag::log_fd();
    if !files.slots.contains(&diag) {
        w.retain_private(diag);
    }
    let private_receipts = w.take_private().map_err(|error| -(error as i64))?;
    let mut transfers = pager.private_fds();
    {
        use std::os::fd::AsRawFd;
        let mut targets: HashSet<_> = transfers.iter().map(|&(_, target)| target).collect();
        targets.reserve(private_receipts.len() + files.owners.len());
        for receipt in private_receipts.iter().chain(&files.owners) {
            if targets.insert(receipt.target()) {
                transfers.push((receipt.source().as_raw_fd(), receipt.target()));
            }
        }
    }
    // Exit must see the handover before a child can own our send right.
    let _pending = Pending::begin();
    if super::super::thread::group_exiting() {
        return Err(-(EAGAIN as i64));
    }
    let port = new_port()?;
    let mut inherited = crate::sys::epoll::group_files(&files.slots);
    inherited.extend(setup.shared_files);
    let spawned = spawn(exe, runtime, &files, &transfers, port, &inherited);
    // Its reclaim would wait for the epoch this thread holds.
    debug_assert!(!fdtab::reclaim_pending());
    drop(fd_guard);
    drop(own);

    let pid = match spawned {
        Ok(pid) => {
            if let Err(error) = crate::vfs::publish_fork_mounts(pid, &mount_text) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            // Before the handover: the child keeps this entry.
            if let Err(error) = crate::sys::cred::note_child(pid) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            if let Err(error) = crate::sys::pty_owner::inherit_child(pid) {
                abandon(pid, port);
                return Err(-(error as i64));
            }
            if unsafe { libc::kill(pid, libc::SIGCONT) } != 0 {
                let error = errno::last();
                abandon(pid, port);
                return Err(-(error as i64));
            }
            pid
        }
        Err(e) => {
            // SAFETY: our port's send and receive rights.
            unsafe {
                mach_port_deallocate(task(), port);
                mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
            }
            return Err(e);
        }
    };
    // The memory is copied while the child starts (exec, dyld, the
    // runtime's own set-up); it asks for its state only after that. The
    // verified mappings' page states are held still meanwhile.
    let snap = pager.freeze().map_err(io).and_then(|frozen| {
        let snap = snapshot();
        drop(frozen);
        snap
    });
    let snap = match snap {
        Ok(snap) => snap,
        Err(error) => {
            drop(epoch);
            abandon(pid, port);
            return Err(error);
        }
    };
    let mut memory = Writer::default();
    save_regions(&mut memory, &snap.regions);
    state::save_process(&mut memory);
    let written = pager.write(&mut w);
    drop(epoch);
    if let Err(error) = written {
        abandon(pid, port);
        return Err(io(error));
    }
    w.seq(files.flags.iter(), |w, (fd, cloexec, status)| {
        w.i32(*fd);
        w.bool(*cloexec);
        w.i32(*status);
    });
    let mut blob = w.into_bytes();
    blob.splice(head..head, memory.into_bytes());
    // The caller cannot return until the child has restored its task.
    // Serve it here so a failed transfer cannot look like a successful fork.
    if let Err(error) = serve(port, snap, blob, fork_lease) {
        reap_unpublished(pid);
        return Err(error);
    }
    Ok(pid)
}

pub(super) struct Pending;

impl Pending {
    pub(super) fn begin() -> Self {
        *lock(&HANDOVERS.0) += 1;
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        *lock(&HANDOVERS.0) -= 1;
        HANDOVERS.1.notify_all();
    }
}

/// Handovers in progress, and a wakeup when one ends.
static HANDOVERS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before this process ends or execs: let the children it forked take
/// their state first (each within the handover timeout).
pub fn wait_handovers() {
    let deadline = Instant::now() + Duration::from_millis(HANDOVER_TIMEOUT_MS as u64);
    let mut n = lock(&HANDOVERS.0);
    while *n > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        n = HANDOVERS
            .1
            .wait_timeout(n, left)
            .map_or_else(|e| e.into_inner().0, |r| r.0);
    }
}

/// Kill and reap a spawned child that is not handed its state, and drop
/// our rights to its port.
fn abandon(pid: i32, port: Port) {
    reap_unpublished(pid);
    // SAFETY: our port's send and receive rights.
    unsafe {
        mach_port_deallocate(task(), port);
        mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    }
}

pub(super) fn reap_unpublished(pid: i32) {
    // Only signal a still-live child. It may already have died while
    // restoring its descriptors, or have been collected by another waiter.
    let mut options = libc::WNOHANG;
    loop {
        // SAFETY: waiting for the child created by this call.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), options) };
        if result == pid {
            super::super::cred::forget(pid);
            return;
        }
        if result == 0 {
            // SAFETY: this is our unpublished child.
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                let error = errno::last();
                if error != errno::ESRCH {
                    crate::diag!("[linux-abi] fork cleanup kill pid={pid} errno={error}");
                    return;
                }
            }
            options = 0;
        } else if errno::last() != errno::EINTR {
            crate::diag!("[linux-abi] fork cleanup pid={pid} errno={}", errno::last());
            return;
        }
    }
}

fn new_port() -> Result<Port, i64> {
    let mut port = 0;
    // SAFETY: a fresh receive right with one send right.
    unsafe {
        if mach_port_allocate(task(), MACH_PORT_RIGHT_RECEIVE, &mut port) != 0 {
            return Err(-(EAGAIN as i64));
        }
        if mach_port_insert_right(task(), port, port, MACH_MSG_TYPE_MAKE_SEND) != 0 {
            mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1);
            return Err(-(EAGAIN as i64));
        }
    }
    Ok(port)
}

/// `posix_spawn` `linux-run --fork-child KQUEUES` with the fds and `port`.
/// KQUEUES are the fd numbers of the guest's kqueues, which the child holds
/// with placeholders from its start until it has rebuilt them.
fn spawn(
    exe: &CString,
    runtime: &[CString],
    files: &fdtab::ForkFiles,
    private_fds: &[(i32, i32)],
    port: Port,
    inherited: &[i32],
) -> Result<i32, i64> {
    let kqueues = reservation_text(&files.queues, &files.flags, private_fds, inherited)?;
    let mut argv: Vec<*const libc::c_char> = vec![exe.as_ptr()];
    argv.extend(runtime.iter().map(|a| a.as_ptr()));
    let fork_child = c"--fork-child";
    argv.extend([fork_child.as_ptr(), kqueues.as_ptr(), std::ptr::null()]);
    spawn_program_suspended(exe, &argv, private_fds, port, true, inherited)
}
fn reservation_text(
    kqueues: &[i32],
    fds: &[(i32, bool, i32)],
    transfers: &[(i32, i32)],
    inherited: &[i32],
) -> Result<CString, i64> {
    // Only format numbers here. spawn_program_suspended validates the
    // transfers under the fd lifecycle lock before installing file actions.
    let guest: HashSet<_> = fds.iter().map(|&(fd, ..)| fd).collect();
    let queues = kqueues
        .iter()
        .map(i32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let relocations = transfers
        .iter()
        .filter(|(_, target)| *target >= 10240)
        .map(|(source, target)| format!("{source}:{target}"))
        .collect::<Vec<_>>()
        .join(",");
    let private = transfers
        .iter()
        .filter(|(_, target)| !guest.contains(target))
        .map(|(_, target)| target.to_string())
        .chain(inherited.iter().map(i32::to_string))
        .collect::<Vec<_>>()
        .join(",");
    CString::new(format!("{queues};{relocations};{private}"))
        .map_err(|_| -(crate::errno::EINVAL as i64))
}
#[cfg(test)]
fn spawn_program(
    exe: &CString,
    argv: &[*const libc::c_char],
    transfers: &[(i32, i32)],
    port: Port,
) -> Result<i32, i64> {
    spawn_program_suspended(exe, argv, transfers, port, false, &[])
}
fn spawn_program_suspended(
    exe: &CString,
    argv: &[*const libc::c_char],
    transfers: &[(i32, i32)],
    port: Port,
    suspended: bool,
    inherited: &[i32],
) -> Result<i32, i64> {
    validate_transfers(transfers)?;
    if inherited.iter().any(|&fd| {
        !(3..10240).contains(&fd)
            || !fdtab::is_hidden(fd)
            || fdtab::visible(fd)
            || transfers
                .iter()
                .any(|&(source, target)| source == fd || target == fd)
    }) {
        return Err(-(crate::errno::EBADF as i64));
    }
    struct Setup {
        attr: libc::posix_spawnattr_t,
        actions: libc::posix_spawn_file_actions_t,
    }
    impl Drop for Setup {
        fn drop(&mut self) {
            unsafe {
                if !self.actions.is_null() {
                    libc::posix_spawn_file_actions_destroy(&mut self.actions);
                }
                if !self.attr.is_null() {
                    libc::posix_spawnattr_destroy(&mut self.attr);
                }
            }
        }
    }
    let mut setup = Setup {
        attr: std::ptr::null_mut(),
        actions: std::ptr::null_mut(),
    };
    let mut pid = 0;
    let checked = |error: i32| {
        if error == 0 {
            Ok(())
        } else {
            Err(-(errno::from_darwin(error) as i64))
        }
    };
    unsafe {
        checked(libc::posix_spawnattr_init(&mut setup.attr))?;
        aim_process::disclaim(&mut setup.attr).map_err(|error| {
            -(errno::from_darwin(error.raw_os_error().unwrap_or(libc::ENOSYS)) as i64)
        })?;
        checked(libc::posix_spawn_file_actions_init(&mut setup.actions))?;
        let mut all: libc::sigset_t = 0;
        libc::sigfillset(&mut all);
        let none: libc::sigset_t = 0;
        checked(libc::posix_spawnattr_setsigdefault(&mut setup.attr, &all))?;
        checked(libc::posix_spawnattr_setsigmask(&mut setup.attr, &none))?;
        checked(libc::posix_spawnattr_setflags(
            &mut setup.attr,
            (libc::POSIX_SPAWN_CLOEXEC_DEFAULT
                | libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK
                | if suspended { 0x80 } else { 0 }) as i16,
        ))?;
        let mut ports = [port];
        checked(posix_spawnattr_set_registered_ports_np(
            &mut setup.attr,
            ports.as_mut_ptr(),
            1,
        ))?;
        // Closing even a temporary duplicate releases the parent's
        // process-scoped record locks on the shared file table.
        for &fd in inherited {
            checked(posix_spawn_file_actions_addinherit_np(
                &mut setup.actions,
                fd,
            ))?;
        }
        for &(source, target) in transfers {
            checked(if target >= 10240 {
                posix_spawn_file_actions_addinherit_np(&mut setup.actions, source)
            } else {
                libc::posix_spawn_file_actions_adddup2(&mut setup.actions, source, target)
            })?;
        }
        checked(libc::posix_spawn(
            &mut pid,
            exe.as_ptr(),
            &setup.actions,
            &setup.attr,
            argv.as_ptr() as *const *mut libc::c_char,
            *_NSGetEnviron() as *const *mut libc::c_char,
        ))?;
    }
    Ok(pid)
}

#[cfg(test)]
mod namespace_receipt_tests;

/// Consume the parent's port rights whether or not the child reaches READY.
fn serve(
    port: Port,
    snap: Snapshot,
    blob: Vec<u8>,
    mut lease: Option<aim_storage::verity_control::ForkLease>,
) -> Result<(), i64> {
    // SAFETY: the child's send right is now the only one. Its death must
    // wake both the initial receive and the wait for restoration.
    let kr = unsafe {
        mach_port_deallocate(task(), port);
        let mut prev = 0;
        mach_port_request_notification(
            task(),
            port,
            MACH_NOTIFY_NO_SENDERS,
            0,
            port,
            MACH_MSG_TYPE_MAKE_SEND_ONCE,
            &mut prev,
        )
    };
    let result = if kr == 0 {
        transfer(port, snap, blob, &mut lease)
    } else {
        crate::diag!("[linux-abi] fork no-senders registration: kr {kr:#x}");
        Err(-(EAGAIN as i64))
    };
    if let Some(lease) = lease {
        if let Err(error) = lease.abort() {
            crate::diag!("[linux-abi] fork verity abort: {error}");
        }
    }
    // SAFETY: dropping our receive right; the child's send right dies.
    unsafe { mach_port_mod_refs(task(), port, MACH_PORT_RIGHT_RECEIVE, -1) };
    result
}

fn transfer(
    port: Port,
    mut snap: Snapshot,
    blob: Vec<u8>,
    fork_lease: &mut Option<aim_storage::verity_control::ForkLease>,
) -> Result<(), i64> {
    let mut hello: Received<Header> = Received {
        msg: Header::default(),
        trailer: [0; 128],
    };
    // SAFETY: receiving into our buffer on our port.
    let kr = unsafe {
        mach_msg(
            &mut hello.msg,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            std::mem::size_of::<Received<Header>>() as u32,
            port,
            HANDOVER_TIMEOUT_MS,
            0,
        )
    };
    let reply = hello.msg.remote;
    if kr != 0 || hello.msg.id != HELLO || reply == 0 {
        let id = hello.msg.id;
        crate::diag!("[linux-abi] fork: child did not request state (kr {kr:#x}, id {id})");
        return Err(-(errno::EIO as i64));
    }
    let mut msg = Payload {
        header: Header {
            bits: MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSGH_BITS_COMPLEX,
            size: std::mem::size_of::<Payload>() as u32,
            remote: reply,
            ..Header::default()
        },
        descriptors: 2,
        entries: OolPorts {
            address: snap.entries.as_ptr() as u64,
            deallocate: 0,
            copy: MACH_MSG_VIRTUAL_COPY,
            disposition: MACH_MSG_TYPE_MOVE_SEND as u8,
            kind: MACH_MSG_OOL_PORTS_DESCRIPTOR,
            count: snap.entries.len() as u32,
        },
        blob: Ool {
            address: blob.as_ptr() as u64,
            deallocate: 0,
            copy: MACH_MSG_VIRTUAL_COPY,
            pad: 0,
            kind: MACH_MSG_OOL_DESCRIPTOR,
            size: blob.len() as u32,
        },
    };
    // SAFETY: sending our message; the entries' rights move with it.
    let kr = unsafe {
        mach_msg(
            &mut msg.header,
            MACH_SEND_MSG,
            std::mem::size_of::<Payload>() as u32,
            0,
            0,
            0,
            0,
        )
    };
    if kr != 0 {
        crate::diag!("[linux-abi] fork: cannot send the child its state (kr {kr:#x})");
        return Err(-(errno::EIO as i64));
    }
    snap.entries.clear();
    let mut ready = Received {
        msg: Ready::default(),
        trailer: [0; 128],
    };
    let result = unsafe {
        mach_msg(
            &mut ready.msg.header,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            std::mem::size_of::<Received<Ready>>() as u32,
            port,
            HANDOVER_TIMEOUT_MS,
            0,
        )
    };
    if result != 0 || ready.msg.header.id != READY || ready.msg.header.remote == 0 {
        let id = ready.msg.header.id;
        crate::diag!(
            "[linux-abi] fork: child did not acknowledge restore (kr {result:#x}, id {id})"
        );
        return Err(-(errno::EIO as i64));
    }
    let verified = match fork_lease.take() {
        Some(lease) if ready.msg.member != 0 => lease.child_published(ready.msg.member),
        Some(lease) => lease
            .abort()
            .and_then(|_| Err(std::io::Error::from_raw_os_error(libc::EPROTO))),
        None => Ok(()),
    };
    let error = verified
        .err()
        .map(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))
        .unwrap_or(0);
    let mut ack = ReadyAck {
        header: Header {
            bits: MACH_MSG_TYPE_MOVE_SEND_ONCE,
            size: std::mem::size_of::<ReadyAck>() as u32,
            remote: ready.msg.header.remote,
            id: READY_ACK,
            ..Header::default()
        },
        error,
    };
    let sent = unsafe {
        mach_msg(
            &mut ack.header,
            MACH_SEND_MSG,
            std::mem::size_of::<ReadyAck>() as u32,
            0,
            0,
            0,
            0,
        )
    };
    if sent != 0 {
        crate::diag!("[linux-abi] fork ready acknowledgement: kr {sent:#x}");
        return Err(-(errno::EIO as i64));
    }
    if error != 0 {
        return Err(-(error as i64));
    }
    Ok(())
}

// ---- the child ----------------------------------------------------------------------

/// The parent's state, received by a `linux-run --fork-child`.
struct Handover {
    parent: Port,
    blob: Vec<u8>,
    entries: Vec<Port>,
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
fn receive() -> Result<Handover, String> {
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
fn validate_transfers(transfers: &[(i32, i32)]) -> Result<(), i64> {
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
        if let Err(error) = super::super::fd_visibility::hide(fd) {
            for fd in marked {
                super::super::fd_visibility::private_closed(fd);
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
        super::super::ptrace::born_traced(unsafe { libc::getpid() }, tracer, options);
    }
    crate::diag::install_signal_handlers();
    // SAFETY: this thread's fresh context.
    let c = unsafe { &mut *ctx };
    load_context(&mut r, c);
    let tp = r.u64();
    let scs = r.bytes();
    crate::vfs::set_cwd(r.str());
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
    match super::super::verity_pager::ForkSnapshot::restore(&mut r) {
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
    if let Err(error) = super::super::verity_pager::restore_memberships() {
        return format!("fork restored mapping publication: {error}");
    }
    if let Err(error) = crate::sys::epoll::restore_edges(&cleared) {
        return format!("fork epoll edges: errno {error}");
    }
    if let Err(error) = super::super::shared_files::child(shared_files) {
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
        super::hold_vfork(wr);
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
    super::child_started(c, stack, set_tid, clear_tid);
    if let Some(p) = thread_of {
        super::super::procrec::set_tgid(p);
    }
    // SAFETY: this thread's context, holding the forking thread's registers.
    unsafe { context::resume(ctx) }
}

fn confirm_ready(parent: Port, member: u64) -> Result<(), String> {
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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fd_owner_tests;
