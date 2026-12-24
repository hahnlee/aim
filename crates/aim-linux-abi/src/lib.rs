//! In-process Linux arm64 syscall layer for running original Android ELF
//! programs on Darwin (ADR 0012).
//!
//! - [`loader`] maps a program (and its PT_INTERP) as Linux `binfmt_elf` does.
//! - [`xlate`] translates an original ELF file ahead of time (a pure
//!   function); [`cache`] stores translated files keyed by the original's
//!   sha256 and the translator version; [`xrt`] substitutes them when the
//!   guest opens an original, so text pages are file-backed and shared.
//! - [`patch`] rewrites code with no cache entry (run-time generated code,
//!   untranslated files) before it becomes executable.
//! - [`context`] and `trampoline.S` carry guest register state across the
//!   boundary; [`sys`] implements the syscalls with Linux semantics.

pub mod a64;
pub mod cache;
pub mod context;
pub mod diag;
pub mod elf;
pub mod errno;
pub mod hostcall;
pub mod hwcap;
pub mod loader;
pub mod patch;
pub mod sys;
pub mod vdso;
pub mod vfs;
pub mod xlate;
pub mod xrt;
pub mod zip;

use std::ffi::CString;
use std::path::{Path, PathBuf};

pub struct RunOptions<'a> {
    pub root: &'a Path,
    /// `--path-map`: the guest filesystem view over `root`.
    pub path_map: Option<&'a Path>,
    /// Guest path of the program.
    pub program: &'a str,
    /// argv, including argv[0].
    pub argv: Vec<Vec<u8>>,
    pub envp: Vec<Vec<u8>>,
    /// AT_EXECFN: the filename the guest passed to execve; None: `program`.
    pub execfn: Option<Vec<u8>>,
    pub trace: bool,
    /// Translation cache directory; None: every file is rewritten at load
    /// time.
    pub cache: Option<PathBuf>,
    /// Bootstrap name of the binder host (`aim-binderd`); None: the
    /// binder device nodes do not exist.
    pub binder: Option<String>,
    pub identity: sys::cred::Identity,
    /// The process table directory (`by-pid`) the process belongs to;
    /// None: a new, private one (`sys/pidns.rs`).
    pub by_pid: Option<PathBuf>,
    /// Deliberate external entry into the authenticated init current namespace.
    pub mount_namespace_from_init: bool,
    /// Authenticated native POSIX controller locator supplied by the launcher.
    pub posix_control: Option<PathBuf>,
    /// State carried over the guest's last exec.
    pub state: sys::ExecState,
    /// The options describing this runtime (root, cache, tracing, ...),
    /// repeated when the guest execs another program.
    pub runtime_args: Vec<CString>,
    /// Explicit descriptors handed to the guest by the launcher or guest exec.
    pub guest_fds: Vec<i32>,
    pub socket_receipts: Vec<(i32, aim_storage::socket_inode::Receipt)>,
}

