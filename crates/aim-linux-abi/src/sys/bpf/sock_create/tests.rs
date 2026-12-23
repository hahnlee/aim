use super::*;
use crate::sys::{cred, fs, net};

fn call(command: u64, a: &[u32]) -> i64 {
    bpf([
        command,
        a.as_ptr() as u64,
        std::mem::size_of_val(a) as u64,
        0,
        0,
        0,
    ])
}
fn load(code: &[u8]) -> i64 {
    load_hook(code, SOCK, 0)
}
fn load_hook(code: &[u8], ty: u32, hook: u32) -> i64 {
    let mut a = [0; 24];
    a[0] = ty;
    a[1] = code.len() as u32 / 8;
    a[2] = code.as_ptr() as u64 as u32;
    a[3] = (code.as_ptr() as u64 >> 32) as u32;
    a[17] = hook;
    call(PROG_LOAD, &a)
}
fn close(fd: i64) {
    assert_eq!(fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
}
fn socket(family: u64, ty: u64) -> i64 {
    net::socket([family, ty, 0, 0, 0, 0])
}
fn setup() -> (std::sync::MutexGuard<'static, ()>, &'static Path, i64) {
    let (guard, dir) = vfs::test_view();
    let root = dir.join("data/cgroup");
    std::fs::create_dir_all(&root).unwrap();
    vfs::add_mount(
        "/sys/fs/cgroup",
        root,
        vfs::Area::Writable,
        "cgroup2",
        "cgroup2",
    )
    .unwrap();
    let fd = fs::openat([
        (-100i64) as u64,
        c"/sys/fs/cgroup".as_ptr() as u64,
        0o200000 | 0o2000000,
        0,
        0,
        0,
    ]);
    assert!(fd >= 0, "open cgroup: {fd}");
    (guard, dir, fd)
}
fn attach_at(target: i64, program: i64, detach: bool) -> i64 {
    call(
        if detach { PROG_DETACH } else { PROG_ATTACH },
        &[target as u32, program as u32, ATTACH, 0],
    )
}
fn constant(value: u8) -> Vec<u8> {
    vec![0xb7, 0, 0, 0, value, 0, 0, 0, 0x95, 0, 0, 0, 0, 0, 0, 0]
}

#[test]
fn boot_mount_table_finds_cgroup_before_attaching_loader_pin() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::boot_mount_table_finds_cgroup_before_attaching_loader_pin",
    ) {
        return;
    }
    let (_view, dir) = vfs::test_view();
    let runtime = vfs::runtime_dir().unwrap();
    let namespace = aim_storage::mount_namespace::Namespace::open(
        runtime,
        &vfs::mount_namespace_id().unwrap(),
    )
    .unwrap();
    let cgroup = dir.join("data/boot-cgroup");
    let bpf_root = dir.join("data/boot-bpf");
    std::fs::create_dir_all(&cgroup).unwrap();
    std::fs::create_dir_all(bpf_root.join("netd_shared")).unwrap();
    // guest-init's Layout publishes three-field path-map entries, not
    // mount(2) events with explicit source/type fields.
    let base = format!(
        "{}\ncgroup2\t/sys/fs/cgroup\t{}\nbpf\t/sys/fs/bpf\t{}\n",
        namespace.read().unwrap().base,
        cgroup.display(),
        bpf_root.display()
    );
    namespace.update_base(&base).unwrap();
    vfs::refresh_fuse_mounts().unwrap();
    let read = |path: &str| {
        let fd = crate::sys::shared_files::opened(
            crate::sys::procfs::open(path, 0, libc::O_RDONLY).unwrap(),
        );
        assert!(fd >= 0, "{path}: {fd}");
        let mut data = vec![0u8; 65536];
        let n = fs::pread64([
            fd as u64,
            data.as_mut_ptr() as u64,
            data.len() as u64,
            0,
            0,
            0,
        ]);
        assert!(n >= 0);
        data.truncate(n as usize);
        close(fd);
        String::from_utf8(data).unwrap()
    };
    let mounts = read("/proc/mounts");
    assert_eq!(mounts, read("/proc/self/mounts"));
    // This is how netd finds its attachment target. A directory that
    // exists but is reported as tmpfs is not a cgroup mount.
    let mount = mounts.lines().find_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        (fields[2] == "cgroup2").then_some(fields[1])
    });
    assert_eq!(mount, Some("/sys/fs/cgroup"), "{mounts}");
    assert!(mounts.contains("bpf /sys/fs/bpf bpf "), "{mounts}");
    let info = read("/proc/self/mountinfo");
    assert!(info.contains(" - cgroup2 none rw\n"), "{info}");
    assert!(info.contains(" - bpf bpf rw\n"), "{info}");
    let mount = CString::new(mount.unwrap()).unwrap();
    let target = fs::openat([
        vfs::LINUX_AT_FDCWD as u64,
        mount.as_ptr() as u64,
        0o200000,
        0,
        0,
        0,
    ]);
    assert!(target >= 0, "open cgroup: {target}");
    let path = c"/sys/fs/bpf/netd_shared/prog_netd_cgroupsock_inet_create";
    let get = [path.as_ptr() as u64, 0u64];
    assert_eq!(
        bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]),
        -(ENOENT as i64)
    );
    let program = load(&constant(0));
    assert!(program >= 0);
    let pin = [path.as_ptr() as u64, program as u64];
    assert_eq!(bpf([OBJ_PIN, pin.as_ptr() as u64, 16, 0, 0, 0]), 0);
    close(program);
    // Loading and pinning precede attachment; neither enables policy.
    close(socket(2, 2));
    let program = bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]);
    assert!(program >= 0, "reopen loader pin: {program}");
    assert_eq!(attach_at(target, program, false), 0);
    // Attached programs can still be pinned and reopened independently.
    let again = c"/sys/fs/bpf/netd_shared/prog_attached";
    let pin = [again.as_ptr() as u64, program as u64];
    assert_eq!(bpf([OBJ_PIN, pin.as_ptr() as u64, 16, 0, 0, 0]), 0);
    let get_again = [again.as_ptr() as u64, 0u64];
    let reopened = bpf([OBJ_GET, get_again.as_ptr() as u64, 16, 0, 0, 0]);
    assert!(reopened >= 0, "reopen attached pin: {reopened}");
    close(reopened);
    close(program);
    assert_eq!(socket(2, 2), -(EPERM as i64));
    assert_eq!(attach_at(target, 0, true), 0);
    close(target);
}

