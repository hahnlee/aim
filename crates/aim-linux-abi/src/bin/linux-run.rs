//! `linux-run [OPTIONS] PROGRAM [ARGS...]`
//!
//! Runs an original Android arm64 ELF program in this process on the Linux
//! syscall layer. PROGRAM is a guest path, resolved under `--root`.
//!
//! `--cache` is the translation cache directory (default
//! `~/Library/Caches/aim/translated`, filled by `linux-translate`).
//! Files without an entry are rewritten at load time.
//!
//! `--path-map` is the guest filesystem view (its `root` and `rw` entries;
//! docs/guest-init-contract.md, section 2). `--binder` names the binder host
//! (`aim-binderd --service NAME`) that backs `/dev/binder`,
//! `/dev/hwbinder` and `/dev/vndbinder`. `--gpu` is the directory of the
//! host GPU libraries (ANGLE's `libEGL.dylib` and `libGLESv2.dylib`) behind
//! the guest GLES driver (docs/gles-driver.md), `--vulkan` the directory of
//! MoltenVK's `libMoltenVK.dylib` behind the guest Vulkan driver
//! (docs/vulkan-driver.md). `--display` is the socket
//! of the display server (`aim-display`) behind the composer HAL
//! (docs/composer.md); its input devices are the guest's `/dev/input`
//! (docs/input.md).
//!
//! The options after `--identity` describe the process as aim-guest-init
//! starts it (`docs/guest-init-contract.md`), or as a guest `execve`
//! re-executes `linux-run` with the state Linux keeps across exec.

use std::ffi::{CStr, CString, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use aim_linux_abi::sys::{ExecState, cred::Identity};

const USAGE: &str = "usage: linux-run [OPTIONS] PROGRAM [ARGS...]

  --root DIR             guest root directory (default /)
  --path-map FILE        guest filesystem view over the root
  --runtime DIR          the kernel state directory of a run without a path
                         map, shared by its processes (made when absent)
  --mount-namespace-from-init  explicitly enter the running init current namespace
  --cache DIR            translation cache directory (default ~/Library/Caches/aim/translated)
  --no-cache             rewrite every file at load time
  --binder NAME          binder host serving the binder device nodes
  --gpu DIR              host GPU libraries (ANGLE) for the GLES driver
  --vulkan DIR           host Vulkan library (MoltenVK) for the Vulkan driver
  --display SOCKET       display server (aim-display) for the composer
                         and input (/dev/input)
  --trace                log every syscall
  --stdio-null           the guest's stdin, stdout and stderr are /dev/null
                         (as init gives services); the layer's own messages
                         still go to the original stderr
  --guest-fds LIST        explicit inherited guest descriptors, comma separated
  --posix-control FILE    authenticated POSIX lock controller locator
  --diag-fd FD           the layer's messages go to FD (kept across exec)
  --identity FILE        the process's credentials (identity file); its
                         by-pid directory is FILE's directory + /by-pid
  --identity-text TEXT   the same, inline
  --seclabel LABEL       the process's SELinux context (overrides the
                         identity's seclabel)
  --by-pid DIR           the by-pid process table directory
  --inherit-env          the guest environment is linux-run's own
  --cwd DIR              guest working directory
  --sigmask HEX          blocked signals (bit n-1 = Linux signal n)
  --sigign HEX           ignored signals
  --personality HEX      personality(2) value
  --mounts TEXT          the process's own mounts (bind, tmpfs), one per line
  --itimers TEXT         armed interval timers, as which:interval:remaining
                         (ns), comma-separated
  --exec EXECFN          PROGRAM is followed by the full argv (argv[0]
                         included) and EXECFN is AT_EXECFN, as after execve

  linux-run --sweep-memfds reclaim unused host memfd backing files

  linux-run --fuse-broker PATH (internal) the FUSE kernel connection owner

  linux-run --pidns-watch PID SECONDS MICROSECONDS [TABLE]
                         (internal) watch a private pid namespace's init,
                         or the init of the existing namespace of TABLE

  linux-run --audio-io   (internal) the audio host module's CoreAudio
                         process, started by the module itself
  linux-run [RUNTIME OPTIONS] --fork-child FDS
                         (internal) the child of a guest fork, spawned by
                         the parent, which hands it its memory and state;
                         FDS are the parent's kqueue fd numbers";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn hex(v: OsString) -> u64 {
    u64::from_str_radix(&v.to_string_lossy(), 16).unwrap_or_else(|_| usage())
}

fn cstring(s: impl Into<Vec<u8>>) -> CString {
    CString::new(s).unwrap_or_else(|_| usage())
}

