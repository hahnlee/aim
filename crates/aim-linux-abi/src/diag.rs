//! Fault reports that name the guest module containing the faulting pc.
//! The host signal handlers themselves are `sys::signal`'s.
//!
//! The layer's own messages ([`diag!`](crate::diag)) go to the diagnostics
//! descriptor: stderr, or with `--stdio-null` a hidden copy of it, so that
//! the guest's stdio can be `/dev/null` as init gives services.

use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

static LOG_FD: AtomicI32 = AtomicI32::new(2);

/// Send the layer's messages to `fd` from now on.
pub fn log_to(fd: i32) {
    LOG_FD.store(fd, Relaxed);
}

pub fn log_fd() -> i32 {
    LOG_FD.load(Relaxed)
}

/// `--diag-fd`: `fd` is the diagnostics descriptor a previous program of
/// this process kept across exec.
pub fn keep_log_fd(fd: i32) {
    crate::sys::fdtab::keep_hidden(fd);
    log_to(fd);
}

/// Fork transfers make private descriptors close-on-exec. The hidden
/// diagnostics descriptor is deliberately retained across guest exec.
pub(crate) fn retain_exec_fd() -> Result<(), crate::errno::Errno> {
    let fd = log_fd();
    if !crate::sys::fdtab::is_hidden(fd) {
        return Ok(());
    }
    // SAFETY: this process owns its hidden diagnostics descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(crate::errno::last());
    }
    if flags & libc::FD_CLOEXEC != 0
        && unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0
    {
        return Err(crate::errno::last());
    }
    Ok(())
}

/// `--stdio-null`: keep stderr as the (hidden, exec-surviving)
/// diagnostics descriptor and give the guest `/dev/null` as stdin, stdout
/// and stderr, as init gives its services. Returns the descriptor.
pub fn stdio_null() -> std::io::Result<i32> {
    // SAFETY: duplicating and replacing this process's own descriptors.
    unsafe {
        // High up, like the layer's other descriptors (`fdtab::hide`).
        let base = crate::sys::fdtab::hidden_base();
        let fd = libc::fcntl(2, libc::F_DUPFD, base);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null < 0 {
            return Err(std::io::Error::last_os_error());
        }
        for std in 0..3 {
            libc::dup2(null, std);
        }
        if null > 2 {
            libc::close(null);
        }
        keep_log_fd(fd);
        Ok(fd)
    }
}

/// One line on the diagnostics descriptor, written with a single `write`.
pub fn write_line(args: std::fmt::Arguments) {
    let mut line = args.to_string();
    line.push('\n');
    let mut rest = line.as_bytes();
    while !rest.is_empty() {
        // SAFETY: writing a local buffer.
        let n = unsafe { libc::write(log_fd(), rest.as_ptr().cast(), rest.len()) };
        if n <= 0 {
            break;
        }
        rest = &rest[n as usize..];
    }
}

/// `eprintln!` for the layer's own messages (see the module docs).
#[macro_export]
macro_rules! diag {
    ($($arg:tt)*) => {
        $crate::diag::write_line(format_args!($($arg)*))
    };
}

#[derive(Clone)]
struct Module {
    start: u64,
    end: u64,
    offset: u64,
    file_offset: Option<u64>,
    name: Arc<str>,
}

type Modules = Vec<Module>;
static MODULES: Mutex<Modules> = Mutex::new(Vec::new());

fn modules() -> std::sync::MutexGuard<'static, Modules> {
    MODULES.lock().unwrap_or_else(|e| e.into_inner())
}

// Keep disjoint live ranges. A surviving suffix still reports offsets
// relative to the original mapping, including after another split.
fn remove(modules: &mut Modules, lo: u64, hi: u64) -> usize {
    let first = modules.partition_point(|m| m.end <= lo);
    if lo >= hi || first == modules.len() || modules[first].start >= hi {
        return first;
    }
    let end = first + modules[first..].partition_point(|m| m.start < hi);
    let left = modules[first].start < lo;
    let right = modules[end - 1].end > hi;
    if left && right && end == first + 1 {
        modules.insert(end, modules[first].clone());
    } else {
        modules.drain(first + usize::from(left)..end - usize::from(right));
    }
    if left {
        modules[first].end = lo;
    }
    let at = first + usize::from(left);
    if right {
        let suffix = &mut modules[at];
        suffix.offset += hi - suffix.start;
        suffix.start = hi;
    }
    at
}

