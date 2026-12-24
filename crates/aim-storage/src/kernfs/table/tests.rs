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
