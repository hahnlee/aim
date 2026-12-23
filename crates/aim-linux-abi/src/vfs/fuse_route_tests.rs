use super::fuse_mounts::{PRIVATE_MOUNTS, PROPAGATION_RULES, fuse_table_lines};
use super::mount_changes::install_mount;
use super::namespace::{NAMESPACE_VIEW, NamespaceView, refresh_namespace};
use super::setup::parse_map;
use super::*;
fn mount_test_syscall(number: u64, args: [u64; 6]) -> i64 {
    let mut context: crate::context::GuestContext = unsafe { std::mem::zeroed() };
    context.x[8] = number;
    context.x[..6].copy_from_slice(&args);
    crate::sys::dispatch(&mut context);
    context.x[0] as i64
}
fn assert_namespace_mounts(
    owner: &aim_storage::mount_namespace::Namespace,
    expected: &[(&str, bool)],
) {
    load_own_mounts(&format!("namespace-owner\t{}\n", owner.id())).unwrap();
    refresh_fuse_mounts().unwrap();
    let path = CString::new("/proc/self/mountinfo").unwrap();
    let fd = mount_test_syscall(
        56,
        [LINUX_AT_FDCWD as u64, path.as_ptr() as u64, 0, 0, 0, 0],
    );
    assert!(fd >= 0, "mountinfo open: {fd}");
    let mut bytes = vec![0; 65536];
    let n = mount_test_syscall(
        63,
        [
            fd as u64,
            bytes.as_mut_ptr() as u64,
            bytes.len() as u64,
            0,
            0,
            0,
        ],
    );
    assert!(n > 0, "mountinfo read: {n}");
    assert_eq!(mount_test_syscall(57, [fd as u64, 0, 0, 0, 0, 0]), 0);
    let text = std::str::from_utf8(&bytes[..n as usize]).unwrap();
    let state = owner.read().unwrap();
    for (path, present) in expected {
        let ids: Vec<_> = state
            .mounts
            .iter()
            .filter(|mount| mount.guest == *path)
            .map(|mount| mount.id)
            .collect();
        assert_eq!(!ids.is_empty(), *present, "{} record {path}", owner.id());
        let listed: Vec<_> = text
            .lines()
            .filter_map(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                (fields[4] == *path).then(|| fields[0].parse::<u64>().unwrap())
            })
            .collect();
        assert_eq!(listed, ids, "{} mountinfo {path}", owner.id());
        assert_eq!(is_mountpoint(path), *present, "{} route {path}", owner.id());
    }
}