pub(crate) fn forget_modules(lo: u64, hi: u64) {
    remove(&mut modules(), lo, hi);
}

pub(crate) fn remap_modules(old: u64, old_len: u64, new: u64, new_len: u64, keep_old: bool) {
    let mut m = modules();
    let mut moved = Vec::new();
    // A zero old length aliases new_len bytes of a shared mapping.
    let source_len = if old_len == 0 { new_len } else { old_len };
    let limit = old + source_len.min(new_len);
    let first = m.partition_point(|part| part.end <= old);
    for module in m[first..].iter().take_while(|part| part.start < limit) {
        let lo = module.start.max(old);
        let mut part = module.clone();
        part.offset += lo - module.start;
        part.start = new + (lo - old);
        part.end = if module.end >= old + source_len {
            new + new_len
        } else {
            new + (module.end.min(limit) - old)
        };
        moved.push(part);
    }
    if !keep_old {
        remove(&mut m, old, old + old_len);
    }
    let at = remove(&mut m, new, new + new_len);
    m.splice(at..at, moved);
}

pub fn register_module(start: u64, end: u64, name: String) {
    register(start, end, name.into(), None);
}

fn register(start: u64, end: u64, name: Arc<str>, file_offset: Option<u64>) {
    if start >= end {
        return;
    }
    let mut m = modules();
    let at = remove(&mut m, start, end);
    m.insert(
        at,
        Module {
            start,
            end,
            offset: 0,
            file_offset,
            name,
        },
    );
}

/// Record an executable mapping created by the guest from an fd.
pub(crate) fn register_fd_module(start: u64, len: u64, fd: i32, off: u64, st: &libc::stat) {
    let key = crate::cache::FileStat::from_libc(st);
    let name = if let Some(p) = crate::xrt::translated_guest(&key) {
        p
    } else if let Some(host) = crate::xrt::fd_path(fd) {
        crate::vfs::guest_path_of_host(&host)
            .unwrap_or_else(|| host.display().to_string())
            .into()
    } else {
        format!("fd {fd}").into()
    };
    register(start, start + len, name, Some(off));
}

pub fn describe(pc: u64) -> String {
    let m = modules();
    let guest = m
        .get(m.partition_point(|part| part.end <= pc))
        .filter(|part| part.start <= pc)
        .map(|m| {
            let delta = m.offset + (pc - m.start);
            match m.file_offset {
                Some(off) => format!("{}+{off:#x}+{delta:#x}", m.name),
                None => format!("{}+{delta:#x}", m.name),
            }
        });
    drop(m);
    guest
        .or_else(|| host_symbol(pc))
        .unwrap_or_else(|| "?".into())
}

/// A host pc (the layer or a system library) as `symbol+offset (image)`.
fn host_symbol(pc: u64) -> Option<String> {
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: dladdr fills `info` with pointers into loaded images.
    if unsafe { libc::dladdr(pc as *const libc::c_void, &mut info) } == 0 {
        return None;
    }
    let text = |p: *const libc::c_char| {
        // SAFETY: NUL-terminated strings owned by dyld.
        (!p.is_null()).then(|| unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy())
    };
    let image = text(info.dli_fname)?;
    let image = image.rsplit('/').next().unwrap_or(&image).to_string();
    Some(match text(info.dli_sname) {
        Some(symbol) => format!("{symbol}+{:#x} ({image})", pc - info.dli_saddr as u64),
        None => format!("{image}+{:#x}", pc - info.dli_fbase as u64),
    })
}

#[repr(C)]
struct ThreadState64 {
    x: [u64; 29],
    fp: u64,
    lr: u64,
    sp: u64,
    pc: u64,
    cpsr: u32,
    pad: u32,
}

