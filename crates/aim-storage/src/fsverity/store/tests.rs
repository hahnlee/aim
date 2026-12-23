use super::*;
use std::os::unix::fs::FileExt;
#[test]
fn proof_paths_match_existing_lowercase_names() {
    let directory = Path::new("fs-verity");
    for start in 0..=u8::MAX {
        let key = std::array::from_fn(|i| start.wrapping_add(i as u8));
        let old: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(proof_path(directory, &key), directory.join(old));
    }
}

struct Data(PathBuf);
impl Data {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "aim-verity-store-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn store(&self) -> Store {
        Store::new(&self.0.join("persistent"), &self.0.join("runtime")).unwrap()
    }
    fn data(&self) -> File {
        File::open(self.0.join("data")).unwrap()
    }
}
impl Drop for Data {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
#[test]
fn open_inode_checks_type_and_pins_the_original_file() {
    let root = Data::new();
    let store = root.store();
    let dir = File::open(&root.0).unwrap();
    assert!(matches!(store.open_inode(&dir), Err(Error::Linux(21))));
    let socket = std::os::unix::net::UnixDatagram::unbound().unwrap();
    assert!(matches!(
        store.open_inode(&socket),
        Err(Error::Linux(EINVAL))
    ));

    let path = root.0.join("data");
    let file = File::create(&path).unwrap();
    let inspected = InspectedFile::new(file.as_fd()).unwrap();
    fs::remove_file(&path).unwrap();
    let replacement = File::create(path).unwrap();
    let inode = store.open_inspected(inspected).unwrap();
    assert_eq!(inode.identity(), Identity::from_fd(file.as_fd()).unwrap());
    drop(file);
    assert_eq!(inode.identity(), Identity::from_fd(inode.source()).unwrap());
    assert_ne!(
        inode.identity(),
        Identity::from_fd(replacement.as_fd()).unwrap()
    );
}
fn proof(store: &Store, data: &File) -> Metadata {
    let admission = store.lock_inode(data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![9], 16384, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    guard.commit(prepared).unwrap()
}
#[test]
fn private_metadata_import_retains_actual_readonly_proof_and_rejects_invalid_capabilities() {
    let files = Data::new();
    fs::write(files.0.join("data"), vec![9; 8193]).unwrap();
    let data = files.data();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
            b"admitted signature",
            || false,
        )
        .unwrap();
    let view = prepared.metadata_view().unwrap();
    let identity = guard.identity();
    let imported =
        Metadata::from_private_fd(view.file.try_clone().unwrap().into_private_fd(), identity)
            .unwrap();
    assert_ne!(
        Identity::from_fd(imported.backing_descriptor()).unwrap(),
        identity,
        "proof and data inode identities are distinct"
    );
    assert_eq!(imported.measure(64).unwrap(), view.measure(64).unwrap());
    assert_eq!(
        imported.read_metadata(3, 0, 100).unwrap(),
        b"admitted signature"
    );
    assert_eq!(imported.verify_range(&data, 4093, 17).unwrap(), vec![9; 17]);
    let writable = PrivateFd::allocate(|| {
        Ok(File::options()
            .read(true)
            .write(true)
            .open(&prepared._temporary.0)?
            .into())
    })
    .unwrap();
    assert!(matches!(
        Metadata::from_private_fd(writable, identity),
        Err(Error::Linux(EINVAL))
    ));
    let mut wrong = identity;
    wrong.generation = wrong.generation.wrapping_add(1);
    assert!(matches!(
        Metadata::from_private_fd(view.file.try_clone().unwrap().into_private_fd(), wrong),
        Err(Error::Linux(EIO))
    ));
    let path = files.0.join("truncated-proof");
    fs::write(&path, b"AIMVRT02").unwrap();
    let truncated = PrivateFd::allocate(|| Ok(File::open(path)?.into())).unwrap();
    assert!(matches!(
        Metadata::from_private_fd(truncated, identity),
        Err(Error::Linux(EIO))
    ));
    drop(prepared);
    drop(view);
    assert_eq!(imported.verify_range(&data, 0, 1).unwrap(), [9]);
}
#[test]
fn prepared_readonly_metadata_is_complete_and_commit_publishes_the_same_blob() {
    use std::os::fd::AsRawFd;
    let files = Data::new();
    let bytes = (0..8193)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(files.0.join("data"), &bytes).unwrap();
    let data = files.data();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![9], 4096, 4096).unwrap(),
            b"admitted signature",
            || false,
        )
        .unwrap();
    let view = prepared.metadata_view().unwrap();
    assert!(
        store.lookup(guard.identity()).unwrap().is_none(),
        "a proof view is not ENABLE publication"
    );
    assert_eq!(
        view.read_metadata(2, 0, 256).unwrap(),
        prepared.descriptor().bytes()
    );
    assert_eq!(
        view.read_metadata(3, 0, 100).unwrap(),
        b"admitted signature"
    );
    assert_eq!(
        view.verify_range(&data, 4087, 4106).unwrap(),
        bytes[4087..8193]
    );
    let measured = view.measure(64).unwrap();
    let blob = Identity::from_fd(view.backing_descriptor()).unwrap();
    let length = tree::stat(&view.file).unwrap().st_size as usize;
    let mut before = vec![0; length];
    tree::read_exact(&view.file, &mut before, 0).unwrap();
    for fd in [prepared.backing_descriptor(), view.backing_descriptor()] {
        assert_eq!(
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) } & libc::O_ACCMODE,
            libc::O_RDONLY
        );
        assert_eq!(
            unsafe { libc::pwrite(fd.as_raw_fd(), b"X".as_ptr().cast(), 1, 0) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
    }
    let committed = guard.commit(prepared).unwrap();
    assert_eq!(
        Identity::from_fd(committed.backing_descriptor()).unwrap(),
        blob
    );
    let mut after = vec![0; length];
    tree::read_exact(&committed.file, &mut after, 0).unwrap();
    assert_eq!(before, after);
    assert_eq!(committed.measure(64).unwrap(), measured);
    assert_eq!(
        committed.verify_range(&data, 4087, 4106).unwrap(),
        bytes[4087..8193]
    );
    assert_eq!(view.measure(64).unwrap(), measured);
    assert_eq!(
        fs::read_dir(&store.directory).unwrap().count(),
        1,
        "only the final immutable blob remains"
    );
}
#[test]
fn abort_removes_private_prepared_path_without_revoking_retained_proof() {
    // Lease release is observed at once; a concurrent spawn's child would
    // still hold the lease's descriptor until it execs. The fixture runs alone.
    const MARKER: &str = "VERITY_STORE_ABORT_EXECUTED";
    if crate::inode_lease::tests::isolated_fork_fixture(
        "fsverity::store::tests::abort_removes_private_prepared_path_without_revoking_retained_proof",
        MARKER,
    ) {
        return;
    }
    let files = Data::new();
    fs::write(files.0.join("data"), b"private proof").unwrap();
    let data = files.data();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    let view = prepared.metadata_view().unwrap();
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 1);
    drop(prepared);
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);
    assert!(store.lookup(guard.identity()).unwrap().is_none());
    assert_eq!(view.verify_range(&data, 0, 13).unwrap(), b"private proof");
    assert_eq!(
        view.read_metadata(2, 0, 256).unwrap(),
        view.descriptor().bytes()
    );
    drop(guard);
    let admission = store.lock_inode(&data).unwrap();
    assert!(
        admission.begin_enable().is_ok(),
        "aborted proof releases both exclusive owners"
    );
    println!("{MARKER}");
}
#[test]
fn persistent_inode_binding_and_verified_range_survive_rename_and_restart() {
    let files = Data::new();
    let bytes = (0..4096 * 129 + 17)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(files.0.join("data"), &bytes).unwrap();
    let data = files.data();
    let identity = Identity::from_fd(data.as_fd()).unwrap();
    let store = files.store();
    let metadata = proof(&store, &data);
    assert_eq!(
        metadata.verify_range(&data, 4091, 8211).unwrap(),
        bytes[4091..4091 + 8211]
    );
    assert!(matches!(metadata.measure(1), Err(Error::Linux(EOVERFLOW))));
    let foreign = files.0.join("foreign");
    fs::write(&foreign, &bytes).unwrap();
    assert!(matches!(
        metadata.verify_range(&File::open(foreign).unwrap(), 0, 1),
        Err(Error::Linux(EIO))
    ));
    let digest = metadata.measure(64).unwrap();
    fs::rename(files.0.join("data"), files.0.join("renamed")).unwrap();
    fs::hard_link(files.0.join("renamed"), files.0.join("alias")).unwrap();
    let alias = File::open(files.0.join("alias")).unwrap();
    assert_eq!(Identity::from_fd(alias.as_fd()).unwrap(), identity);
    drop(metadata);
    drop(store);
    fs::remove_dir_all(files.0.join("runtime")).unwrap();
    let restarted = files.store();
    assert_eq!(
        restarted
            .lookup(identity)
            .unwrap()
            .unwrap()
            .measure(64)
            .unwrap(),
        digest
    );
    fs::write(files.0.join("data"), b"new inode").unwrap();
    let replacement = files.data();
    assert!(
        restarted
            .lookup(Identity::from_fd(replacement.as_fd()).unwrap())
            .unwrap()
            .is_none()
    );
    let mut changed = identity;
    changed.generation = changed.generation.wrapping_add(1);
    assert!(restarted.lookup(changed).unwrap().is_none());
}
#[test]
fn corruption_truncation_and_metadata_ranges_are_real_errors() {
    let files = Data::new();
    fs::write(files.0.join("data"), vec![7; 8193]).unwrap();
    let data = files.data();
    let store = files.store();
    let identity = Identity::from_fd(data.as_fd()).unwrap();
    let metadata = proof(&store, &data);
    assert_eq!(
        metadata.read_metadata(2, 0, 1024).unwrap(),
        metadata.descriptor().bytes()
    );
    assert!(metadata.read_metadata(1, u64::MAX, 1).is_err());
    assert!(matches!(
        metadata.read_metadata(3, 0, 1),
        Err(Error::Linux(ENODATA))
    ));
    assert!(metadata.read_metadata(2, 256, 10).unwrap().is_empty());
    let corrupt = File::options()
        .write(true)
        .open(files.0.join("data"))
        .unwrap();
    corrupt.write_at(&[8], 4097).unwrap();
    assert!(matches!(
        metadata.verify_range(&data, 4096, 1),
        Err(Error::Linux(EIO))
    ));
    assert_eq!(metadata.verify_range(&data, 0, 1).unwrap(), [7]);
    let tree = File::options()
        .write(true)
        .open(store.path(identity))
        .unwrap();
    tree.write_at(&[255], HEADER).unwrap();
    assert!(matches!(
        metadata.verify_range(&data, 0, 1),
        Err(Error::Linux(EIO))
    ));
    // Measurement reads only the fixed header, irrespective of corrupted tree pages.
    assert!(store.lookup(identity).unwrap().unwrap().measure(64).is_ok());
    tree.set_len(HEADER).unwrap();
    assert!(matches!(store.lookup(identity), Err(Error::Linux(EIO))));
    tree.write_at(&[1], 40).unwrap();
    assert!(store.lookup(identity).is_err());
}
#[test]
fn interrupted_build_removes_its_owned_temporary_file() {
    let files = Data::new();
    fs::write(files.0.join("data"), vec![1; 8193]).unwrap();
    let data = files.data();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let result = guard.build(
        super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
        &[],
        || true,
    );
    assert!(matches!(result, Err(Error::Linux(4))));
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);
    assert!(store.lookup(guard.identity()).unwrap().is_none());
    let mut shortened = false;
    let result = guard.build(
        super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
        &[],
        || {
            if !shortened {
                File::options()
                    .write(true)
                    .open(files.0.join("data"))
                    .unwrap()
                    .set_len(0)
                    .unwrap();
                shortened = true;
            }
            false
        },
    );
    assert!(matches!(result, Err(Error::Linux(EIO))));
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);
}
#[test]
fn failed_directory_commit_rolls_back_enabled_record() {
    let files = Data::new();
    fs::write(files.0.join("data"), b"unchanged original").unwrap();
    let data = files.data();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
            b"stored signature",
            || false,
        )
        .unwrap();
    let result = store.publish_with_sync(guard.identity(), &prepared, |_| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    });
    assert!(matches!(result, Err(Error::Io(_))));
    assert!(store.lookup(guard.identity()).unwrap().is_none());
    assert_eq!(
        fs::read_dir(&store.directory).unwrap().count(),
        1,
        "only the still-owned Prepared build remains"
    );
    assert_eq!(
        fs::read(files.0.join("data")).unwrap(),
        b"unchanged original"
    );
    let metadata = guard.commit(prepared).unwrap();
    assert_eq!(
        metadata.read_metadata(3, 0, 100).unwrap(),
        b"stored signature"
    );
}
#[test]
fn a_published_name_is_never_replaced() {
    let files = Data::new();
    let (new, old) = (files.0.join("new"), files.0.join("old"));
    fs::write(&new, "new").unwrap();
    fs::write(&old, "old").unwrap();
    assert_eq!(
        rename_new(&new, &old).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&old).unwrap(), b"old");
    assert_eq!(fs::read(&new).unwrap(), b"new");
}
#[test]
fn admission_distinguishes_writers_enablers_and_enabled_state() {
    // Lease release is observed at once; a concurrent spawn's child would
    // still hold the lease's descriptor until it execs. The fixture runs alone.
    const MARKER: &str = "VERITY_STORE_ADMISSION_EXECUTED";
    if crate::inode_lease::tests::isolated_fork_fixture(
        "fsverity::store::tests::admission_distinguishes_writers_enablers_and_enabled_state",
        MARKER,
    ) {
        return;
    }
    let files = Data::new();
    fs::write(files.0.join("data"), b"content").unwrap();
    let data = files.data();
    let store = files.store();
    let writable = File::options()
        .read(true)
        .write(true)
        .open(files.0.join("data"))
        .unwrap();
    let admission = store.lock_inode(&writable).unwrap();
    let writer = admission.writer_lease().unwrap();
    drop(admission);
    let admission = store.lock_inode(&data).unwrap();
    assert!(matches!(admission.begin_enable(), Err(Error::Linux(26))));
    drop(writer);
    let guard = admission.begin_enable().unwrap();
    drop(admission);
    let other = store.lock_inode(&data).unwrap();
    assert!(matches!(other.begin_enable(), Err(Error::Linux(16))));
    assert!(matches!(other.writer_lease(), Err(Error::Linux(26))));
    drop(other);
    let prepared = guard
        .build(
            super::super::BuildOptions::new(1, 4096, vec![], 4096, 4096).unwrap(),
            &[],
            || false,
        )
        .unwrap();
    guard.commit(prepared).unwrap();
    let admission = store.lock_inode(&data).unwrap();
    assert!(matches!(admission.begin_enable(), Err(Error::Linux(17))));
    assert!(matches!(admission.writer_lease(), Err(Error::Linux(1))));
    println!("{MARKER}");
}
#[test]
fn exclusion_cannot_authorize_a_different_inode_or_lease_domain() {
    let files = Data::new();
    fs::write(files.0.join("data"), b"content").unwrap();
    fs::write(files.0.join("other"), b"content").unwrap();
    let data = files.data();
    let other = File::open(files.0.join("other")).unwrap();
    let store = files.store();
    let admission = store.lock_inode(&data).unwrap();
    let exclusion = admission.exclude_writers().unwrap();
    drop(admission);
    let wrong = store.lock_inode(&other).unwrap();
    assert!(matches!(
        wrong.begin_enable_excluded(exclusion),
        Err(Error::Linux(EINVAL))
    ));
    drop(wrong);
    let admission = store.lock_inode(&data).unwrap();
    let exclusion = admission.exclude_writers().unwrap();
    drop(admission);
    let foreign = Store::new(
        &files.0.join("foreign-proof"),
        &files.0.join("foreign-runtime"),
    )
    .unwrap();
    let wrong = foreign.lock_inode(&data).unwrap();
    assert!(matches!(
        wrong.begin_enable_excluded(exclusion),
        Err(Error::Linux(EINVAL))
    ));
}