#[test]
fn socket_create_attach_replace_detach_and_family_scope() {
    if let Some(dir) =
        std::env::args().find_map(|a| a.strip_prefix("bpf-shared-root=").map(PathBuf::from))
    {
        vfs::init(&dir.join("root"), Some(&dir.join("run/path-map"))).unwrap();
        assert_eq!(socket(2, 2), -(EPERM as i64));
        return;
    }
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::socket_create_attach_replace_detach_and_family_scope",
    ) {
        return;
    }
    let (_view, _dir, target) = setup();
    let deny = load(&constant(0));
    assert!(deny >= 0);
    // A merely loaded program cannot affect sockets.
    close(socket(2, 2));
    assert_eq!(attach_at(target, deny, false), 0);
    // An exec'd process in the same boot must see this attachment too.
    use std::io::Write;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(_dir.join("run/path-map"))
            .unwrap(),
        "cgroup2\t/sys/fs/cgroup\t{}",
        _dir.join("data/cgroup").display()
    )
    .unwrap();
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                self.0.kill().unwrap();
            }
            self.0.wait().unwrap();
        }
    }
    let mut child = Child(std::process::Command::new(std::env::current_exe().unwrap()).args([
        "--exact", "sys::bpf::sock_create::tests::socket_create_attach_replace_detach_and_family_scope",
        "--skip", "isolated-kernel-instance", "--skip", &format!("bpf-shared-root={}", _dir.display()),
    ]).spawn().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::fs::create_dir(_dir.join("data/cgroup/child")).unwrap();
    let sub = fs::openat([
        (-100i64) as u64,
        c"/sys/fs/cgroup/child".as_ptr() as u64,
        0o200000,
        0,
        0,
        0,
    ]);
    assert!(sub >= 0);
    assert_eq!(attach_at(sub, deny, false), -(EPERM as i64));
    close(deny); // attachment, rather than the loader's FD, owns the program
    let before = fdtab::open_fds().len();
    for domain in [2, 10] {
        for ty in [1, 2, 2 | 0o4000 | 0o2000000] {
            assert_eq!(socket(domain, ty), -(EPERM as i64));
        }
    }
    assert_eq!(fdtab::open_fds().len(), before);
    close(socket(1, 1)); // UNIX sockets do not reach this hook
    assert_eq!(socket(0xffff, 2), -97);
    assert_eq!(socket(2, 5), -93);
    let allow = load(&constant(1));
    assert_eq!(attach_at(target, allow, false), 0);
    assert!(backing(allow as i32).is_some(), "before socket");
    close(socket(2, 2));
    assert!(backing(allow as i32).is_some(), "after socket4");
    close(socket(10, 2));
    assert!(backing(allow as i32).is_some(), "after socket6");
    assert_eq!(attach_at(target, 0, true), 0);
    assert_eq!(attach_at(target, 0, true), -(ENOENT as i64));
    close(socket(2, 2));
    assert_eq!(attach_at(sub, allow, false), 0);
    assert_eq!(attach_at(target, allow, false), -(EPERM as i64));
    std::fs::remove_dir(_dir.join("data/cgroup/child")).unwrap();
    std::fs::create_dir(_dir.join("data/cgroup/child")).unwrap();
    // A new cgroup at the same pathname has no old attachment.
    assert_eq!(attach_at(target, allow, false), 0);
    assert_eq!(attach_at(target, 0, true), 0);
    close(sub);
    close(allow);
    // Non-cgroup target and wrong program FDs must not attach successfully.
    assert_eq!(attach_at(target, target, false), -(EINVAL as i64));
    assert_eq!(attach_at(-1, target, false), -(EBADF as i64));
    close(target);
}