#[repr(C)]
struct ExceptionState64 {
    far: u64,
    esr: u32,
    exception: u32,
}

#[repr(C)]
struct MContext64 {
    es: ExceptionState64,
    ss: ThreadState64,
}

/// Report a fault no guest handler takes.
///
/// # Safety
/// Handler arguments from the kernel.
pub unsafe fn report(sig: i32, info: *mut libc::siginfo_t, uc: *mut libc::c_void) {
    LAST_FAULT.with(|f| f.set(None));
    let uc = uc as *mut libc::ucontext_t;
    // SAFETY: SA_SIGINFO handler arguments from the kernel.
    unsafe {
        let mc = (*uc).uc_mcontext as *const MContext64;
        let ss = &(*mc).ss;
        crate::diag!(
            "[linux-abi] fatal signal {} at pc {:#x} ({}), fault addr {:#x}, esr {:#x}, pid {} tid {} group_exiting={}",
            sig,
            ss.pc,
            describe(ss.pc),
            (*info).si_addr as u64,
            (*mc).es.esr,
            libc::getpid(),
            crate::sys::host_tid(),
            crate::sys::group_exiting()
        );
        crate::diag!(
            "[linux-abi]   lr {:#x} ({}) sp {:#x}",
            ss.lr,
            describe(ss.lr),
            ss.sp
        );
        for i in (0..29).step_by(4) {
            let mut line = String::from("[linux-abi]  ");
            for j in i..(i + 4).min(29) {
                line.push_str(&format!(" x{j:<2} {:#018x}", ss.x[j]));
            }
            crate::diag!("{line}");
        }
        crate::diag!("[linux-abi]   guest tp {:#x}", crate::context::guest_tp());
        frames(ss.fp);
    }
}

/// A synchronous fault handed to a guest handler: signal, pc, lr, fp, sp,
/// fault address and ESR.
#[derive(Clone, Copy)]
pub struct Fault {
    pub sig: i32,
    pub pc: u64,
    pub lr: u64,
    pub fp: u64,
    pub sp: u64,
    pub addr: u64,
    pub esr: u32,
}

thread_local! {
    /// The calling thread's last fault a guest handler took.
    static LAST_FAULT: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) };
}

/// Note a fault a guest handler takes (async-signal-safe: no locks, no
/// allocation). Handlers take faults on purpose (ART's implicit null and
/// stack checks), so it is reported only if the thread then dies of it.
pub fn note_fault(f: Fault) {
    LAST_FAULT.with(|c| c.set(Some(f)));
}

/// The calling thread dies of `sig` by its default action: report the
/// last fault its guest handler took, if it was that signal (a crash
/// handler such as debuggerd's re-raises it).
pub fn report_death(sig: i32) {
    let Some(f) = LAST_FAULT.with(|c| c.take()).filter(|f| f.sig == sig) else {
        return;
    };
    crate::diag!(
        "[linux-abi] fatal signal {sig} after the guest's handler; its last fault on tid {}: pc {:#x} ({}), fault addr {:#x}, esr {:#x}",
        crate::sys::host_tid(),
        f.pc,
        describe(f.pc),
        f.addr,
        f.esr
    );
    crate::diag!(
        "[linux-abi]   lr {:#x} ({}) sp {:#x}",
        f.lr,
        describe(f.lr),
        f.sp
    );
    frames(f.fp);
}

/// Most frames of a frame-pointer walk.
const FRAMES: usize = 16;

/// The return addresses of the frame-record chain from `fp` (AAPCS64:
/// [fp] is the caller's fp, [fp + 8] the return address), each read
/// fault-safely; the walk stops at a record that does not lie above the
/// last one.
pub(crate) fn frame_returns(mut fp: u64) -> impl Iterator<Item = u64> {
    (0..FRAMES).map_while(move |_| {
        if fp == 0 || fp % 16 != 0 {
            return None;
        }
        let mut rec = [0u64; 2];
        let mut got = 0u64;
        // SAFETY: a fault-safe copy from our own task into a local.
        let kr = unsafe {
            mach_vm_read_overwrite(mach_task_self_, fp, 16, rec.as_mut_ptr() as u64, &mut got)
        };
        if kr != 0 || got != 16 || rec[1] == 0 {
            return None;
        }
        // Return addresses may carry a PAC signature in the top bits.
        let ret = rec[1] & 0x00ff_ffff_ffff_ffff;
        fp = if rec[0] > fp { rec[0] } else { 0 };
        Some(ret)
    })
}

