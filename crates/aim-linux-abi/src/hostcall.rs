//! Host-call dispatch (ADR 0012 boundary 2; `docs/host-call.md`).
//!
//! A guest reaches a host module with the Linux syscall
//! [`aim_hostcall::SYSCALL_NR`]. The syscall entry sends it here on its
//! own path: guest x19/x20 are kept on the guest stack, the host stack is
//! switched to, and [`linux_abi_hostcall`] runs as an ordinary C function,
//! so only the AAPCS64 callee-saved registers survive (the contract the
//! guest wrapper declares). Traced runs and `brk` fallback sites come
//! through [`crate::sys`] with the full register save instead.
//!
//! Modules are Rust crates linked into the syscall layer; [`MODULES`] is the
//! registry, indexed by module id, with a retired id left empty.

use std::sync::atomic::{AtomicBool, Ordering};

use aim_hostcall::{ABI_VERSION, FN_VERSION, HostModule, errno, module};

static CORE: HostModule = HostModule {
    id: module::CORE,
    name: "core",
    version: ABI_VERSION,
    call: core_call,
};

unsafe fn core_call(_func: u32, _args: u64, _len: u64) -> i64 {
    -(errno::ENOSYS as i64)
}

/// Every host module, at the index of its id; `None` for a retired id,
/// which is never reused.
static MODULES: &[Option<&HostModule>] = &[
    Some(&CORE),
    Some(&aim_host_health::MODULE),
    Some(&aim_host_gpu::MODULE),
    Some(&aim_host_display::MODULE),
    // module::THERMAL (#641).
    None,
    Some(&aim_host_sensors::SENSORS),
    Some(&aim_host_location::MODULE),
    Some(&aim_host_audio::MODULE),
    Some(&aim_host_bluetooth::MODULE),
    Some(&aim_host_camera::MODULE),
    Some(&aim_host_memory::MODULE),
    Some(&aim_host_vulkan::MODULE),
    Some(&crate::sys::IMAGE),
    Some(&crate::sys::CPU),
];

const _: () = {
    // The syscall entry matches the number with one `movz ..., lsl #16`.
    assert!(aim_hostcall::SYSCALL_NR & !0xffff_0000 == 0);
    let mut i = 0;
    while i < MODULES.len() {
        if let Some(m) = MODULES[i] {
            assert!(m.id as usize == i, "MODULES must be indexed by id");
        }
        i += 1;
    }
};

/// Whether this process has called a host module other than the core one
/// (or holds host state a fork parent passed on): host objects an exec in
/// place could not tear down, so it execs anew.
static GPU: AtomicBool = AtomicBool::new(false);
static OTHER: AtomicBool = AtomicBool::new(false);
static INHERITED: AtomicBool = AtomicBool::new(false);

pub fn used() -> bool {
    gpu_called() || other_called() || INHERITED.load(Ordering::Relaxed)
}

pub fn gpu_called() -> bool {
    GPU.load(Ordering::Relaxed)
}

pub fn other_called() -> bool {
    OTHER.load(Ordering::Relaxed)
}

pub fn mark_inherited() {
    INHERITED.store(true, Ordering::Relaxed);
}

/// Run a host call. Returns a value >= 0 or a negative Linux errno.
pub fn call(module: u64, func: u64, args: u64, len: u64) -> i64 {
    let (Ok(module), Ok(func)) = (u32::try_from(module), u32::try_from(func)) else {
        return -(errno::ENOSYS as i64);
    };
    let Some(Some(m)) = MODULES.get(module as usize) else {
        return -(errno::ENOSYS as i64);
    };
    if func == FN_VERSION {
        return m.version as i64;
    }
    if m.id == module::GPU {
        GPU.store(true, Ordering::Relaxed);
    } else if !matches!(m.id, module::CORE | module::IMAGE | module::CPU)
        // Reading counters retains no host objects. FN_WATCH owns a worker and pipes.
        && (m.id, func) != (module::MEMORY, aim_hostcall::memory::FN_READ)
    {
        OTHER.store(true, Ordering::Relaxed);
    }
    // SAFETY: the module validates the argument block (HostModule::call).
    unsafe { (m.call)(func, args, len) }
}

/// Name of a module, for tracing.
pub fn module_name(module: u64) -> &'static str {
    match MODULES.get(module as usize) {
        Some(Some(m)) => m.name,
        _ => "?",
    }
}

/// Entry from the host-call path of `trampoline.S`, on the host stack.
#[unsafe(no_mangle)]
extern "C" fn linux_abi_hostcall(module: u64, func: u64, args: u64, len: u64) -> i64 {
    // A host call may share or read any fd: the host's offsets are exact.
    if crate::sys::private_offsets_held() {
        crate::sys::release_private_offsets();
    }
    match std::panic::catch_unwind(|| call(module, func, args, len)) {
        Ok(r) => r,
        Err(_) => {
            crate::diag!(
                "[linux-abi] panic in host module {} function {func}; aborting",
                module_name(module)
            );
            std::process::abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_query_checks_its_block_before_reading_paths() {
        let id = module::IMAGE as u64;
        assert_eq!(call(id, 0, 0, 0), 1);
        assert_eq!(call(id, 2, 0, 8), -(errno::ENOSYS as i64));
        assert_eq!(call(id, 1, 0, 7), -(errno::EINVAL as i64));
        assert_eq!(call(id, 1, 0, 8), -(crate::errno::EFAULT as i64));
    }

    #[test]
    fn versions_and_unknown_calls() {
        assert_eq!(call(0, 0, 0, 0), ABI_VERSION as i64);
        assert_eq!(
            call(module::HEALTH as u64, 0, 0, 0),
            aim_hostcall::health::VERSION as i64
        );
        let enosys = -(errno::ENOSYS as i64);
        assert_eq!(call(0, 1, 0, 0), enosys);
        assert_eq!(call(MODULES.len() as u64, 0, 0, 0), enosys);
        // A retired module answers as an unknown one, its version too.
        assert_eq!(call(module::THERMAL as u64, 0, 0, 0), enosys);
        assert_eq!(call(module::THERMAL as u64, 1, 0, 0), enosys);
        assert_eq!(call(1 << 32, 0, 0, 0), enosys);
        assert_eq!(
            call(module::BLUETOOTH as u64, 0, 0, 0),
            aim_hostcall::bluetooth::VERSION as i64
        );
        assert_eq!(
            call(module::CAMERA as u64, 0, 0, 0),
            aim_hostcall::camera::VERSION as i64
        );
        assert_eq!(
            call(module::MEMORY as u64, 0, 0, 0),
            aim_hostcall::memory::VERSION as i64
        );
        assert_eq!(
            call(module::VULKAN as u64, 0, 0, 0),
            aim_hostcall::vulkan::VERSION as i64
        );
    }
}