fn image_sections(root: &Path) -> HashMap<String, Vec<u8>> {
    let elf = std::fs::read(root.join("apex/com.android.tethering/etc/bpf/netd_shared/netd.o"))
        .unwrap();
    let word = |at| u64::from_le_bytes(elf[at..at + 8].try_into().unwrap()) as usize;
    let half = |at| u16::from_le_bytes(elf[at..at + 2].try_into().unwrap()) as usize;
    let table = word(40);
    let strings = table + half(62) * 64;
    let names = &elf[word(strings + 24)..][..word(strings + 32)];
    let mut sections = HashMap::new();
    for i in 0..half(60) {
        let section = table + i * 64;
        let name = u32::from_le_bytes(elf[section..section + 4].try_into().unwrap()) as usize;
        let end = names[name..].iter().position(|b| *b == 0).unwrap() + name;
        sections.insert(
            String::from_utf8(names[name..end].to_vec()).unwrap(),
            elf[word(section + 24)..][..word(section + 32)].to_vec(),
        );
    }
    sections
}

fn image_program(root: &Path) -> Vec<u8> {
    image_sections(root)
        .remove("cgroupsock/inet_create")
        .unwrap()
}

fn load_bind(sections: &HashMap<String, Vec<u8>>, map: i64, section: &str, hook: u32) -> i64 {
    let mut code = sections[section].clone();
    let relocations = &sections[&format!(".rel{section}")];
    assert_eq!(relocations.len(), 16);
    let offset = u64::from_le_bytes(relocations[..8].try_into().unwrap()) as usize;
    let info = u64::from_le_bytes(relocations[8..].try_into().unwrap());
    assert_eq!(info as u32, 1);
    let symbol = &sections[".symtab"][(info >> 32) as usize * 24..][..24];
    let name = u32::from_le_bytes(symbol[..4].try_into().unwrap()) as usize;
    assert!(sections[".strtab"][name..].starts_with(b"blocked_ports_map\0"));
    let value = u64::from_le_bytes(symbol[8..16].try_into().unwrap()) as usize;
    let definition: Vec<_> = sections["maps"][value..value + 20]
        .chunks_exact(4)
        .map(|v| u32::from_le_bytes(v.try_into().unwrap()))
        .collect();
    assert_eq!(definition, [ARRAY, 4, 8, 1024, 0]);
    code[offset + 1] |= 0x10;
    code[offset + 4..offset + 8].copy_from_slice(&(map as i32).to_ne_bytes());
    let mut attr = [0u32; 38];
    attr[0] = 18; // BPF_PROG_TYPE_CGROUP_SOCK_ADDR
    attr[1] = code.len() as u32 / 8;
    attr[2] = code.as_ptr() as u64 as u32;
    attr[3] = (code.as_ptr() as u64 >> 32) as u32;
    attr[4] = sections["license"].as_ptr() as u64 as u32;
    attr[5] = (sections["license"].as_ptr() as u64 >> 32) as u32;
    attr[17] = hook;
    let fd = call(PROG_LOAD, &attr);
    assert!(fd >= 0, "load {section}: {fd}");
    fd
}

fn port_policy(map: &Kernel, port: u16, blocked: bool) {
    let raw = port.to_be() as u32;
    assert!(map.update(&(raw >> 6).to_ne_bytes(), |v| {
        let mut bits = u64::from_ne_bytes(v.try_into().unwrap());
        if blocked {
            bits |= 1 << (raw & 63);
        } else {
            bits &= !(1 << (raw & 63));
        }
        v.copy_from_slice(&bits.to_ne_bytes());
    }));
}

fn bind_address(family: u32, port: u16) -> Vec<u8> {
    let mut address = vec![0; if family == 2 { 16 } else { 28 }];
    address[..2].copy_from_slice(&(family as u16).to_ne_bytes());
    address[2..4].copy_from_slice(&port.to_be_bytes());
    if family == 2 {
        address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    } else {
        address[23] = 1;
    }
    address
}

fn bind_socket(fd: i64, address: &[u8]) -> i64 {
    net::bind([
        fd as u64,
        address.as_ptr() as u64,
        address.len() as u64,
        0,
        0,
        0,
    ])
}