fn pre_reboot_tmp_cleanup(detach: bool) {
    let (_guard, root) = test_view();
    const TMP: &str = "/mnt/pre_reboot_dexopt/mount_tmp";
    const ALIAS: &str = "/mnt/pre_reboot_dexopt/chroot/foo";
    const CHILD: &str = "/mnt/pre_reboot_dexopt/mount_tmp/child";
    let owner =
        aim_storage::mount_namespace::Namespace::open(runtime_dir().unwrap(), "dexopt-source")
            .unwrap();
    let host = root.join("dexopt-source");
    std::fs::create_dir_all(&host).unwrap();
    owner
        .initialize(&format!(
            "root\t/\t{}\nrw\t/foo\t{}\npropagation\t/\tshared\n",
            crate::vfs::root().display(),
            host.display()
        ))
        .unwrap();
    let slave = owner.clone_to("dexopt-slave").unwrap();
    slave.append("propagation-flags\t/\t540672").unwrap(); // MS_SLAVE | MS_REC
    let private = owner.clone_to("dexopt-private").unwrap();
    private.append("propagation-flags\t/\t278528").unwrap(); // MS_PRIVATE | MS_REC
    load_own_mounts(&format!("namespace-owner\t{}\n", owner.id())).unwrap();
    // ART android-16.0.0_r1 dexopt_chroot_setup.cc, BindMount steps 1–4:
    // bind /foo to mount_tmp, make it slave, bind it to chroot, unmount tmp.
    bind_mount_recursive("/foo", TMP, host.clone(), Area::Writable, false).unwrap();
    let retained = owner.clone_to("dexopt-private-snapshot").unwrap();
    retained.append("propagation-flags\t/\t278528").unwrap();
    set_mount_propagation(TMP, 1 << 19).unwrap();
    bind_mount_recursive(TMP, ALIAS, host.clone(), Area::Writable, false).unwrap();
    if detach {
        add_mount(CHILD, host.clone(), Area::Writable, "tmpfs", "tmpfs").unwrap();
    }
    assert_namespace_mounts(&slave, &[(TMP, true), (ALIAS, true)]);
    assert_namespace_mounts(&private, &[(TMP, false), (ALIAS, false)]);
    assert_namespace_mounts(&retained, &[(TMP, true), (ALIAS, false)]);
    assert_namespace_mounts(&owner, &[(TMP, true), (ALIAS, true)]);
    let target = CString::new(TMP).unwrap();
    let args = [target.as_ptr() as u64, 8, 0, 0, 0, 0]; // UMOUNT_NOFOLLOW
    let result = mount_test_syscall(39, args);
    if detach {
        assert_eq!(result, -(errno::EBUSY as i64));
        assert_eq!(mount_test_syscall(39, [args[0], 8 | 2, 0, 0, 0, 0]), 0);
    } else {
        assert_eq!(result, 0);
    }
    assert!(
        !owner
            .read()
            .unwrap()
            .mounts
            .iter()
            .any(|mount| { mount.guest == TMP || detach && below(TMP, &mount.guest).is_some() })
    );
    assert_namespace_mounts(
        &owner,
        &[(TMP, false), (CHILD, false), (ALIAS, true), ("/foo", true)],
    );
    assert_namespace_mounts(
        &slave,
        &[(TMP, false), (CHILD, false), (ALIAS, true), ("/foo", true)],
    );
    assert_namespace_mounts(&private, &[(TMP, false), (ALIAS, false), ("/foo", true)]);
    assert_namespace_mounts(&retained, &[(TMP, true), (ALIAS, false), ("/foo", true)]);
    assert!(
        !fuse_table_lines()
            .unwrap()
            .iter()
            .any(|line| line.split('\t').next() == Some(TMP))
    );
}

#[test]
fn pre_reboot_tmp_unmount_reaches_slave_but_not_private_namespace() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::pre_reboot_tmp_unmount_reaches_slave_but_not_private_namespace",
    ) {
        return;
    }
    pre_reboot_tmp_cleanup(false);
}

#[test]
fn pre_reboot_tmp_detach_drops_subtree_and_reaches_slave_namespace() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::pre_reboot_tmp_detach_drops_subtree_and_reaches_slave_namespace",
    ) {
        return;
    }
    pre_reboot_tmp_cleanup(true);
}

#[test]
fn pre_reboot_private_root_bind_detach_does_not_propagate_to_slave() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::pre_reboot_private_root_bind_detach_does_not_propagate_to_slave",
    ) {
        return;
    }
    let (_guard, _) = test_view();
    const TMP: &str = "/mnt/pre_reboot_dexopt/mount_tmp";
    let owner = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .owner
        .clone();
    bind_mount_recursive("/", TMP, crate::vfs::root().into(), Area::Image, false).unwrap();
    let slave = owner.clone_to("private-parent-slave").unwrap();
    slave.append("propagation-flags\t/\t540672").unwrap();
    assert_namespace_mounts(&slave, &[(TMP, true)]);
    assert_namespace_mounts(&owner, &[(TMP, true)]);
    set_mount_propagation("/", (1 << 18) | 0x4000).unwrap();
    let target = CString::new(TMP).unwrap();
    assert_eq!(
        mount_test_syscall(39, [target.as_ptr() as u64, 8 | 2, 0, 0, 0, 0]),
        0
    );
    assert_namespace_mounts(&owner, &[(TMP, false)]);
    assert_namespace_mounts(&slave, &[(TMP, true)]);
}

fn actual_fuse_publication(
    guest: &str,
    host: &Path,
    source: &str,
    route: Option<&FuseRoute>,
) -> Result<(), Errno> {
    match route {
        Some(route) => install_mount(
            guest,
            host.into(),
            Area::Writable,
            source,
            "fuse",
            Some(route.clone()),
            None,
        ),
        None => remove_mount(guest).map(|_| ()),
    }
}
fn actual_plain_publication(
    guest: &str,
    host: &Path,
    area: Area,
    source: &str,
    fstype: &str,
    bind: Option<&str>,
) -> Result<(), Errno> {
    install_mount(
        guest,
        host.into(),
        area,
        source,
        fstype,
        None,
        bind.map(str::to_owned),
    )
}

