//! Resolving a fault to a verified page.

use super::*;

/// A retained slot reader, captured without allocating or taking a mutex.
/// The central signal trampoline must release this even when guest delivery exits.
pub struct FaultIntent {
    pub(super) slot: usize,
    pub(super) mapping: *mut Mapping,
    pub(super) address: u64,
    pub(super) access: Access,
    pub(super) pending: bool,
}

unsafe impl Send for FaultIntent {}

impl Drop for FaultIntent {
    fn drop(&mut self) {
        REGISTRY[self.slot].readers.fetch_sub(1, Ordering::Release);
    }
}

pub struct JitFault {
    address: u64,
    access: Access,
    generation: u64,
    pub(super) identity: Identity,
}

impl FaultIntent {
    pub fn address(&self) -> u64 {
        self.address
    }
    pub fn jit_request(&self) -> io::Result<Option<JitFault>> {
        let map = unsafe { &*self.mapping };
        if self.pending
            || map.failed.load(Ordering::Acquire)
            || map.shared
            || map.source.proof.is_none()
        {
            return Ok(None);
        }
        let index = ((self.address - map.base) / PAGE) as usize;
        let protection = map.operation.lock().unwrap()[index].protection;
        if protection & (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC)
            != (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC)
        {
            return Ok(None);
        }
        Ok(Some(JitFault {
            address: self.address,
            access: self.access,
            generation: map.generation,
            identity: map.source.identity()?,
        }))
    }
}

pub fn resolve_jit(request: JitFault) -> FaultResult {
    let _epoch = VM_EPOCH.write();
    let mappings = MAPPINGS.lock().unwrap();
    let Some(map) = mappings
        .iter()
        .map(|registration| unsafe { &*registration.mapping })
        .find(|map| map.generation == request.generation)
    else {
        return FaultResult::Retry;
    };
    match map.source.identity() {
        Ok(identity) if identity == request.identity => {}
        _ => {
            return FaultResult::Bus {
                address: request.address,
            };
        }
    }
    resolve_page(map, request.address, request.access, true, false)
}

/// No allocation, filesystem call, mutex, or Arc clone. Bounded registry scan.
pub fn fault_intent(address: u64, access: Access) -> Option<FaultIntent> {
    for (index, slot) in used_slots().iter().enumerate() {
        let mut readers = slot.readers.load(Ordering::Acquire);
        // Most user copies miss every mapping. Avoid taking a reader
        // reference on unrelated slots and contending with their retirement.
        if address < slot.base.load(Ordering::Relaxed)
            || address >= slot.end.load(Ordering::Relaxed)
        {
            continue;
        }
        loop {
            if readers == RETIRED || readers == RETIRED - 1 {
                break;
            }
            match slot.readers.compare_exchange_weak(
                readers,
                readers + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let mapping = slot.mapping.load(Ordering::Acquire);
                    if !mapping.is_null() {
                        let map = unsafe { &*mapping };
                        if address >= map.base
                            && address < map.base + map.length
                            && !map.retired.load(Ordering::Acquire)
                            && (map.source.proof.is_some()
                                || map.pending.load(Ordering::Acquire)
                                || map.failed.load(Ordering::Acquire))
                        {
                            return Some(FaultIntent {
                                slot: index,
                                mapping,
                                address,
                                access,
                                pending: map.pending.load(Ordering::Acquire),
                            });
                        }
                    }
                    slot.readers.fetch_sub(1, Ordering::Release);
                    break;
                }
                Err(current) => readers = current,
            }
        }
    }
    None
}

/// Runs on a safe host stack, never inside SA_SIGINFO. All bytes in the host
/// page are authenticated before any part is exposed to the faulting access.
pub fn resolve(intent: &FaultIntent) -> FaultResult {
    let map = unsafe { &*intent.mapping };
    if map.failed.load(Ordering::Acquire) {
        return FaultResult::Bus {
            address: intent.address,
        };
    }
    if intent.pending {
        let mut pending = map.pending_gate.lock().unwrap();
        while *pending {
            pending = map.pending_wake.wait(pending).unwrap();
        }
        return if map.failed.load(Ordering::Acquire) {
            FaultResult::Bus {
                address: intent.address,
            }
        } else {
            FaultResult::Retry
        };
    }
    resolve_page(map, intent.address, intent.access, false, false)
}

/// Resolve lazy user pages before a kernel copy, outside descriptor/VM locks.
pub fn prepare_user_range(
    address: u64,
    length: u64,
    access: Access,
) -> Result<(), crate::errno::Errno> {
    if length == 0 {
        return Ok(());
    }
    if address == 0 {
        return Err(crate::errno::EFAULT);
    }
    let end = address.checked_add(length).ok_or(crate::errno::EFAULT)?;
    let mut at = address;
    while at < end {
        loop {
            let Some(intent) = fault_intent(at, access) else {
                break;
            };
            let request = intent.jit_request().map_err(|error| {
                crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
            })?;
            let result = if let Some(request) = request {
                drop(intent);
                resolve_jit(request)
            } else {
                let result = resolve(&intent);
                drop(intent);
                result
            };
            match result {
                FaultResult::Verified | FaultResult::Unowned => break,
                FaultResult::Retry => continue,
                FaultResult::Permission => return Err(crate::errno::EFAULT),
                FaultResult::Bus { .. } => return Err(crate::errno::EIO),
            }
        }
        at = (at & !(PAGE - 1))
            .checked_add(PAGE)
            .ok_or(crate::errno::EFAULT)?
            .min(end);
    }
    Ok(())
}