#[test]
fn concurrent_cold_binds_do_not_deadlock_fork_snapshot() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::concurrent_cold_binds_do_not_deadlock_fork_snapshot",
    ) {
        return;
    }
    let (_view, _dir, target) = setup();
    let program = load_hook(&constant(0), 18, 8);
    assert!(program >= 0);
    assert_eq!(call(PROG_ATTACH, &[target as u32, program as u32, 8, 0]), 0);
    let sockets: Vec<_> = (0..8).map(|_| socket(2, 2)).collect();
    assert!(sockets.iter().all(|&fd| fd >= 0));
    let start = std::sync::Arc::new(std::sync::Barrier::new(sockets.len() + 1));
    let workers: Vec<_> = sockets
        .iter()
        .map(|&fd| {
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                for _ in 0..128 {
                    // Exercise private program opens, rather than only
                    // the warm interpreter path, while fork saves sockets.
                    *BIND_PROGRAMS.lock().unwrap() = None;
                    assert_eq!(bind_socket(fd, &bind_address(2, 0)), -(EPERM as i64));
                }
            })
        })
        .collect();
    start.wait();
    for _ in 0..128 {
        // The real fork parent holds this admission lock across fd state
        // serialization. A bind must not hold socket state while opening
        // a private program descriptor under the same admission lock.
        let _fds = fdtab::lifecycle();
        let mut writer = crate::sys::fork_state::Writer::default();
        fdtab::fork_save(&mut writer);
    }
    for worker in workers {
        worker.join().unwrap();
    }
    for fd in sockets {
        close(fd);
    }
    assert_eq!(call(PROG_DETACH, &[target as u32, 0, 8, 0]), 0);
    close(program);
    close(target);
}