/// linux-run's own environment, verbatim and in order.
fn host_environment() -> Vec<Vec<u8>> {
    unsafe extern "C" {
        fn _NSGetEnviron() -> *const *const *const libc::c_char;
    }
    let mut out = Vec::new();
    // SAFETY: the process environment, a NULL-terminated array of C strings.
    unsafe {
        let mut p = *_NSGetEnviron();
        while !(*p).is_null() {
            out.push(CStr::from_ptr(*p).to_bytes().to_vec());
            p = p.add(1);
        }
    }
    out
}

#[cfg(feature = "native-fork")]
fn renderer_proxy(dir: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::read_link(dir.join("libGLESv2.dylib")).is_ok_and(|p| p == Path::new("libEGL.dylib"))
        && dir.join("libEGL.dylib").is_file()
        && dir
            .join("gpu.sock")
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
}

fn main() {
    // Before any runtime initialization or threads, own the macOS privacy request.
    let responsibility = aim_process::responsible_pid().and_then(|pid| {
        if pid != std::process::id() as libc::pid_t {
            let program = std::env::current_exe()?;
            return Err(aim_process::exec(program.as_os_str(), std::env::args_os()));
        }
        Ok(())
    });
    if let Err(error) = responsibility {
        eprintln!("linux-run: cannot establish macOS process responsibility: {error}");
        std::process::exit(1);
    }
    // What the process was exec'd with: as Linux's execve, the program
    // inherits every descriptor not closed on exec.
    let inherited_fds = aim_linux_abi::sys::open_fds();
    let internal_args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if internal_args
        .first()
        .is_some_and(|arg| arg == "--pidns-watch")
    {
        if !(4..=5).contains(&internal_args.len()) {
            usage();
        }
        let init = aim_storage::process_namespace::ProcessIdentity {
            host_pid: internal_args[1]
                .to_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage()),
            start_seconds: internal_args[2]
                .to_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage()),
            start_microseconds: internal_args[3]
                .to_str()
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| usage()),
        };
        aim_storage::inherited::close_above_stdio();
        let watched = match internal_args.get(4) {
            Some(table) => aim_linux_abi::sys::watch_pid_namespace_init(Path::new(table), init),
            None => aim_linux_abi::sys::watch_pid_namespace(init),
        };
        if let Err(error) = watched {
            eprintln!("linux-run: pid namespace watcher: {error}");
            std::process::exit(1);
        }
        return;
    }
    if internal_args
        .first()
        .is_some_and(|arg| arg == "--fuse-broker")
    {
        if internal_args.len() != 2 {
            usage();
        }
        // The guest process that spawned it passes nothing but the path.
        aim_storage::inherited::close_above_stdio();
        if let Err(error) =
            aim_linux_abi::sys::fuse::serve_broker(&PathBuf::from(&internal_args[1]))
        {
            eprintln!("linux-run: FUSE broker: {error}");
            std::process::exit(1);
        }
        return;
    }
    if std::env::args_os().skip(1).collect::<Vec<_>>() == ["--sweep-memfds"] {
        println!(
            "reclaimed {} unused memfd backing files",
            aim_linux_abi::sys::sweep_unused_memfds()
        );
        return;
    }
    let mut args = std::env::args_os().skip(1);
    #[cfg(feature = "native-fork")]
    let mut native_study = false;
    #[cfg(feature = "native-fork")]
    let mut native_boot = false;
    #[cfg(feature = "native-fork")]
    let mut spawn_only = false;
    let mut root = PathBuf::from("/");
    // Unset: the default, looked up (and migrated) only when used.
    let mut cache = None;
    let mut trace = false;
    let mut binder = None;
    let mut gpu: Option<PathBuf> = None;
    let mut vulkan: Option<PathBuf> = None;
    let mut display: Option<PathBuf> = None;
    let mut path_map: Option<PathBuf> = None;
    let mut mount_namespace_from_init = false;
    let mut seclabel = None;
    let mut identity = Identity::default();
    let mut by_pid = None;
    let mut inherit_env = false;
    let mut state = ExecState::default();
    let mut execfn = None;
    let mut runtime_args = Vec::new();
    let mut diag_fd = None;
    let mut posix_control = None;
    let mut socket_receipts = Vec::new();
    let mut guest_fds = inherited_fds;
    let mut explicit_guest_fds = false;
    let program = loop {
        let Some(a) = args.next() else { usage() };
        if a == "--fork-child" {
            // The child of a guest fork (`sys::fork`), after the runtime
            // options; the value lists the fds to hold for it.
            let kqueues = args.next().unwrap_or_else(|| usage());
            if let Err(error) = aim_linux_abi::sys::reserve_fork_fds(&kqueues.to_string_lossy()) {
                eprintln!("linux-run: fork descriptor reservation: errno {error}");
                std::process::exit(127);
            }
            break None;
        }
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.to_str().unwrap_or("") {
            // The audio host module's CoreAudio process (docs/audio.md).
            "--audio-io" => aim_host_audio::io::main(),
            #[cfg(feature = "native-fork")]
            "--native-fork-study" => native_study = true,
            #[cfg(feature = "native-fork")]
            "--native-fork-boot-study" => native_boot = true,
            #[cfg(feature = "native-fork")]
            "--spawn-only" => spawn_only = true,
            "--root" => root = PathBuf::from(value()),
            "--cache" => cache = Some(Some(PathBuf::from(value()))),
            "--no-cache" => cache = Some(None),
            "--socket-receipts" => {
                socket_receipts =
                    aim_linux_abi::sys::parse_socket_receipts(&value().to_string_lossy())
                        .unwrap_or_else(|error| {
                            eprintln!("linux-run: invalid socket receipt: errno {error}");
                            std::process::exit(2)
                        })
            }
            "--regular-fds" => state.regular_fds = value().to_string_lossy().into_owned(),
            "--fasync" => state.fasync = value().to_string_lossy().into_owned(),
            "--exec-close-receipt" => {
                let fd = value()
                    .to_string_lossy()
                    .parse::<i32>()
                    .unwrap_or_else(|_| usage());
                if fd < 0 {
                    usage();
                }
                state.close_receipt = Some(fd);
            }
            "--guest-fds" => {
                explicit_guest_fds = true;
                guest_fds = aim_linux_abi::sys::parse_guest_fds(&value().to_string_lossy())
                    .unwrap_or_else(|error| {
                        eprintln!("linux-run: invalid guest descriptor inventory: errno {error}");
                        std::process::exit(2)
                    });
            }
            "--path-map" => path_map = Some(PathBuf::from(value())),
            "--runtime" => aim_linux_abi::vfs::use_runtime(PathBuf::from(value())),
            "--mount-namespace-from-init" => mount_namespace_from_init = true,
            "--posix-control" => posix_control = Some(PathBuf::from(value())),
            "--binder" => binder = Some(value().to_string_lossy().into_owned()),
            "--gpu" => gpu = Some(PathBuf::from(value())),
            "--vulkan" => vulkan = Some(PathBuf::from(value())),
            "--display" => display = Some(PathBuf::from(value())),
            "--seclabel" => seclabel = Some(value().to_string_lossy().into_owned()),
            "--trace" => trace = true,
            "--stdio-null" => match aim_linux_abi::diag::stdio_null() {
                Ok(fd) => diag_fd = Some(fd),
                Err(e) => {
                    aim_linux_abi::diag!("linux-run: --stdio-null: {e}");
                    std::process::exit(127);
                }
            },
            "--diag-fd" => {
                let fd = value()
                    .to_string_lossy()
                    .parse()
                    .unwrap_or_else(|_| usage());
                aim_linux_abi::diag::keep_log_fd(fd);
                diag_fd = Some(fd);
            }
            "--identity" => {
                let file = PathBuf::from(value());
                let text = std::fs::read_to_string(&file).unwrap_or_else(|e| {
                    aim_linux_abi::diag!("linux-run: --identity {}: {e}", file.display());
                    std::process::exit(127);
                });
                identity = Identity::parse(&text).unwrap_or_else(|e| {
                    aim_linux_abi::diag!("linux-run: --identity {}: {e}", file.display());
                    std::process::exit(127);
                });
                by_pid = file.parent().map(|d| d.join("by-pid"));
            }
            "--identity-text" => {
                identity = Identity::parse(&value().to_string_lossy()).unwrap_or_else(|e| {
                    aim_linux_abi::diag!("linux-run: --identity-text: {e}");
                    std::process::exit(127);
                })
            }
            "--by-pid" => by_pid = Some(PathBuf::from(value())),
            "--inherit-env" => inherit_env = true,
            "--cwd" => state.cwd = Some(value().to_string_lossy().into_owned()),
            "--sigmask" => state.sigmask = hex(value()),
            "--sigign" => state.sigign = hex(value()),
            "--personality" => state.personality = hex(value()) as u32,
            "--mounts" => state.mounts = value().to_string_lossy().into_owned(),
            "--itimers" => state.itimers = value().to_string_lossy().into_owned(),
            "--exec" => execfn = Some(value().into_vec()),
            "--help" | "-h" => {
                println!("{USAGE}");
                #[cfg(feature = "native-fork")]
                {
                    println!(
                        "  --native-fork-study    experimental fork for stand-alone guest tests"
                    );
                    println!(
                        "  --spawn-only           disable automatic native fork with the GPU daemon"
                    );
                }
                std::process::exit(0);
            }
            _ => break Some(a),
        }
    };
    #[cfg(feature = "native-fork")]
    {
        let compatible =
            path_map.is_some() && binder.is_some() && gpu.as_deref().is_some_and(renderer_proxy);
        if native_boot && !compatible || spawn_only && (native_boot || native_study) {
            eprintln!("linux-run: incompatible fork mode or missing GPU proxy");
            std::process::exit(2);
        }
        if spawn_only {
            runtime_args.push(cstring("--spawn-only"));
        } else if compatible {
            aim_linux_abi::sys::enable_native_fork();
        }
    }
    #[cfg(feature = "native-fork")]
    if native_study {
        if root.canonicalize().map_or(true, |p| p == Path::new("/"))
            || path_map.is_some()
            || binder.is_some()
            || by_pid.is_some()
            || gpu.is_some()
            || vulkan.is_some()
            || display.is_some()
            || posix_control.is_some()
        {
            eprintln!("linux-run: native fork study requires an isolated standalone root");
            std::process::exit(2);
        }
        aim_linux_abi::sys::enable_native_fork();
    }
    let cache = cache.unwrap_or_else(aim_linux_abi::cache::Cache::default_dir);
    runtime_args.extend([cstring("--root"), cstring(root.as_os_str().as_bytes())]);
    if let Some(path) = &posix_control {
        runtime_args.extend([
            cstring("--posix-control"),
            cstring(path.as_os_str().as_bytes()),
        ]);
    }
    match &cache {
        Some(c) => runtime_args.extend([cstring("--cache"), cstring(c.as_os_str().as_bytes())]),
        None => runtime_args.push(cstring("--no-cache")),
    }
    if let Some(p) = &path_map {
        runtime_args.extend([cstring("--path-map"), cstring(p.as_os_str().as_bytes())]);
    }
    if let Some(b) = &binder {
        runtime_args.extend([cstring("--binder"), cstring(b.as_bytes())]);
    }
    if let Some(g) = &gpu {
        aim_host_gpu::set_library_dir(g);
        runtime_args.extend([cstring("--gpu"), cstring(g.as_os_str().as_bytes())]);
    }
    if let Some(v) = &vulkan {
        aim_host_vulkan::set_library_dir(v);
        runtime_args.extend([cstring("--vulkan"), cstring(v.as_os_str().as_bytes())]);
    }
    aim_host_audio::set_log_fd(aim_linux_abi::diag::log_fd());
    aim_host_camera::set_log_fd(aim_linux_abi::diag::log_fd());
    if let Some(d) = &display {
        aim_host_display::set_server(d);
        aim_linux_abi::vfs::set_input_dir(&aim_host_display::input::device_dir(d));
        runtime_args.extend([cstring("--display"), cstring(d.as_os_str().as_bytes())]);
    }
    if trace {
        runtime_args.push(cstring("--trace"));
    }
    if let Some(fd) = diag_fd {
        runtime_args.extend([cstring("--diag-fd"), cstring(fd.to_string())]);
    }
    if !explicit_guest_fds {
        guest_fds
            .retain(|fd| Some(*fd) != diag_fd && unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0);
    }
    if let Some(label) = seclabel {
        identity.seclabel = label;
    }
    let Some(program) = program else {
        let err = aim_linux_abi::run_fork_child(aim_linux_abi::RunOptions {
            root: &root,
            path_map: path_map.as_deref(),
            program: "",
            argv: Vec::new(),
            envp: Vec::new(),
            execfn: None,
            trace,
            cache,
            binder,
            identity,
            by_pid,
            mount_namespace_from_init,
            state,
            runtime_args,
            guest_fds,
            socket_receipts,
            posix_control,
        });
        aim_linux_abi::diag!("linux-run: {err}");
        std::process::exit(127);
    };
    let program = program.to_string_lossy().into_owned();
    let mut argv: Vec<Vec<u8>> = args.map(OsString::into_vec).collect();
    if execfn.is_none() {
        argv.insert(0, program.clone().into_bytes());
    }
    let envp = if inherit_env {
        host_environment()
    } else {
        aim_linux_abi::default_android_env()
            .into_iter()
            .map(String::into_bytes)
            .collect()
    };
    let err = aim_linux_abi::run(aim_linux_abi::RunOptions {
        root: &root,
        path_map: path_map.as_deref(),
        program: &program,
        argv,
        envp,
        execfn,
        trace,
        cache,
        binder,
        identity,
        by_pid,
        mount_namespace_from_init,
        state,
        runtime_args,
        guest_fds,
        socket_receipts,
        posix_control,
    });
    aim_linux_abi::diag!("linux-run: {err}");
    std::process::exit(127);
}