fn frames(fp: u64) {
    for (i, ret) in frame_returns(fp).enumerate() {
        crate::diag!("[linux-abi]   #{i:02} {ret:#x} ({})", describe(ret));
    }
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_read_overwrite(t: libc::mach_port_t, a: u64, s: u64, d: u64, o: *mut u64) -> i32;
}

/// Install the host signal handlers (faults, `brk` sites, guest signals).
/// Each guest thread gets its host alternate stack in
/// `context::init_thread`.
pub fn install_signal_handlers() {
    crate::sys::install_host_handlers();
}

/// execve in place: the old image's mappings are gone.
pub(crate) fn exec_reset() {
    modules().clear();
}

/// Fork: the named executable mappings, for diagnostics.
pub(crate) fn fork_save(w: &mut crate::sys::fork_state::Writer) {
    let m = modules();
    w.seq(m.iter(), |w, m| {
        w.u64(m.start);
        w.u64(m.offset);
        w.u64(m.end);
        w.bool(m.file_offset.is_some());
        if let Some(off) = m.file_offset {
            w.u64(off);
        }
        w.str(&m.name);
    });
}

pub(crate) fn fork_restore(r: &mut crate::sys::fork_state::Reader) {
    *modules() = r.seq(|r| Module {
        start: r.u64(),
        offset: r.u64(),
        end: r.u64(),
        file_offset: r.bool().then(|| r.u64()),
        name: r.str().into(),
    });
}

#[test]
fn module_holes_preserve_offsets_and_retire_reused_addresses() {
    let mut m = Modules::new();
    let entry = |end| Module {
        start: 10,
        end,
        offset: 0,
        file_offset: Some(0),
        name: "lib".into(),
    };
    m.push(entry(100));
    remove(&mut m, 20, 40);
    remove(&mut m, 45, 55);
    assert_eq!(m[0].end, 20);
    assert_eq!((m[1].end, m[1].offset), (45, 30));
    assert_eq!(m[2].offset, 45);
    remove(&mut m, 20, 55);
    assert_eq!(m.len(), 2);
    remove(&mut m, 0, 100);
    assert!(m.is_empty());
    for _ in 0..1000 {
        m.push(entry(20));
        remove(&mut m, 10, 20);
        assert!(m.is_empty());
    }
}

#[test]
fn diagnostic_mapping_survives_remap_and_fork() {
    if crate::sys::fdtab::isolated_kernel_test("diag::diagnostic_mapping_survives_remap_and_fork") {
        return;
    }
    register(100, 200, "lib".into(), Some(64));
    forget_modules(120, 140);
    remap_modules(140, 60, 300, 80, false);
    assert_eq!(describe(305), "lib+0x40+0x2d");
    assert_eq!(describe(370), "lib+0x40+0x6e");
    assert!(!modules().iter().any(|m| m.start == 140));
    remap_modules(300, 80, 500, 30, true);
    let mut writer = crate::sys::fork_state::Writer::default();
    fork_save(&mut writer);
    exec_reset();
    fork_restore(&mut crate::sys::fork_state::Reader::new(
        &writer.into_bytes(),
    ));
    assert_eq!(describe(305), "lib+0x40+0x2d");
    assert_eq!(describe(505), "lib+0x40+0x2d");
    assert_eq!(modules().last().unwrap().end, 530);
    remap_modules(500, 0, 600, 20, false);
    assert_eq!(describe(505), "lib+0x40+0x2d");
    assert_eq!(describe(605), "lib+0x40+0x2d");
    register_module(600, 610, "replacement".into());
    assert_eq!(describe(605), "replacement+0x5");
    assert_eq!(describe(615), "lib+0x40+0x37");
}