#[test]
fn image_bind_programs_pin_reopen_attach_and_enforce_live_blocked_ports() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::image_bind_programs_pin_reopen_attach_and_enforce_live_blocked_ports",
    ) {
        return;
    }
    let Some(image) =
        aim_paths::original_image_with("apex/com.android.tethering/etc/bpf/netd_shared/netd.o")
    else {
        return;
    };
    let (_view, dir, target) = setup();
    std::fs::create_dir_all(dir.join("data/bpf/netd_shared")).unwrap();
    vfs::add_mount(
        "/sys/fs/bpf",
        dir.join("data/bpf"),
        vfs::Area::Writable,
        "bpf",
        "bpf",
    )
    .unwrap();
    let sections = image_sections(&image);
    let map = call(MAP_CREATE, &[ARRAY, 4, 8, 1024, 0]);
    assert!(map >= 0);
    let map_path = c"/sys/fs/bpf/netd_shared/map_netd_blocked_ports_map";
    let pin = [map_path.as_ptr() as u64, map as u64];
    assert_eq!(bpf([OBJ_PIN, pin.as_ptr() as u64, 16, 0, 0, 0]), 0);
    for (section, path, hook) in [
        (
            "bind4/inet4_bind",
            c"/sys/fs/bpf/netd_shared/prog_netd_bind4_inet4_bind",
            8,
        ),
        (
            "bind6/inet6_bind",
            c"/sys/fs/bpf/netd_shared/prog_netd_bind6_inet6_bind",
            9,
        ),
    ] {
        let program = load_bind(&sections, map, section, hook);
        let pin = [path.as_ptr() as u64, program as u64];
        assert_eq!(bpf([OBJ_PIN, pin.as_ptr() as u64, 16, 0, 0, 0]), 0);
        close(program);
    }
    close(map);
    assert!(
        MAPPED
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(HashMap::is_empty)
    );
    let before = socket(2, 2); // sockets created before attachment see it too
    for (path, hook) in [
        (c"/sys/fs/bpf/netd_shared/prog_netd_bind4_inet4_bind", 8),
        (c"/sys/fs/bpf/netd_shared/prog_netd_bind6_inet6_bind", 9),
    ] {
        let get = [path.as_ptr() as u64, 8u64 << 32]; // original BpfHandler's BPF_F_RDONLY
        let program = bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]);
        assert!(program >= 0);
        assert_eq!(
            call(
                PROG_ATTACH,
                &[
                    target as u32,
                    program as u32,
                    if hook == 8 { 9 } else { 8 },
                    0
                ]
            ),
            -(EINVAL as i64)
        );
        assert_eq!(
            call(PROG_ATTACH, &[target as u32, program as u32, hook, 0]),
            0
        );
        close(program);
    }
    let get = [map_path.as_ptr() as u64, 0];
    let map = bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]);
    let kernel = Kernel::of(map as i32).unwrap();
    close(map);
    for key in 0u32..1024 {
        assert_eq!(kernel.lookup(&key.to_ne_bytes()), Some(vec![0; 8]));
    }
    // inet bind hooks cannot reject the Unix sockets used by zygote and
    // app startup, even with every bitmap bit set.
    for key in 0u32..1024 {
        assert!(kernel.update(&key.to_ne_bytes(), |value| value.fill(0xff)));
    }
    let unix = socket(1, 1);
    let mut address = 1u16.to_ne_bytes().to_vec();
    address.extend_from_slice(b"\0zygote-bind-scope");
    assert_eq!(bind_socket(unix, &address), 0);
    close(unix);
    for key in 0u32..1024 {
        assert!(kernel.update(&key.to_ne_bytes(), |value| value.fill(0)));
    }
    // Neither descriptors nor pins are the attachment's map ownership.
    std::fs::remove_file(dir.join("data/bpf/netd_shared/map_netd_blocked_ports_map")).unwrap();
    port_policy(&kernel, 0x1234, true);
    assert_eq!(
        bind_socket(before, &bind_address(2, 0x1234)),
        -(EPERM as i64)
    );
    close(before);
    for family in [2, 10] {
        for (ty, protocol) in [(1, 0), (2, 0), (1, 6), (2, 17)] {
            let fd = net::socket([family as u64, ty, protocol, 0, 0, 0]);
            assert!(fd >= 0, "socket {family}/{ty}/{protocol}: {fd}");
            // Warm cache still reads policy on each bind. Denial leaves
            // the socket unbound; ephemeral binds bypass blocked port 0.
            for _ in 0..3 {
                assert_eq!(
                    bind_socket(fd, &bind_address(family, 0x1234)),
                    -(EPERM as i64)
                );
            }
            port_policy(&kernel, 0, true);
            assert_eq!(bind_socket(fd, &bind_address(family, 0)), 0);
            assert_eq!(
                bind_socket(fd, &bind_address(family, 0x1234)),
                -(EPERM as i64)
            );
            close(fd);
        }
    }
    // The actual code recognizes these protocols; unknown protocols pass.
    let groups = create().unwrap();
    let address = bind_address(2, 0x1234);
    let key = ((0x1234u16.to_be() as u32) >> 6).to_ne_bytes();
    let saved = kernel.lookup(&key);
    let start = std::time::Instant::now();
    for _ in 0..2048 {
        assert_eq!(bind(&groups, 2, 17, 2, &address), Err(EPERM));
    }
    eprintln!("warm bind BPF hook: {:?}/call", start.elapsed() / 2048);
    assert_eq!(
        kernel.lookup(&key),
        saved,
        "bind bytecode does not write its map"
    );
    for family in [2, 10] {
        for protocol in [6, 17, 33, 132, 136, 262] {
            assert_eq!(
                bind(&groups, family, protocol, 2, &bind_address(family, 0x1234)),
                Err(EPERM)
            );
        }
        for protocol in [0, 1, 58, 255, 263] {
            assert_eq!(
                bind(&groups, family, protocol, 2, &bind_address(family, 0x1234)),
                Ok(())
            );
        }
    }
    // Reserve an actual UDP port to verify byte order and error ordering.
    let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = reserved.local_addr().unwrap().port();
    port_policy(&kernel, port, true);
    let fd = socket(2, 2);
    assert_eq!(bind_socket(fd, &bind_address(2, port)), -(EPERM as i64));
    port_policy(&kernel, port, false);
    assert_eq!(bind_socket(fd, &bind_address(2, port)), -98);
    if port != port.swap_bytes() {
        port_policy(&kernel, port.swap_bytes(), true);
        assert_eq!(bind_socket(fd, &bind_address(2, port)), -98);
    }
    drop(reserved);
    assert_eq!(bind_socket(fd, &bind_address(2, port)), 0);
    close(fd);
    let fd = socket(2, 2);
    let mut wrong = bind_address(2, 0x1234);
    wrong[..2].copy_from_slice(&10u16.to_ne_bytes());
    assert_eq!(bind_socket(fd, &wrong), -(EPERM as i64)); // hook precedes family checks
    assert_eq!(bind_socket(fd, &wrong[..4]), -(EINVAL as i64));
    assert_eq!(net::bind([fd as u64, 1, 16, 0, 0, 0]), -(EFAULT as i64));
    close(fd);
    // IPv4 detach leaves IPv6 active, and cached IPv4 policy disappears.
    assert_eq!(call(PROG_DETACH, &[target as u32, 0, 8, 0]), 0);
    assert_eq!(bind(&groups, 2, 17, 2, &bind_address(2, 0x1234)), Ok(()));
    assert_eq!(
        bind(&groups, 10, 17, 2, &bind_address(10, 0x1234)),
        Err(EPERM)
    );
    assert_eq!(call(PROG_DETACH, &[target as u32, 0, 9, 0]), 0);
    close(target);
}

