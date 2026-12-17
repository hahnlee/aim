//! Read-only views of host records. The caller keeps the record locked
//! across both metadata validation and inspection of the shared bytes.
use std::{collections::VecDeque, fs::File, io, os::fd::AsRawFd, sync::Mutex};

pub(super) struct LockedViews<K, V, const LIMIT: usize = 8>(Mutex<State<K, V>>);
struct State<K, V> {
    views: Vec<View<K, V>>,
    misses: VecDeque<(u64, u64)>,
}
struct View<K, V> {
    address: usize,
    len: usize,
    identity: (u64, u64),
    snapshot: Vec<u8>,
    lookup: Option<(K, V)>,
}

impl<K, V> Drop for View<K, V> {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.address as *mut _, self.len);
        }
    }
}

impl<K: Eq, V: Clone, const LIMIT: usize> LockedViews<K, V, LIMIT> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(State {
            views: Vec::new(),
            misses: VecDeque::new(),
        }))
    }

    /// # Safety
    /// The backing file must not be truncated or modified during this call.
    pub(super) unsafe fn read(
        &self,
        base: &File,
        key: K,
        parse: impl FnOnce(&str) -> V,
    ) -> io::Result<V> {
        use std::os::unix::fs::MetadataExt;
        let stat = base.metadata()?;
        let len = stat.len() as usize;
        if len == 0 {
            return Ok(parse(""));
        }
        let identity = (stat.dev(), stat.ino());
        let mut state = self.0.lock().unwrap();
        let State { views, misses } = &mut *state;
        let index = match views
            .iter()
            .position(|v| v.identity == identity && v.len == len)
        {
            Some(i) => i,
            None => {
                // Keep a scan of many different peers from evicting the
                // working set. Admit a replacement on its second recent miss.
                if views.len() == LIMIT && !misses.contains(&identity) {
                    if misses.len() == LIMIT {
                        misses.pop_front();
                    }
                    misses.push_back(identity);
                    drop(state);
                    use std::os::unix::fs::FileExt;
                    let mut bytes = vec![0; len];
                    base.read_exact_at(&mut bytes, 0)?;
                    return Ok(parse(
                        std::str::from_utf8(&bytes)
                            .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                    ));
                }
                misses.retain(|id| *id != identity);
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        base.as_raw_fd(),
                        0,
                    )
                };
                if ptr == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                views.retain(|v| v.identity != identity);
                // Bound mappings when the caller encounters many different inodes.
                if views.len() == LIMIT {
                    views.remove(0);
                }
                views.push(View {
                    address: ptr as usize,
                    len,
                    identity,
                    snapshot: Vec::new(),
                    lookup: None,
                });
                views.len() - 1
            }
        };
        let view = &mut views[index];
        // SAFETY: the inode is pinned by the mapping. The lock excludes
        // truncation from the size check until this slice is no longer used.
        let bytes = unsafe { std::slice::from_raw_parts(view.address as *const u8, len) };
        if let Some((previous, value)) = &view.lookup
            && previous == &key
            && bytes == view.snapshot
        {
            return Ok(value.clone());
        }
        let text =
            std::str::from_utf8(bytes).map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
        let value = parse(text);
        view.snapshot.clear();
        view.snapshot.extend_from_slice(bytes);
        view.lookup = Some((key, value.clone()));
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scan_does_not_evict_a_hot_record() {
        let views = LockedViews::<(), String, 1>::new();
        let root = std::env::temp_dir().join(format!("aim-view-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let lookup = |name: &str, value: &str| {
            let path = root.join(name);
            std::fs::write(&path, value).unwrap();
            let file = File::open(path).unwrap();
            // SAFETY: this test owns the files and updates them between reads.
            unsafe { views.read(&file, (), str::to_owned) }.unwrap()
        };
        assert_eq!(lookup("a", "first"), "first");
        assert_eq!(lookup("b", "cold"), "cold");
        assert_eq!(views.0.lock().unwrap().views[0].snapshot, b"first");
        assert_eq!(lookup("b", "warm"), "warm");
        assert_eq!(views.0.lock().unwrap().views[0].snapshot, b"warm");
        assert_eq!(lookup("b", "edit"), "edit");
        std::fs::remove_dir_all(root).unwrap();
    }
}
