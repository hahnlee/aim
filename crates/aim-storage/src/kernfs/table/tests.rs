use super::*;

#[test]
fn a_remembered_value_is_whole_and_its_inodes() {
    let root = std::env::temp_dir().join(format!("aim-remembered-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let state = InodeState::open(&root).unwrap();
    assert_eq!(state.remembered(1, 7), None);
    std::thread::scope(|scope| {
        for writer in 0..4u64 {
            let state = &state;
            scope.spawn(move || {
                for i in 0..50_000 {
                    state.remember(1, 7, [writer << 32 | i; 5]);
                    let value = state.remembered(1, 7).unwrap_or_default();
                    assert_eq!(value, [value[0]; 5]);
                }
            });
        }
    });
    state.remember(1, 7, [5; 5]);
    assert_eq!(state.remembered(1, 7), Some([5; 5]));
    assert_eq!(state.remembered(2, 7), None);
    // A writer that died in the slot.
    let slot = state.remembered_slot(1, 7);
    slot.sequence.fetch_add(1, Release);
    assert_eq!(state.remembered(1, 7), None);
    state.remember(1, 7, [6; 5]);
    assert_eq!(state.remembered(1, 7), None);
    crate::kernfs::retire(&root).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_table_its_creator_never_sized_is_opened() {
    let root = std::env::temp_dir().join(format!("aim-unsized-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let key = Identity::from_stat(&stat(&root).unwrap()).to_bytes();
    let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
    // SAFETY: a new object's name and flags; our own descriptor.
    let creator = unsafe { libc::shm_open(name(&key).as_ptr(), flags, 0o600) };
    assert!(creator >= 0);
    let state = InodeState::open(&root).unwrap();
    state.remember(1, 7, [3; 5]);
    // The slow creator finds it done.
    assert_eq!(unsafe { libc::ftruncate(creator, LEN as i64) }, -1);
    assert_eq!(state.remembered(1, 7), Some([3; 5]));
    unsafe { libc::close(creator) };
    crate::kernfs::retire(&root).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
