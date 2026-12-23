//! Mappings of a file prepared before verity is enabled on it.

use super::fork::ForkMapping;
use super::pages::private_page_copied;
use super::*;

pub(super) struct PreparedMapping {
    old: ForkMapping,
    backup: u64,
    pub(super) copied: Vec<bool>,
}

pub struct PreparedMapsGuard {
    pub(super) records: Vec<PreparedMapping>,
    pub(super) proof: Arc<Metadata>,
    committed: bool,
    _epoch: parking_lot::RwLockWriteGuard<'static, ()>,
}

impl PreparedMapsGuard {
    pub fn commit(mut self) -> io::Result<()> {
        if let Err(failure) = self.commit_inner() {
            if let Err(closed) = self.fail_closed() {
                return Err(io::Error::other(format!(
                    "mapping commit {failure}; quarantine {closed}"
                )));
            }
            return Err(failure);
        }
        Ok(())
    }
    fn commit_inner(&mut self) -> io::Result<()> {
        let next = self
            .records
            .iter()
            .map(|record| {
                let data = record.old.source.data.try_clone()?;
                let source = Arc::new(Source {
                    data,
                    proof: Some(self.proof.clone()),
                    description: record.old.source.description.clone(),
                    cache: record.old.source.cache.clone(),
                    extent: record.old.source.extent,
                    derivative: record.old.source.derivative.clone(),
                });
                let pages = record
                    .old
                    .pages
                    .iter()
                    .zip(&record.copied)
                    .map(|(old, copied)| PageState {
                        ready: *copied,
                        protection: old.protection,
                    })
                    .collect();
                Ok(Box::new(Mapping {
                    generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
                    base: record.old.base,
                    length: record.old.length,
                    offset: record.old.offset,
                    logical_protection: record
                        .old
                        .pages
                        .last()
                        .map_or(libc::PROT_READ, |page| page.protection),
                    shared: record.old.shared,
                    identity: source.identity()?,
                    source,
                    retired: AtomicBool::new(false),
                    failed: AtomicBool::new(false),
                    pending: AtomicBool::new(false),
                    pending_gate: Mutex::new(false),
                    pending_wake: std::sync::Condvar::new(),
                    operation: Mutex::new(pages),
                }))
            })
            .collect::<io::Result<Vec<_>>>()?;
        {
            let _lifecycle = LIFECYCLE.lock().unwrap();
            let mut mappings = MAPPINGS.lock().unwrap();
            let indices=self.records.iter().map(|record|mappings.iter().position(|registration|unsafe{&*registration.mapping}.base==record.old.base).ok_or_else(||io::Error::from_raw_os_error(libc::EIO))).collect::<io::Result<Vec<_>>>()?;
            for (index, next) in indices.into_iter().zip(next) {
                let registration = &mut mappings[index];
                let next = Box::into_raw(next);
                let old = registration.mapping;
                REGISTRY[registration.slot]
                    .mapping
                    .store(next, Ordering::Release);
                registration.mapping = next;
                CHECK_RETIREMENTS.store(true, Ordering::Release);
                let pending = unsafe { &*old };
                *pending.pending_gate.lock().unwrap() = false;
                pending.pending.store(false, Ordering::Release);
                pending.pending_wake.notify_all();
                while REGISTRY[registration.slot].readers.load(Ordering::Acquire) != 0 {
                    std::thread::yield_now();
                }
                unsafe {
                    drop(Box::from_raw(old));
                }
            }
        }
        self.committed = true;
        Ok(())
    }
    pub fn abort(mut self) -> io::Result<()> {
        self.restore()?;
        self.committed = true;
        Ok(())
    }
    /// A published proof cannot roll back to unverified access. Keep the actual
    /// private COW objects, deny all access, and terminate pending fault waits.
    pub fn fail_closed(mut self) -> io::Result<()> {
        self.committed = true;
        let _lifecycle = LIFECYCLE.lock().unwrap();
        let mappings = MAPPINGS.lock().unwrap();
        let mut failure = None;
        for record in &self.records {
            let Some(registration) = mappings.iter().find(|registration| {
                let map = unsafe { &*registration.mapping };
                map.base == record.old.base && map.length == record.old.length
            }) else {
                failure = Some(io::Error::from_raw_os_error(libc::EIO));
                continue;
            };
            let map = unsafe { &*registration.mapping };
            if unsafe { libc::mprotect(map.base as *mut _, map.length as usize, libc::PROT_NONE) }
                != 0
            {
                failure = Some(io::Error::last_os_error());
            }
            map.failed.store(true, Ordering::Release);
            *map.pending_gate.lock().unwrap() = false;
            map.pending.store(false, Ordering::Release);
            map.pending_wake.notify_all();
        }
        if let Some(error) = failure {
            Err(error)
        } else {
            Ok(())
        }
    }