#[test]
fn init_path_map_alias_receives_late_mount_and_exec_import_does_not_duplicate_shared_entries() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::init_path_map_alias_receives_late_mount_and_exec_import_does_not_duplicate_shared_entries",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let old_private = PRIVATE_MOUNTS.swap(false, Ordering::AcqRel);
    let old_rules = std::mem::take(&mut *PROPAGATION_RULES.lock().unwrap());
    let parent = root.join("init-map-parent");
    let lower = root.join("init-map-lower");
    for path in [&parent, &lower] {
        std::fs::create_dir_all(path).unwrap();
    }
    let text = format!(
        "root\t/\t{}\nrw\t/storage/aim-init-alias\t{}\nbind-source\t/storage/aim-init-alias\t/mnt/aim-init-user\npropagation\t/storage/aim-init-alias\tslave\n",
        root.display(),
        parent.display()
    );
    let entries = parse_map(&text, None).unwrap().mounts;
    assert_eq!(
        entries[0].bind_source.as_deref(),
        Some("/mnt/aim-init-user")
    );
    add_mount(
        "/mnt/aim-init-user",
        parent.clone(),
        Area::Writable,
        "parent",
        "bind",
    )
    .unwrap();
    let owner = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .owner
        .clone();
    let prior = owner.read().unwrap();
    owner
        .update_base(&format!(
            "{}{}",
            prior.base,
            text.lines()
                .filter(|line| !line.starts_with("root\t"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
        .unwrap();
    refresh_namespace().unwrap();
    actual_plain_publication(
        "/mnt/aim-init-user/emulated",
        &lower,
        Area::Writable,
        "lower",
        "bind",
        None,
    )
    .unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        lookup("/storage/aim-init-alias/emulated/0").0,
        lower.join("0")
    );
    let inherited = own_mounts_text();
    load_own_mounts(&inherited).unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        vfs()
            .mounts
            .read()
            .iter()
            .filter(|mount| mount.guest == "/mnt/aim-init-user/emulated" && mount.shared_fuse)
            .count(),
        1
    );
    assert_eq!(
        lookup("/storage/aim-init-alias/emulated/0").0,
        lower.join("0")
    );
    // An imported projection must remain an inherited event, not turn
    // into an explicit child mount hiding the next parent event.
    let retargeted = root.join("init-map-retargeted");
    std::fs::create_dir_all(&retargeted).unwrap();
    actual_plain_publication(
        "/mnt/aim-init-user/emulated",
        &retargeted,
        Area::Writable,
        "retargeted",
        "bind",
        None,
    )
    .unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        lookup("/storage/aim-init-alias/emulated/0").0,
        retargeted.join("0")
    );
    assert_eq!(
        vfs()
            .mounts
            .read()
            .iter()
            .filter(
                |mount| mount.guest == "/storage/aim-init-alias/emulated" && mount.projected_fuse
            )
            .count(),
        1
    );
    actual_fuse_publication("/mnt/aim-init-user/emulated", &lower, "", None).unwrap();
    refresh_fuse_mounts().unwrap();
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
}
#[test]
fn late_plain_pass_through_bind_propagates_actual_lower_into_slave_alias() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::late_plain_pass_through_bind_propagates_actual_lower_into_slave_alias",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let old_private = PRIVATE_MOUNTS.swap(false, Ordering::AcqRel);
    let old_rules = std::mem::take(&mut *PROPAGATION_RULES.lock().unwrap());
    let parent = root.join("plain-parent");
    let lower = root.join("plain-lower");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(lower.join("0/Android/data")).unwrap();
    add_mount(
        "/mnt/aim-pass",
        parent.clone(),
        Area::Writable,
        "parent",
        "bind",
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-pass",
        "/storage/aim-pass-slave",
        parent.clone(),
        Area::Writable,
        true,
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-pass",
        "/storage/aim-pass-private",
        parent.clone(),
        Area::Writable,
        true,
    )
    .unwrap();
    set_mount_propagation("/storage/aim-pass-slave", (1 << 19) | 0x4000).unwrap();
    set_mount_propagation("/storage/aim-pass-private", (1 << 18) | 0x4000).unwrap();
    actual_plain_publication(
        "/mnt/aim-pass/emulated",
        &lower,
        Area::Writable,
        "/data/media",
        "bind",
        Some("/data/media"),
    )
    .unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        lookup("/storage/aim-pass-slave/emulated/0/Android/data").0,
        lower.join("0/Android/data")
    );
    assert!(fuse_route("/storage/aim-pass-slave/emulated/0/Android/data").is_none());
    assert_ne!(
        lookup("/storage/aim-pass-private/emulated/0/Android/data").0,
        lower.join("0/Android/data")
    );
    actual_fuse_publication("/mnt/aim-pass/emulated", &lower, "", None).unwrap();
    refresh_fuse_mounts().unwrap();
    assert_ne!(
        lookup("/storage/aim-pass-slave/emulated/0/Android/data").0,
        lower.join("0/Android/data")
    );
    for path in [
        "/storage/aim-pass-private",
        "/storage/aim-pass-slave",
        "/mnt/aim-pass",
    ] {
        assert!(remove_mount(path).unwrap());
    }
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
}
#[test]
fn early_parent_alias_projects_late_fuse_event_into_slave_but_not_private_view() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::early_parent_alias_projects_late_fuse_event_into_slave_but_not_private_view",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let old_private = PRIVATE_MOUNTS.swap(false, Ordering::AcqRel);
    let old_rules = std::mem::take(&mut *PROPAGATION_RULES.lock().unwrap());
    let parent = root.join("late-source");
    std::fs::create_dir_all(&parent).unwrap();
    add_mount(
        "/mnt/aim-late-user",
        parent.clone(),
        Area::Writable,
        "user",
        "bind",
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-late-user",
        "/mnt/aim-late-installer",
        parent.clone(),
        Area::Writable,
        true,
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-late-installer",
        "/storage/aim-late-slave",
        parent.clone(),
        Area::Writable,
        true,
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-late-installer",
        "/storage/aim-late-private",
        parent.clone(),
        Area::Writable,
        true,
    )
    .unwrap();
    set_mount_propagation("/storage/aim-late-slave", (1 << 19) | 0x4000).unwrap();
    set_mount_propagation("/storage/aim-late-private", (1 << 18) | 0x4000).unwrap();
    let route = FuseRoute {
        session: root.join("late-session.sock"),
        relative: String::new(),
        uid: 0,
        gid: 0,
        allow_other: true,
        default_permissions: false,
        read_only: false,
    };
    actual_fuse_publication("/mnt/aim-late-user/emulated", &parent, "fuse", Some(&route)).unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(
        fuse_route("/storage/aim-late-slave/emulated/0/Pictures")
            .unwrap()
            .relative,
        "0/Pictures"
    );
    assert!(fuse_route("/storage/aim-late-private/emulated/0/Pictures").is_none());
    assert!(own_mounts_text().contains("bind-source\t/mnt/aim-late-installer\t/mnt/aim-late-user"));
    actual_fuse_publication("/mnt/aim-late-user/emulated", &parent, "", None).unwrap();
    refresh_fuse_mounts().unwrap();
    assert!(fuse_route("/storage/aim-late-slave/emulated/0/Pictures").is_none());
    for path in [
        "/storage/aim-late-private",
        "/storage/aim-late-slave",
        "/mnt/aim-late-installer",
        "/mnt/aim-late-user",
    ] {
        assert!(remove_mount(path).unwrap());
    }
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
}
#[test]
fn recursive_bind_clones_fuse_and_android_submounts_nonrecursive_excludes_them() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::recursive_bind_clones_fuse_and_android_submounts_nonrecursive_excludes_them",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let parent = root.join("recursive-source");
    let anchor = root.join("recursive-fuse-anchor");
    let android = root.join("recursive-android");
    for path in [&parent, &anchor, &android] {
        std::fs::create_dir_all(path).unwrap();
    }
    let options =
        crate::sys::fuse_mount::parse(b"fd=17,rootmode=40000,user_id=0,group_id=0,allow_other,")
            .unwrap();
    add_mount(
        "/mnt/aim-rec-source",
        parent.clone(),
        Area::Writable,
        "source",
        "bind",
    )
    .unwrap();
    let session = root.join("recursive-session.sock");
    add_fuse_mount(
        "/mnt/aim-rec-source/emulated",
        session.clone(),
        anchor,
        "fuse",
        &options,
        false,
    )
    .unwrap();
    add_mount(
        "/mnt/aim-rec-source/emulated/0/Android/data",
        android.clone(),
        Area::Writable,
        "android-data",
        "bind",
    )
    .unwrap();
    bind_mount_recursive(
        "/mnt/aim-rec-source",
        "/mnt/aim-nonrec",
        parent.clone(),
        Area::Writable,
        false,
    )
    .unwrap();
    assert!(fuse_route("/mnt/aim-nonrec/emulated/0/Documents").is_none());
    assert_ne!(
        lookup("/mnt/aim-nonrec/emulated/0/Android/data/pkg").0,
        android.join("pkg")
    );
    bind_mount_recursive(
        "/mnt/aim-rec-source",
        "/mnt/aim-rec-target",
        parent,
        Area::Writable,
        true,
    )
    .unwrap();
    let route = fuse_route("/mnt/aim-rec-target/emulated/0/Documents").unwrap();
    assert_eq!(route.session, session);
    assert_eq!(route.relative, "0/Documents");
    assert!(route.allow_other);
    assert_eq!(
        lookup("/mnt/aim-rec-target/emulated/0/Android/data/pkg").0,
        android.join("pkg")
    );
    assert!(fuse_route("/mnt/aim-rec-target/emulated/0/Android/data/pkg").is_none());
    for path in [
        "/mnt/aim-rec-target/emulated/0/Android/data",
        "/mnt/aim-rec-target/emulated",
        "/mnt/aim-rec-target",
        "/mnt/aim-nonrec",
        "/mnt/aim-rec-source/emulated/0/Android/data",
        "/mnt/aim-rec-source/emulated",
        "/mnt/aim-rec-source",
    ] {
        assert!(remove_mount(path).unwrap());
    }
}
#[test]
fn fresh_namespace_replays_flags_with_authenticated_shared_fuse_route() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::fresh_namespace_replays_flags_with_authenticated_shared_fuse_route",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let source = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .owner
        .clone();
    let receiving = source.clone_to("fresh-receiving").unwrap();
    receiving.append("propagation-flags\t/\t1048576").unwrap();
    let lower = root.join("fresh-fuse-lower");
    std::fs::create_dir_all(&lower).unwrap();
    let route = FuseRoute {
        session: root.join("real-route-session.sock"),
        relative: "actual/subtree".into(),
        uid: 1000,
        gid: 1000,
        allow_other: true,
        default_permissions: true,
        read_only: false,
    };
    actual_fuse_publication("/mnt/fresh-replay", &lower, "fuse", Some(&route)).unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
        page: receiving.generation().unwrap(),
        owner: receiving.clone(),
        generation: 0,
        records: Default::default(),
    });
    refresh_namespace().unwrap();
    let imported = fuse_route("/mnt/fresh-replay/file").unwrap();
    assert_eq!(imported.session, route.session);
    assert_eq!(imported.relative, "actual/subtree/file");
    assert_eq!(imported.uid, 1000);
    assert!(imported.default_permissions);
    assert!(
        !fuse_table_lines()
            .unwrap()
            .iter()
            .any(|line| line.contains("fresh-receiving")),
        "receiver must not republish source provenance"
    );
    let table = fuse_table().unwrap();
    let valid = std::fs::read(&table).unwrap();
    let before = NAMESPACE_VIEW.lock().unwrap().as_ref().unwrap().generation;
    let records = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .records
        .clone();
    let rules = PROPAGATION_RULES.lock().unwrap().clone();
    let private = PRIVATE_MOUNTS.load(Ordering::Acquire);
    std::fs::write(&table, b"malformed provenance").unwrap();
    receiving.append("propagation-flags\t/\t1048576").unwrap();
    assert_eq!(refresh_namespace(), Err(errno::EIO));
    {
        let view = NAMESPACE_VIEW.lock().unwrap();
        let view = view.as_ref().unwrap();
        assert_eq!(view.generation, before);
        assert!(std::sync::Arc::ptr_eq(&view.records, &records));
    }
    assert!(PROPAGATION_RULES.lock().unwrap().iter().eq(rules.iter()));
    assert_eq!(PRIVATE_MOUNTS.load(Ordering::Acquire), private);
    assert_eq!(
        vfs()
            .mounts
            .read()
            .iter()
            .find(|mount| mount.guest == "/mnt/fresh-replay")
            .unwrap()
            .fuse
            .as_ref()
            .unwrap()
            .session,
        route.session
    );
    std::fs::write(&table, valid).unwrap();
    refresh_namespace().unwrap();
    assert!(NAMESPACE_VIEW.lock().unwrap().as_ref().unwrap().generation > before);
}