/// Fault in a debugger's page without requiring its current guest protection.
/// FOLL_FORCE bypasses that protection, never the source's verity proof. Called
/// before descriptor locks, just like prepare_user_range.
pub(in crate::sys) fn prepare_debug_page(address: u64) -> Result<(), crate::errno::Errno> {
    loop {
        let Some(intent) = fault_intent(address, Access::Read) else {
            return Ok(());
        };
        let result = if intent.pending {
            resolve(&intent)
        } else if let Some(request) = intent.jit_request().map_err(|_| crate::errno::EIO)? {
            drop(intent);
            resolve_jit(request)
        } else {
            let map = unsafe { &*intent.mapping };
            resolve_page(map, address, Access::Read, false, true)
        };
        match result {
            FaultResult::Verified | FaultResult::Unowned => return Ok(()),
            FaultResult::Retry => {}
            FaultResult::Permission | FaultResult::Bus { .. } => return Err(crate::errno::EIO),
        }
    }
}

fn resolve_page(
    map: &Mapping,
    address: u64,
    access: Access,
    jit: bool,
    forced: bool,
) -> FaultResult {
    if map.failed.load(Ordering::Acquire) {
        return FaultResult::Bus { address };
    }
    if map.source.proof.is_none() {
        return FaultResult::Unowned;
    }
    let mut ready = map.operation.lock().unwrap();
    if map.retired.load(Ordering::Acquire) {
        return FaultResult::Unowned;
    }
    let page = address & !(PAGE - 1);
    let index = ((page - map.base) / PAGE) as usize;
    let protection = ready[index].protection;
    if !forced && protection & access.protection() == 0 {
        return FaultResult::Permission;
    }
    if ready[index].ready {
        return FaultResult::Verified;
    }
    let offset = map.offset + page - map.base;
    if offset >= map.source.size() {
        return FaultResult::Bus { address: address };
    }
    let file_length = map
        .source
        .extent
        .map(|(_, end)| end.saturating_sub(offset).min(PAGE) as usize)
        .unwrap_or(PAGE as usize);
    let bytes = match &map.source.derivative {
        Some(Derivative::Artifact(artifact)) => {
            let length = file_length.min(artifact.bytes().len().saturating_sub(offset as usize));
            let mut bytes = vec![0; length];
            artifact
                .read_exact_at(&mut bytes, offset)
                .map(|()| bytes)
                .map_err(|_| ())
        }
        Some(Derivative::Rewrite(pages)) => map
            .source
            .proof
            .as_ref()
            .unwrap()
            .verify_range(&map.source.data, offset, file_length)
            .map_err(|_| ())
            .and_then(|mut bytes| {
                pages
                    .apply(offset, &mut bytes)
                    .map(|()| bytes)
                    .map_err(|_| ())
            }),
        Some(Derivative::Composed(pages)) => pages
            .page(&map.source.data, map.source.proof.as_ref().unwrap(), offset)
            .map_err(|_| ()),
        None => map
            .source
            .proof
            .as_ref()
            .unwrap()
            .verify_range(&map.source.data, offset, file_length)
            .map_err(|_| ()),
    };
    let verified = match bytes {
        Ok(bytes) => bytes,
        Err(_) => return FaultResult::Bus { address: address },
    };
    if jit {
        let mut bytes = vec![0; PAGE as usize];
        bytes[..verified.len()].copy_from_slice(&verified);
        let result = crate::sys::mem::publish_verified_jit_page(page, &bytes);
        return match result {
            Ok(()) => {
                ready[index].ready = true;
                FaultResult::Verified
            }
            Err(error) => {
                crate::diag!("[linux-abi] verified JIT publish at {page:#x}: {error}");
                FaultResult::Bus { address }
            }
        };
    }
    let cache = match map.source.cache.page(&map.source, offset, &verified) {
        Ok(cache) => cache,
        Err(_) => return FaultResult::Bus { address: address },
    };
    use std::os::fd::AsRawFd;
    let staging = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ,
            if map.shared {
                libc::MAP_SHARED
            } else {
                libc::MAP_PRIVATE
            },
            cache.as_raw_fd(),
            PAGE as i64,
        )
    };
    if staging == libc::MAP_FAILED {
        return FaultResult::Bus { address: address };
    }
    let result =
        crate::sys::mem::remap_verified_page(page, staging as u64, PAGE, protection, !map.shared);
    unsafe {
        libc::munmap(staging, PAGE as usize);
    }

    match result {
        Ok(()) => {
            ready[index].ready = true;
            FaultResult::Verified
        }
        Err(error) => {
            crate::diag!("[linux-abi] verified page publish at {page:#x}: {error}");
            FaultResult::Bus { address: address }
        }
    }
}