#[test]
fn image_bind_keeps_socket_cgroup_on_migration_fork_and_receipt_adoption() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::image_bind_keeps_socket_cgroup_on_migration_fork_and_receipt_adoption",
    ) {
        return;
    }
    let Some(image) =
        aim_paths::original_image_with("apex/com.android.tethering/etc/bpf/netd_shared/netd.o")
    else {
        return;
    };
    let (_view, dir, target) = setup();
    let child = c"/sys/fs/cgroup/child";
    aim_storage::cgroup_v2::populate(&dir.join("data/cgroup"), true).unwrap();
    assert_eq!(
        crate::sys::fsops::mkdirat([(-100i64) as u64, child.as_ptr() as u64, 0o755, 0, 0, 0]),
        0
    );
    let sub = fs::openat([(-100i64) as u64, child.as_ptr() as u64, 0o200000, 0, 0, 0]);
    assert!(sub >= 0);
    let migrate = |path: &std::ffi::CStr| {
        let fd = fs::openat([(-100i64) as u64, path.as_ptr() as u64, 1, 0, 0, 0]);
        assert!(fd >= 0, "open cgroup.procs: {fd}");
        assert_eq!(fs::write([fd as u64, c"0".as_ptr() as u64, 1, 0, 0, 0]), 1);
        close(fd);
    };
    migrate(c"/sys/fs/cgroup/child/cgroup.procs");
    let original_groups = create().unwrap();
    let original = socket(2, 2);
    assert!(original >= 0);
    let sections = image_sections(&image);
    let map = call(MAP_CREATE, &[ARRAY, 4, 8, 1024, 0]);
    let kernel = Kernel::of(map as i32).unwrap();
    port_policy(&kernel, 0x1234, true);
    let program = load_bind(&sections, map, "bind4/inet4_bind", 8);
    assert_eq!(call(PROG_ATTACH, &[sub as u32, program as u32, 8, 0]), 0);
    assert_eq!(
        call(PROG_ATTACH, &[target as u32, program as u32, 8, 0]),
        -(EPERM as i64)
    );
    let address = bind_address(2, 0x1234);
    assert_eq!(bind_socket(original, &address), -(EPERM as i64));
    migrate(c"/sys/fs/cgroup/cgroup.procs");
    assert_eq!(bind_socket(original, &address), -(EPERM as i64));
    let fresh = socket(2, 2);
    assert_eq!(bind_socket(fresh, &bind_address(2, 0)), 0);
    close(fresh);
    // Fork/exec's serialized socket state retains the creating cgroup.
    let Some(fdtab::Kind::Sock(socket)) = fdtab::get(original as i32) else {
        panic!();
    };
    let mut writer = crate::sys::fork_state::Writer::default();
    net::save_sock(&socket, &mut writer);
    let bytes = writer.into_bytes();
    let restored = net::load_sock(&mut crate::sys::fork_state::Reader::new(&bytes));
    let alias = fs::dup([original as u64, 0, 0, 0, 0, 0]);
    fdtab::insert(alias as i32, fdtab::Kind::Sock(restored));
    assert_eq!(bind_socket(alias, &address), -(EPERM as i64));
    close(alias);
    // A transported open description is adopted through its allocation
    // receipt, as socket_scm::adopt does after resolving SCM_RIGHTS.
    let export = net::export_socket_pinned(fdtab::pin_guest(original as i32).unwrap()).unwrap();
    let adopted = unsafe { libc::dup(export.backing_fd) };
    assert!(adopted >= 0);
    net::adopt(adopted);
    net::install_socket_receipt(adopted, export.receipt).unwrap();
    fdtab::publish_guest(adopted).unwrap();
    assert_eq!(bind_socket(adopted as i64, &address), -(EPERM as i64));
    close(adopted as i64);
    drop(export);
    // Replacing the program changes a warm cache immediately; its new
    // map identity must not be confused with the old live blocked map.
    let empty = call(MAP_CREATE, &[ARRAY, 4, 8, 1024, 0]);
    let allow = load_bind(&sections, empty, "bind4/inet4_bind", 8);
    assert_eq!(call(PROG_ATTACH, &[sub as u32, allow as u32, 8, 0]), 0);
    assert_eq!(bind_socket(original, &bind_address(2, 0)), 0);
    assert_eq!(call(PROG_ATTACH, &[sub as u32, program as u32, 8, 0]), 0);
    assert_eq!(bind(&original_groups, 2, 17, 2, &address), Err(EPERM));
    assert_eq!(bind_socket(original, &address), -(EPERM as i64));
    assert_eq!(
        call(PROG_DETACH, &[sub as u32, allow as u32, 8, 0]),
        -(ENOENT as i64)
    );
    assert_eq!(call(PROG_DETACH, &[sub as u32, program as u32, 8, 0]), 0);
    assert_eq!(call(PROG_DETACH, &[sub as u32, 0, 8, 0]), -(ENOENT as i64));
    close(original);
    close(program);
    close(allow);
    close(map);
    close(empty);
    close(sub);
    close(target);
    assert!(dir.join("data/cgroup/child").is_dir());
}