#[test]
fn slave_namespace_imports_future_parent_fuse_routes_without_publishing_child_mounts() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::slave_namespace_imports_future_parent_fuse_routes_without_publishing_child_mounts",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let old_private = PRIVATE_MOUNTS.swap(false, Ordering::AcqRel);
    let old_rules = std::mem::take(&mut *PROPAGATION_RULES.lock().unwrap());
    let parent = "/mnt/aim-slave-parent";
    let child = "/mnt/aim-slave-child";
    let anchor = root.join("slave-anchor");
    std::fs::create_dir_all(&anchor).unwrap();
    let route = FuseRoute {
        session: root.join("slave-session.sock"),
        relative: String::new(),
        uid: 0,
        gid: 0,
        allow_other: true,
        default_permissions: false,
        read_only: false,
    };
    let upstream = NAMESPACE_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .owner
        .clone();
    private_mount_namespace().unwrap();
    set_mount_propagation("/", (1 << 19) | 0x4000).unwrap();
    // Parent publication is represented by its actual shared namespace table.
    let slave = NAMESPACE_VIEW.lock().unwrap().take().unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
        page: upstream.generation().unwrap(),
        owner: upstream.clone(),
        generation: 0,
        records: Default::default(),
    });
    refresh_namespace().unwrap();
    actual_fuse_publication(parent, &anchor, "fuse", Some(&route)).unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(slave);
    refresh_namespace().unwrap();
    refresh_fuse_mounts().unwrap();
    assert_eq!(fuse_route(parent).unwrap().session, route.session);
    bind_mount(
        parent,
        child,
        anchor.clone(),
        Area::Writable,
        "fuse",
        "bind",
    )
    .unwrap();
    assert!(fuse_route(child).is_some());
    assert!(
        !fuse_table_lines()
            .unwrap()
            .iter()
            .any(|line| line.split('\t').next() == Some(child))
    );
    remove_mount(child).unwrap();
    let slave = NAMESPACE_VIEW.lock().unwrap().take().unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(NamespaceView {
        page: upstream.generation().unwrap(),
        owner: upstream,
        generation: 0,
        records: Default::default(),
    });
    refresh_namespace().unwrap();
    actual_fuse_publication(parent, &anchor, "", None).unwrap();
    *NAMESPACE_VIEW.lock().unwrap() = Some(slave);
    refresh_namespace().unwrap();
    refresh_fuse_mounts().unwrap();
    *PROPAGATION_RULES.lock().unwrap() = old_rules;
    PRIVATE_MOUNTS.store(old_private, Ordering::Release);
}
#[test]
fn fuse_bind_view_preserves_session_and_relative_tree_without_raw_path_resolution() {
    if crate::sys::fdtab::isolated_kernel_test(
        "vfs::fuse_route_tests::fuse_bind_view_preserves_session_and_relative_tree_without_raw_path_resolution",
    ) {
        return;
    }
    let (_guard, root) = test_view();
    let target = "/mnt/aim-fuse-test";
    assert!(fuse_route(target).is_none());
    let options =
        crate::sys::fuse_mount::parse(b"fd=17,rootmode=40000,user_id=0,group_id=0,allow_other")
            .unwrap();
    let anchor = root.join("fuse-anchor");
    std::fs::create_dir_all(&anchor).unwrap();
    let session = root.join("fuse-session.sock");
    add_fuse_mount(
        target,
        session.clone(),
        anchor.clone(),
        "fuse",
        &options,
        false,
    )
    .unwrap();
    bind_mount(
        "/mnt/aim-fuse-test/user/0",
        "/storage/aim-fuse-test",
        anchor,
        Area::Writable,
        "fuse",
        "bind",
    )
    .unwrap();
    let route = fuse_route("/storage/aim-fuse-test/Documents/a.txt").unwrap();
    assert_eq!(route.session, session);
    assert_eq!(route.relative, "user/0/Documents/a.txt");
    assert!(route.allow_other);
    let text = own_mounts_text();
    assert!(text.contains("fuse-session.sock"));
    assert!(remove_mount("/storage/aim-fuse-test").unwrap());
    assert!(remove_mount(target).unwrap());
    assert!(fuse_route("/storage/aim-fuse-test/Documents/a.txt").is_none());
}
