//! Ending a connection once its last device and mount are gone.

use super::*;

pub(super) struct Retiring {
    pub(super) node: u64,
    pub(super) generation: u64,
    pub(super) fh: u64,
    pub(super) flags: u32,
    pub(super) directory: bool,
    pub(super) read_only: bool,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) pid: u32,
}

impl Drop for Description {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.upgrade() {
            let retiring = Retiring {
                node: self.node,
                generation: self.generation,
                fh: self.fh,
                flags: *self.flags.lock().unwrap(),
                directory: self.directory,
                read_only: self.policy.read_only,
                uid: self.uid,
                gid: self.gid,
                pid: self.pid,
            };
            *owner
                .state
                .lock()
                .unwrap()
                .retiring
                .entry((self.node, self.generation))
                .or_default() += 1;
            std::thread::spawn(move || retire(owner, retiring));
        }
    }
}

pub(super) fn retire(owner: Arc<Owner>, description: Retiring) {
    let node = description.node;
    let generation = description.generation;
    let inode = owner
        .state
        .lock()
        .unwrap()
        .inode_locks
        .entry(node)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _inode = inode.lock().unwrap();
    if !description.directory && description.flags & 0x200000 == 0 {
        loop {
            let writer = if description.flags & 3 == 2 {
                None
            } else {
                owner
                    .state
                    .lock()
                    .unwrap()
                    .files
                    .values()
                    .find(|file| {
                        file.node == node
                            && file.generation == generation
                            && !file.directory
                            && *file.flags.lock().unwrap() & 3 == 2
                    })
                    .cloned()
            };
            let (fh, flags, uid, gid, pid) = writer
                .as_ref()
                .map(|file| {
                    (
                        file.fh,
                        *file.flags.lock().unwrap(),
                        file.uid,
                        file.gid,
                        file.pid,
                    )
                })
                .unwrap_or((
                    description.fh,
                    description.flags,
                    description.uid,
                    description.gid,
                    description.pid,
                ));
            let result = crate::sys::fuse_cache::flush_retiring(
                &owner.key,
                node,
                generation,
                |offset, bytes| {
                    if description.read_only {
                        return Err(errno::EROFS);
                    }
                    if flags & 3 != 2 {
                        return Err(EBADF);
                    }
                    let maximum = owner.state.lock().unwrap().max_write as usize;
                    if maximum == 0 {
                        return Err(EPROTO);
                    }
                    let bytes = &bytes[..bytes.len().min(maximum)];
                    let mut payload = Vec::new();
                    payload.extend(fh.to_le_bytes());
                    payload.extend(offset.to_le_bytes());
                    payload.extend((bytes.len() as u32).to_le_bytes());
                    payload.extend(1u32.to_le_bytes());
                    payload.extend(0u64.to_le_bytes());
                    payload.extend(flags.to_le_bytes());
                    payload.extend(0u32.to_le_bytes());
                    payload.extend(bytes);
                    let result = owner.submit(
                        &request_body(16, node, &payload, uid, gid, pid),
                        false,
                        None,
                    )?;
                    let count = u32_at(&result, 0)?;
                    if count as usize > bytes.len() {
                        return Err(EIO);
                    }
                    Ok(count)
                },
            );
            match result {
                Ok(()) => break,
                Err(error) => {
                    eprintln!("FUSE retiring inode writeback failed: {error}");
                    if owner.state.lock().unwrap().aborted {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    if description.flags & 0x200000 == 0 {
        let mut payload = Vec::new();
        payload.extend(description.fh.to_le_bytes());
        payload.extend(description.flags.to_le_bytes());
        payload.extend(0u32.to_le_bytes());
        payload.extend(0u64.to_le_bytes());
        if let Err(error) = owner.submit(
            &request_body(
                if description.directory { 29 } else { 18 },
                node,
                &payload,
                description.uid,
                description.gid,
                description.pid,
            ),
            false,
            None,
        ) {
            if error != ENOTCONN {
                eprintln!("FUSE RELEASE failed: {error}");
            }
        }
    }
    let last = {
        let state = owner.state.lock().unwrap();
        !state
            .files
            .values()
            .any(|file| file.node == node && file.generation == generation)
            && state.retiring.get(&(node, generation)).copied() == Some(1)
    };
    if last {
        // Mapping leases retain the description's lookup reference. Even a
        // transient cache user must finish before eviction and final FORGET.
        // libfuse lowlevel forget/release semantics:
        // https://libfuse.github.io/doxygen/structfuse__lowlevel__ops.html
        loop {
            match crate::sys::fuse_cache::evict_inode(&owner.key, node, generation) {
                Ok(()) => break,
                Err(error) => {
                    if owner.state.lock().unwrap().aborted {
                        break;
                    }
                    if error != errno::EBUSY {
                        eprintln!("FUSE inode cache eviction failed: {error}");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    // The mount root is supplied by the session. No LOOKUP acquired it.
    if node != 1
        && let Err(error) = owner.submit(
            &request_body(
                FORGET,
                node,
                &1u64.to_le_bytes(),
                description.uid,
                description.gid,
                description.pid,
            ),
            true,
            None,
        )
    {
        if error != ENOTCONN {
            eprintln!("FUSE FORGET failed: {error}");
        }
    }
    let mut state = owner.state.lock().unwrap();
    if let Some(count) = state.retiring.get_mut(&(node, generation)) {
        *count -= 1;
        if *count == 0 {
            state.retiring.remove(&(node, generation));
        }
    }
}