/// The environment a freshly started Android process sees from init.
pub fn default_android_env() -> Vec<String> {
    [
        "PATH=/product/bin:/apex/com.android.runtime/bin:/apex/com.android.art/bin:/system_ext/bin:/system/bin:/system/xbin:/odm/bin:/vendor/bin:/vendor/xbin",
        "ANDROID_ROOT=/system",
        "ANDROID_DATA=/data",
        "ANDROID_STORAGE=/storage",
        "ANDROID_ART_ROOT=/apex/com.android.art",
        "ANDROID_I18N_ROOT=/apex/com.android.i18n",
        "ANDROID_TZDATA_ROOT=/apex/com.android.tzdata",
        "ANDROID_ASSETS=/system/app",
        "HOME=/",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn trace_image(name: &str, i: &loader::Image) {
    let s = &i.stats;
    crate::diag!(
        "[linux-abi] {name} loaded at bias {:#x} from {}; load-time rewrites: {} svc, {} mrs/{} msr tpidr_el0, {} scs, {} ctr_el0 ({} brk fallbacks)",
        i.bias,
        i.source,
        s.svc,
        s.mrs_tp,
        s.msr_tp,
        s.scs,
        s.ctr,
        s.brk_fallback
    );
}

const SIGSEGV: i32 = 11;

/// `linux-run --fork-child`: become the child of a guest fork in the
/// process that spawned this one (`sys::fork`). Only the runtime options
/// of `opts` are used; the process state comes from the parent. Returns
/// only on failure.
pub fn run_fork_child(opts: RunOptions) -> String {
    if let Err(error) = sys::fdtab::install_storage_registrar() {
        return error;
    }
    if let Err(error) = vfs::inherit_fork_namespace(opts.path_map) {
        return error;
    }
    if let Err(e) = vfs::init(opts.root, opts.path_map) {
        return e;
    }
    if let Err(error) = start_verity_runtime() {
        return error;
    }
    sys::initialize_umask();
    sys::init_heap_window();
    sys::set_trace(opts.trace);
    xrt::init(Some(vfs::root()), opts.cache.clone());
    if let Some(name) = &opts.binder
        && let Err(e) = sys::init_binder(name)
    {
        return e;
    }
    sys::posix_locks::set_fork_locator(opts.posix_control);
    sys::init_exec(opts.runtime_args);
    sys::become_fork_child()
}

/// Load `program` under `root` and run it on the current thread. Returns
/// only on a load error; the guest ends the process with exit_group.
pub fn run(mut opts: RunOptions) -> String {
    let _namespace_entry = if opts.mount_namespace_from_init {
        match vfs::enter_init_namespace(opts.path_map, opts.by_pid.as_deref()) {
            Ok(owner) => Some(owner),
            Err(error) => return error,
        }
    } else {
        None
    };
    if let Some(owner) = &_namespace_entry {
        opts.by_pid
            .get_or_insert_with(|| owner.runtime().join("identity/by-pid"));
        if opts.posix_control.is_none() {
            let locator = owner.runtime().join("posix-control-owner");
            match std::fs::symlink_metadata(&locator) {
                Ok(_) => {
                    use std::os::unix::ffi::OsStrExt;
                    let path = match CString::new(locator.as_os_str().as_bytes()) {
                        Ok(path) => path,
                        Err(error) => return error.to_string(),
                    };
                    opts.runtime_args
                        .extend([CString::new("--posix-control").unwrap(), path]);
                    opts.posix_control = Some(locator);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return format!("external POSIX owner locator: {error}"),
            }
        }
    }
    let inherited = opts.guest_fds.clone();
    if let Err(error) = sys::fdtab::install_storage_registrar() {
        return error;
    }
    if let Err(e) = vfs::init(opts.root, opts.path_map) {
        return e;
    }
    if let Err(error) = start_verity_runtime() {
        return error;
    }
    sys::initialize_umask();
    sys::init_heap_window();
    if let Err(error) = sys::fdtab::bootstrap(inherited, &opts.socket_receipts) {
        return format!(
            "inherited descriptor publication: pid={} program={} {error}",
            std::process::id(),
            opts.program
        );
    }
    sys::init_fds();
    sys::set_trace(opts.trace);
    xrt::init(Some(vfs::root()), opts.cache.clone());
    if let Some(name) = &opts.binder
        && let Err(e) = sys::init_binder(name)
    {
        return e;
    }
    let by_pid = match opts.by_pid.map_or_else(sys::new_pid_namespace, Ok) {
        Ok(d) => d,
        Err(e) => return format!("pid namespace: {e}"),
    };
    // The guest never returns here: a return is a load error, which ends
    // the process as the guest's exit would, its private table with it.
    struct LeaveOnError;
    impl Drop for LeaveOnError {
        fn drop(&mut self) {
            sys::leave_pid_namespace();
        }
    }
    let _leave = LeaveOnError;
    // Started from outside the namespace, not by a member's execve.
    if opts.execfn.is_none() {
        sys::enter_pid_namespace(&by_pid);
    }
    sys::cred::init(opts.identity, Some(by_pid));
    // Sockets of the host's own come without an inode.
    if opts.execfn.is_none()
        && let Err(error) = sys::allocate_inherited_sockets()
    {
        return format!("inherited sockets: errno {error}");
    }
    if let Err(error) = sys::initialize_task_ids() {
        return format!("task namespace: {error}");
    }
    // A member's execve that relaunched this process.
    if opts.execfn.is_some() {
        sys::reset_exec_cgroups();
    }
    sys::start_ptrace_agent();
    sys::init_exec(opts.runtime_args);
    context::init_thread();
    if let Err(error) = sys::refresh_cgroup_policy() {
        return format!("cgroup scheduling: errno {error}");
    }
    diag::install_signal_handlers();
    if let Err(error) = opts.state.apply() {
        return error;
    }
    if let Err(error) = vfs::publish_process_namespace() {
        return format!("process mount namespace: errno {error}");
    }
    sys::posix_locks::set_fork_locator(opts.posix_control.clone());
    let posix_admission = if opts.mount_namespace_from_init {
        sys::posix_locks::start_external(opts.posix_control.as_deref())
    } else {
        sys::posix_locks::start(opts.posix_control.as_deref())
    };
    if let Err(error) = posix_admission {
        return format!("POSIX lock process admission: errno {error}");
    }
    let resolved = match vfs::resolve(vfs::LINUX_AT_FDCWD, opts.program.as_bytes(), true) {
        Ok(r) => r,
        Err(e) => return format!("{}: cannot resolve (errno {e})", opts.program),
    };
    // A script started directly, as init execs otapreopt_slot, runs its
    // interpreter as binfmt_script would.
    let mut argv: Vec<std::ffi::CString> = opts
        .argv
        .iter()
        .map(|a| std::ffi::CString::new(a.clone()).unwrap_or_default())
        .collect();
    if argv.is_empty() {
        argv.push(std::ffi::CString::default());
    }
    let (resolved, argv) = match sys::interpret_script(resolved, opts.program.as_bytes(), argv) {
        Ok(r) => r,
        Err(e) => return format!("{}: cannot execute (errno {})", opts.program, -e),
    };
    let argv: Vec<Vec<u8>> = argv.into_iter().map(|a| a.into_bytes()).collect();
    let execfn = opts.execfn.as_deref().unwrap_or(opts.program.as_bytes());
    match load_program(&resolved, &argv, &opts.envp, execfn) {
        Ok((entry, sp)) => {
            let guest = context::prepare_guest(entry, sp);
            if let Err(error) = opts.state.commit_cloexec() {
                crate::diag!("[linux-abi] exec descriptor receipt: {error}");
                sys::die_process(SIGSEGV)
            }
            context::enter_prepared_guest(guest)
        }
        Err(e) => {
            opts.state.discard_cloexec();
            e
        }
    }
}

/// Load `program` (an ELF file; `#!` scripts are interpreted already) and
/// its interpreter, and build the initial stack as Linux's `binfmt_elf`
/// does. Returns the entry point and the initial stack pointer.
pub fn load_program(
    program: &vfs::Resolved,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    execfn: &[u8],
) -> Result<(u64, u64), String> {
    let image = loader::load_elf(&program.host, &program.guest)?;
    sys::set_exe(
        program.guest.clone(),
        program.host.to_string_lossy().into_owned(),
    );
    let (entry, interp_base) = match &image.interp {
        Some(interp) => {
            let r = vfs::resolve(vfs::LINUX_AT_FDCWD, interp.as_bytes(), true)
                .map_err(|e| format!("interpreter {interp}: cannot resolve (errno {e})"))?;
            let i = loader::load_elf(&r.host, &r.guest)?;
            sys::account_image(&i.loads, i.bias, false);
            if sys::tracing() {
                trace_image(&r.guest, &i);
            }
            (i.entry, i.bias)
        }
        None => (image.entry, 0),
    };
    if sys::tracing() {
        trace_image(&program.guest, &image);
    }
    sys::account_image(&image.loads, image.bias, true);
    sys::init_brk(image.end);
    sys::name_program(execfn);
    let sp = loader::build_stack(&loader::StackInputs {
        argv,
        envp,
        execfn,
        program: &image,
        interp_base,
    })?;
    Ok((entry, sp))
}

static VERITY_RUNTIME: std::sync::Mutex<Option<sys::verity_control::Runtime>> =
    std::sync::Mutex::new(None);
/// Boot-scoped configuration survives native fork. Only the authenticated
/// channel, worker and membership in VERITY_RUNTIME are process-local.
static VERITY_CONFIG: std::sync::OnceLock<(
    aim_storage::verity_control::OwnerConfig,
    std::sync::Arc<aim_storage::fsverity::Store>,
)> = std::sync::OnceLock::new();
/// This process's verity coordinator client, registering it now if it has
/// not been: only a process that maps or enables a file that can have
/// verity takes part, as on Linux only those touch verity state.
pub(crate) fn verity_client() -> Option<std::sync::Arc<aim_storage::verity_control::Client>> {
    let mut current = VERITY_RUNTIME.lock().unwrap();
    if current.is_none()
        && VERITY_DEFERRED.load(std::sync::atomic::Ordering::Relaxed)
        && !vfs::data_pending()
    {
        if let Err(error) = load_verity_runtime() {
            diag!("verity coordinator: {error}");
            unsafe { libc::_exit(127) }
        }
    }
    if current.is_none()
        && let Some((config, store)) = VERITY_CONFIG.get()
    {
        match sys::verity_control::Runtime::start_with_store(
            &config.endpoint,
            config.process,
            std::time::Duration::from_secs(5),
            store.clone(),
        ) {
            Ok(runtime) => *current = Some(runtime),
            // Without registration this process cannot honour verity.
            Err(error) => {
                diag!("verity process registration: {error}");
                unsafe { libc::_exit(127) }
            }
        }
    }
    current.as_ref().map(|runtime| runtime.client.clone())
}
/// The client if this process has registered.
pub(crate) fn started_verity_client() -> Option<std::sync::Arc<aim_storage::verity_control::Client>>
{
    VERITY_RUNTIME
        .lock()
        .unwrap()
        .as_ref()
        .map(|runtime| runtime.client.clone())
}
static VERITY_DEFERRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn start_verity_runtime() -> Result<(), String> {
    let current = VERITY_RUNTIME.lock().unwrap();
    if current.is_some() {
        return Err("verity process registration already initialized".into());
    }
    if vfs::data_pending() {
        VERITY_DEFERRED.store(true, std::sync::atomic::Ordering::Relaxed);
        return Ok(());
    }
    load_verity_runtime()
}

fn load_verity_runtime() -> Result<(), String> {
    VERITY_DEFERRED.store(false, std::sync::atomic::Ordering::Relaxed);
    let Some(runtime) = vfs::runtime_dir() else {
        return Ok(());
    };
    let config =
        match aim_storage::verity_control::OwnerConfig::read(&runtime.join("verity-control-owner"))
        {
            Ok(config) => config,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("verity coordinator owner: {error}")),
        };
    let store = sys::regular_file::configured_store()
        .map_err(|error| format!("verity proof store: errno {error}"))?
        .ok_or("verity coordinator has no configured proof store")?;
    VERITY_CONFIG
        .set((config, store))
        .map_err(|_| "verity coordinator already configured".into())
}