#[test]
fn netbpfload_image_pin_attaches_with_uncached_permission_map() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::netbpfload_image_pin_attaches_with_uncached_permission_map",
    ) {
        return;
    }
    let Some(image) =
        aim_paths::original_image_with("apex/com.android.tethering/etc/bpf/netd_shared/netd.o")
    else {
        return;
    };
    let (_view, dir, target) = setup();
    std::fs::create_dir_all(dir.join("data/bpf/netd_shared")).unwrap();
    vfs::add_mount(
        "/sys/fs/bpf",
        dir.join("data/bpf"),
        vfs::Area::Writable,
        "bpf",
        "bpf",
    )
    .unwrap();
    let sections = image_sections(&image);
    let mut code = sections["cgroupsock/inet_create"].clone();
    // NetBpfLoad::applyRelo resolves the ELF relocation's map symbol,
    // creates its real definition and writes BPF_PSEUDO_MAP_FD + fd.
    let rel = &sections[".relcgroupsock/inet_create"];
    assert_eq!(rel.len(), 16);
    let offset = u64::from_le_bytes(rel[..8].try_into().unwrap()) as usize;
    let info = u64::from_le_bytes(rel[8..].try_into().unwrap());
    assert_eq!(info as u32, 1); // R_BPF_64_64
    let sym = &sections[".symtab"][(info >> 32) as usize * 24..][..24];
    let name = u32::from_le_bytes(sym[..4].try_into().unwrap()) as usize;
    assert!(sections[".strtab"][name..].starts_with(b"uid_permission_map\0"));
    let value = u64::from_le_bytes(sym[8..16].try_into().unwrap()) as usize;
    let def = &sections["maps"][value..];
    // The image's loader passes sizeof(bpf_attr)=152 (also visible at
    // its BPF_PROG_LOAD syscall site), with all unused fields zero.
    let mut attr = [0u32; 38];
    for (word, bytes) in attr[..5].iter_mut().zip(def.chunks_exact(4)) {
        *word = u32::from_le_bytes(bytes.try_into().unwrap());
    }
    assert_eq!(&attr[..5], &[HASH, 4, 1, 4000, 0]);
    for (word, bytes) in attr[7..11]
        .iter_mut()
        .zip(b"uid_permission_\0".chunks_exact(4))
    {
        *word = u32::from_ne_bytes(bytes.try_into().unwrap());
    }
    let map = call(MAP_CREATE, &attr);
    assert!(map >= 0, "BPF_MAP_CREATE: {map}");
    // Do not map/lookup/update it in this process before attachment:
    // the loader and netd have separate in-process mapping caches.
    let map_path = c"/sys/fs/bpf/netd_shared/map_netd_uid_permission_map";
    let ptr = |p: *const u8| [p as u64 as u32, (p as u64 >> 32) as u32];
    attr.fill(0);
    attr[..2].copy_from_slice(&ptr(map_path.as_ptr().cast()));
    attr[2] = map as u32;
    assert_eq!(call(OBJ_PIN, &attr), 0);
    assert_eq!(code[offset], 0x18);
    code[offset + 1] = (code[offset + 1] & 15) | 0x10;
    code[offset + 4..offset + 8].copy_from_slice(&(map as i32).to_ne_bytes());
    let license = &sections["license"];
    let mut log = vec![0u8; 1 << 20];
    attr.fill(0);
    attr[0] = SOCK;
    attr[1] = code.len() as u32 / 8;
    attr[2..4].copy_from_slice(&ptr(code.as_ptr()));
    attr[4..6].copy_from_slice(&ptr(license.as_ptr()));
    attr[6] = 1;
    attr[7] = log.len() as u32;
    attr[8..10].copy_from_slice(&ptr(log.as_mut_ptr()));
    attr[10] = (6 << 24) | (12 << 16); // NetBpfLoad's kernelVersion()
    let name = b"cgroupsock_inet\0";
    for (word, bytes) in attr[12..16].iter_mut().zip(name.chunks_exact(4)) {
        *word = u32::from_ne_bytes(bytes.try_into().unwrap());
    }
    // NetBpfLoad's cgroupsock/ entry leaves expected_attach_type=0.
    assert_eq!(attr[17], 0);
    let program = call(PROG_LOAD, &attr);
    assert!(program >= 0, "NetBpfLoad BPF_PROG_LOAD: {program}");
    let path = c"/sys/fs/bpf/netd_shared/prog_netd_cgroupsock_inet_create";
    attr.fill(0);
    attr[..2].copy_from_slice(&ptr(path.as_ptr().cast()));
    attr[2] = program as u32;
    assert_eq!(call(OBJ_PIN, &attr), 0);
    close(program);
    close(map);
    let get = [path.as_ptr() as u64, 0u64];
    let program = bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]);
    assert!(program >= 0, "netd BPF_OBJ_GET: {program}");
    let held = fdtab::pin_guest(target as i32).unwrap();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::fstat(held.descriptor().as_raw_fd(), &mut stat) },
        0
    );
    assert_eq!(stat.st_mode & libc::S_IFMT, libc::S_IFDIR);
    drop(held);
    assert!(
        MAPPED
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(HashMap::is_empty)
    );
    assert_eq!(attach_at(target, program, false), 0, "netd BPF_PROG_ATTACH");
    close(program);
    // Original BpfHandler uses BPF_F_RDONLY and a full attr union;
    // compact zero-extended attrs used by replacement netd are valid too.
    attr.fill(0);
    attr[..2].copy_from_slice(&ptr(path.as_ptr().cast()));
    attr[3] = 8; // BPF_F_RDONLY
    let program = call(OBJ_GET, &attr);
    assert!(program >= 0, "BpfHandler BPF_OBJ_GET: {program}");
    attr.fill(0);
    attr[..4].copy_from_slice(&[target as u32, program as u32, ATTACH, 0]);
    assert_eq!(call(PROG_ATTACH, &attr), 0, "BpfHandler BPF_PROG_ATTACH");
    close(program);
    // Attachment owns the program/map, and the actual image code sees
    // both an empty map and subsequent policy writes.
    close(socket(2, 2));
    let get = [map_path.as_ptr() as u64, 0u64];
    let map = bpf([OBJ_GET, get.as_ptr() as u64, 16, 0, 0, 0]);
    assert!(map >= 0);
    let uid = cred::current().uid[0] % 100000;
    let kernel = Kernel::of(map as i32).unwrap();
    assert!(kernel.update(&uid.to_ne_bytes(), |v| v[0] = 0));
    assert_eq!(socket(2, 2), -(EPERM as i64));
    assert!(kernel.update(&uid.to_ne_bytes(), |v| v[0] = 4));
    close(socket(10, 1));
    assert_eq!(attach_at(target, 0, true), 0);
    close(map);
    close(target);
}

