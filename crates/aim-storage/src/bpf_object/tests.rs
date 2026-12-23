use super::*;

/// A hash map file of `n` slots, as `bpf(BPF_MAP_CREATE)` lays it out,
/// in `dir`'s objects, pinned at `dir/bpf/map`.
fn file(dir: &Path, n: u32) -> std::path::PathBuf {
    let slot = 8 + round8(4) + round8(8);
    let data_len = slot * n as usize;
    let mut b = vec![0u8; data_len + HEADER];
    let h = &mut b[data_len..];
    h[..8].copy_from_slice(&MAGIC.to_le_bytes());
    for (at, v) in [(8, KIND_MAP), (12, HASH), (16, 4), (20, 8), (24, n)] {
        h[at..at + 4].copy_from_slice(&v.to_ne_bytes());
    }
    h[64..72].copy_from_slice(&(data_len as u64).to_ne_bytes());
    std::fs::create_dir_all(dir.join("bpf")).unwrap();
    let header = unsafe { h.as_ptr().cast::<Header>().read_unaligned() };
    let object = dir.join(Object::create(dir, header, data_len, None).unwrap().key());
    let path = dir.join("bpf/map");
    pin(&path, &object).unwrap();
    assert_eq!(
        pin(&path, &object).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(!object.exists());
    path
}

#[test]
fn sparse_iteration_across_mappings_tracks_insertions_and_deletions() {
    let dir = std::env::temp_dir().join(format!("aim-bpf-sparse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = file(&dir, 4095);
    let objects = objects_beside(&dir.join("bpf"));
    let writer = Mapped::open(&path, &objects).unwrap();
    let reader = Mapped::open(&path, &objects).unwrap();
    let map = writer.map();
    map.h().untouched.store(u64::MAX, Ordering::Relaxed);
    assert_eq!(reader.map().next_hash_key(None), None);
    let mut slots = Vec::new();
    for k in 0..128u32 {
        let key = k.to_ne_bytes();
        let _g = map.lock();
        slots.push((map.claim(&key, 0).unwrap(), key.to_vec()));
    }
    slots.sort();
    let expected: Vec<_> = slots.iter().map(|(_, k)| k.clone()).collect();
    assert_eq!(reader.map().keys().unwrap(), expected);
    let mut key = None;
    for k in &expected {
        key = reader.map().next_hash_key(key.as_deref());
        assert_eq!(key.as_ref(), Some(k));
    }
    assert_eq!(reader.map().next_hash_key(key.as_deref()), None);
    for (i, _) in slots {
        let _g = map.lock();
        map.remove(i);
    }
    assert_eq!(reader.map().next_hash_key(None), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_mapped_file_claims_finds_and_looks_up_keys() {
    let dir = std::env::temp_dir().join(format!("aim-bpf-object-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = file(&dir, 2);
    let objects = objects_beside(&dir.join("bpf"));
    let m = Mapped::open(&path, &objects).unwrap();
    let map = m.map();
    assert_eq!(map.lookup(&7u32.to_ne_bytes()), None);
    {
        let _g = map.lock();
        for k in [7u32, 8] {
            let i = map.claim(&k.to_ne_bytes(), 0).unwrap();
            // SAFETY: the claimed slot's value.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (k as u64 * 10).to_ne_bytes().as_ptr(),
                    map.value_of(i),
                    8,
                )
            };
        }
        assert_eq!(map.claim(&9u32.to_ne_bytes(), 0), Err(NoSlot::Full));
        assert_eq!(
            map.claim(&7u32.to_ne_bytes(), BPF_NOEXIST),
            Err(NoSlot::Exists)
        );
    }
    assert_eq!(
        map.lookup(&8u32.to_ne_bytes()),
        Some(80u64.to_ne_bytes().to_vec())
    );
    // Another mapping of the file sees the same elements.
    let again = Mapped::open(&path, &objects).unwrap();
    assert_eq!(
        again.map().lookup(&7u32.to_ne_bytes()),
        Some(70u64.to_ne_bytes().to_vec())
    );
    assert_eq!(again.map().lookup(&[0; 3]), None);
    // A pin is its own inode; a second one names the same object.
    assert_eq!(
        pin(&path, &object(&path, &objects).unwrap())
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::AlreadyExists)
    );
    let second = dir.join("bpf/second");
    pin(&second, &object(&path, &objects).unwrap()).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_ne!(
        std::fs::metadata(&path).unwrap().ino(),
        std::fs::metadata(&second).unwrap().ino()
    );
    assert_eq!(
        Mapped::open(&second, &objects)
            .unwrap()
            .map()
            .lookup(&8u32.to_ne_bytes()),
        Some(80u64.to_ne_bytes().to_vec())
    );
    // A header whose parameters lay out more than its data, or whose
    // data is not the file's, maps nothing.
    let backing = Object::by_key(&object(&path, &objects).unwrap()).unwrap();
    let whole =
        unsafe { std::slice::from_raw_parts(backing.base as *const u8, backing.len) }.to_vec();
    let at = whole.len() - HEADER;
    for (offset, value) in [(24, 3u64), (16, 9), (64, 32)] {
        let mut bytes = whole.clone();
        let width = if offset == 64 { 8 } else { 4 };
        bytes[at + offset..at + offset + width].copy_from_slice(&value.to_ne_bytes()[..width]);
        unsafe {
            (backing.base as *mut u8).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len())
        };
        assert_eq!(
            Mapped::open(&path, &objects).err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData),
            "header field at {offset}"
        );
    }
    unsafe { (backing.header_address() as *mut u64).write(0) };
    assert_eq!(
        Mapped::open(&path, &objects).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    // Neither a file the guest could make (whatever it holds), nor a pin
    // naming a path outside the objects, opens; a pin is empty.
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    let forged = dir.join("bpf/forged");
    std::fs::write(&forged, b"obj.map").unwrap();
    assert_eq!(
        object(&forged, &objects).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    let outside = std::ffi::CString::new(forged.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a path, an attribute name and value.
    assert_eq!(
        unsafe {
            libc::setxattr(
                outside.as_ptr(),
                PIN.as_ptr(),
                b"../bpf/map".as_ptr().cast(),
                10,
                0,
                0,
            )
        },
        0
    );
    assert_eq!(
        object(&forged, &objects).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_mapped_map_keeps_its_parameters_and_frees_a_dead_holders_lock() {
    let dir = std::env::temp_dir().join(format!("aim-bpf-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = file(&dir, 2);
    let objects = objects_beside(&dir.join("bpf"));
    let m = Mapped::open(&path, &objects).unwrap();
    let map = m.map();
    {
        let _g = map.lock();
        for k in [1u32, 2] {
            map.claim(&k.to_ne_bytes(), 0).unwrap();
        }
    }
    // Another writer of the shared header: more entries and a wider
    // key than the file holds, and no count.
    let backing = Object::by_key(&object(&path, &objects).unwrap()).unwrap();
    let mut bytes =
        unsafe { std::slice::from_raw_parts(backing.base as *const u8, backing.len) }.to_vec();
    let at = bytes.len() - HEADER;
    for (offset, value) in [(16, 64u32), (24, 1 << 30), (36, 0)] {
        bytes[at + offset..at + offset + 4].copy_from_slice(&value.to_ne_bytes());
    }
    unsafe {
        (backing.header_address() as *mut u8)
            .copy_from_nonoverlapping(bytes[at..].as_ptr(), HEADER)
    };
    assert_eq!(
        map.params(),
        Params {
            ty: HASH,
            key_size: 4,
            value_size: 8,
            max_entries: 2,
            flags: 0
        }
    );
    let mut keys = map.keys().unwrap();
    keys.sort();
    assert_eq!(keys, [1u32, 2].map(|k| k.to_ne_bytes().to_vec()));
    {
        let _g = map.lock();
        assert_eq!(map.claim(&3u32.to_ne_bytes(), 0), Err(NoSlot::Full));
        assert_eq!(map.probe(&[0; 64]), Err(None));
    }
    // A lock is free once its holder is gone, a zombie, or runs another
    // program, and when its word names no process at all.
    let lock = at as u64 + std::mem::offset_of!(Header, lock) as u64;
    let hold = |word: u64| {
        unsafe {
            (*((backing.base + lock) as *const AtomicU64)).store(word, Ordering::Release)
        };
        assert_eq!(map.lookup(&9u32.to_ne_bytes()), None);
    };
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let word = Holder::word(child.id()).unwrap();
    assert!(Holder::running(word));
    child.kill().unwrap();
    while Holder::word(child.id()).is_some() {
        std::thread::yield_now();
    }
    hold(word);
    child.wait().unwrap();
    hold(word);
    hold(Holder::me() + (1 << 32));
    hold(1);
    std::fs::remove_dir_all(&dir).unwrap();
}