    pub(super) fn restore(&mut self) -> io::Result<()> {
        let mappings = MAPPINGS.lock().unwrap();
        for record in &self.records {
            crate::sys::mem::remap_shared(record.old.base, record.backup, record.old.length)
                .map_err(|error| io::Error::from_raw_os_error((-error) as i32))?;
            if let Some(registration) = mappings
                .iter()
                .find(|registration| unsafe { &*registration.mapping }.base == record.old.base)
            {
                let map = unsafe { &*registration.mapping };
                *map.operation.lock().unwrap() = record.old.pages.clone();
                *map.pending_gate.lock().unwrap() = false;
                map.pending.store(false, Ordering::Release);
                map.pending_wake.notify_all();
            }
        }
        Ok(())
    }
}

impl Drop for PreparedMapsGuard {
    fn drop(&mut self) {
        if !self.committed {
            if let Err(error) = self.restore() {
                eprintln!("verity prepare mapping rollback failed: {error}");
            }
        }
        for record in &self.records {
            unsafe {
                libc::munmap(record.backup as *mut _, record.old.length as usize);
            }
        }
    }
}

pub fn prepare_enable(identity: Identity, proof: Arc<Metadata>) -> io::Result<PreparedMapsGuard> {
    let epoch = VM_EPOCH.write();
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let mut mappings = MAPPINGS.lock().unwrap();
    let mut guard = PreparedMapsGuard {
        records: Vec::new(),
        proof,
        committed: true,
        _epoch: epoch,
    };
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        if map.source.identity()? != identity || map.source.proof.is_some() {
            continue;
        }
        let pages = map.operation.lock().unwrap().clone();
        if map.shared
            && pages
                .iter()
                .any(|page| page.protection & libc::PROT_WRITE != 0)
        {
            return Err(io::Error::from_raw_os_error(libc::ETXTBSY));
        }
        let copied = vec![false; pages.len()];
        let backup = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map.length as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if backup == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if let Err(error) = crate::sys::mem::remap_shared(backup as u64, map.base, map.length) {
            unsafe {
                libc::munmap(backup, map.length as usize);
            }
            return Err(io::Error::from_raw_os_error((-error) as i32));
        }
        guard.records.push(PreparedMapping {
            old: ForkMapping {
                base: map.base,
                length: map.length,
                offset: map.offset,
                shared: map.shared,
                source: map.source.clone(),
                pages,
            },
            backup: backup as u64,
            copied,
        });
    }
    guard.committed = false;
    for registration in mappings.iter() {
        let map = unsafe { &*registration.mapping };
        if map.source.identity()? == identity && map.source.proof.is_none() {
            *map.pending_gate.lock().unwrap() = true;
            map.pending.store(true, Ordering::Release);
        }
    }
    for record in &mut guard.records {
        // Freeze actual guest stores before querying COW provenance. VM epoch
        // alone serializes syscalls; arbitrary mapped writes need protections.
        if unsafe {
            libc::mprotect(
                record.old.base as *mut _,
                record.old.length as usize,
                libc::PROT_NONE,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            drop(mappings);
            drop(_lifecycle);
            return Err(error);
        }
        for index in 0..record.copied.len() {
            record.copied[index] = if record.old.shared {
                false
            } else {
                match private_page_copied(record.old.base + index as u64 * PAGE) {
                    Ok(value) => value,
                    Err(error) => {
                        drop(mappings);
                        drop(_lifecycle);
                        return Err(error);
                    }
                }
            };
            if record.copied[index]
                && unsafe {
                    libc::mprotect(
                        (record.old.base + index as u64 * PAGE) as *mut _,
                        PAGE as usize,
                        record.old.pages[index].protection,
                    )
                } != 0
            {
                let error = io::Error::last_os_error();
                drop(mappings);
                drop(_lifecycle);
                return Err(error);
            }
        }
    }
    Ok(guard)
}

pub struct MappingView {
    pub(super) base: u64,
    pub(super) length: u64,
    pub(super) offset: u64,
    pub(super) shared: bool,
    pub(super) source: Arc<Source>,
    pub(super) pages: Vec<PageState>,
}

pub fn mapping_view(start: u64, length: u64) -> Option<MappingView> {
    let mappings = MAPPINGS.lock().unwrap();
    mappings.iter().find_map(|registration| {
        let map = unsafe { &*registration.mapping };
        if map.base != start || map.length != length {
            return None;
        }
        Some(MappingView {
            base: map.base,
            length: map.length,
            offset: map.offset,
            shared: map.shared,
            source: map.source.clone(),
            pages: map.operation.lock().unwrap().clone(),
        })
    })
}