#[test]
fn loaded_image_permissions_use_real_uid_live_map_and_retained_map_identity() {
    if fdtab::isolated_kernel_test(
        "sys::bpf::sock_create::tests::loaded_image_permissions_use_real_uid_live_map_and_retained_map_identity",
    ) {
        return;
    }
    let Some(image) =
        aim_paths::original_image_with("apex/com.android.tethering/etc/bpf/netd_shared/netd.o")
    else {
        return;
    };
    let (_view, _dir, target) = setup();
    std::fs::create_dir_all(_dir.join("data/bpf")).unwrap();
    vfs::add_mount(
        "/sys/fs/bpf",
        _dir.join("data/bpf"),
        vfs::Area::Writable,
        "bpf",
        "bpf",
    )
    .unwrap();
    let map = call(MAP_CREATE, &[HASH, 4, 1, 16, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(map >= 0);
    let kernel = Kernel::of(map as i32).unwrap();
    let name = CString::new("/sys/fs/bpf/map-pin").unwrap();
    let pin = [name.as_ptr() as u64, map as u64, 0];
    assert_eq!(bpf([OBJ_PIN, pin.as_ptr() as u64, 24, 0, 0, 0]), 0);
    close(map);
    let get = [name.as_ptr() as u64, 0, 0];
    let map = bpf([OBJ_GET, get.as_ptr() as u64, 24, 0, 0, 0]);
    assert!(map >= 0);
    let mut code = image_program(&image);
    let mut references = 0;
    for i in code.chunks_exact_mut(8) {
        if i[0] == 0x18 {
            i[1] |= 0x10; // Linux loader's BPF_PSEUDO_MAP_FD relocation
            i[4..8].copy_from_slice(&(map as i32).to_ne_bytes());
            references += 1;
        }
    }
    assert_eq!(references, 1);
    let program = load(&code);
    assert!(program >= 0, "load: {program}");
    assert_eq!(attach_at(target, program, false), 0);
    close(program);
    close(map);
    std::fs::remove_file(_dir.join("data/bpf/map-pin")).unwrap();
    // Another map, irrespective of any FD reuse, cannot replace this map.
    let unrelated = call(MAP_CREATE, &[HASH, 4, 1, 16, 0, 0, 0, 0, 0, 0, 0, 0]);
    Kernel::of(unrelated as i32)
        .unwrap()
        .update(&10123u32.to_ne_bytes(), |v| v[0] = 4);
    let mut identity = cred::current();
    for uid in [10123, 110123] {
        identity.uid = [uid, 0, 0, 0]; // real UID differs from effective/fs UID
        cred::init(identity.clone(), None);
        if uid == 10123 {
            close(socket(2, 2));
        } // missing entry defaults to INTERNET
        assert!(kernel.update(&10123u32.to_ne_bytes(), |v| v[0] = 0));
        for permission in [0, 1, 2, 3, 8, 0xff & !4] {
            assert!(kernel.update(&10123u32.to_ne_bytes(), |v| v[0] = permission));
            assert_eq!(socket(2, 2), -(EPERM as i64));
            assert_eq!(socket(10, 1), -(EPERM as i64));
        }
        assert!(kernel.update(&10123u32.to_ne_bytes(), |v| v[0] = 4));
        let existing = socket(2, 2);
        assert!(existing >= 0);
        assert!(kernel.update(&10123u32.to_ne_bytes(), |v| v[0] = 0));
        // Creation policy does not retroactively revoke an open socket.
        let address = [2u8, 0, 0, 0, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            net::bind([existing as u64, address.as_ptr() as u64, 16, 0, 0, 0]),
            0
        );
        close(existing);
    }
    // The executed program is read-only: no other UID permission appears.
    assert_eq!(kernel.lookup(&0u32.to_ne_bytes()), None);
    assert_eq!(attach_at(target, 0, true), 0);
    close(socket(2, 2));
    close(unrelated);
    close(target);
}
