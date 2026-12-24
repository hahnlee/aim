//! Demand verification of mapped fs-verity pages. Fault lookup is signal-safe;
//! verification and VM changes run only after leaving the host signal handler.
use aim_storage::{
    fsverity::{Identity, Metadata},
    private_fd::PrivateFd,
};
use std::{
    io,
    os::fd::AsFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering},
    },
};

mod fault;
mod fork;
mod pages;
mod prepare;
mod ranges;

pub(super) use fault::prepare_debug_page;
pub use fault::{FaultIntent, fault_intent, prepare_user_range, resolve, resolve_jit};
pub use fork::ForkSnapshot;
pub use pages::{ComposedPages, Derivative, MappingCache, RewritePages, Source};
pub use prepare::{PreparedMapsGuard, mapping_view, prepare_enable};
pub use ranges::{
    clear, covered, discard_range, forget, moved_existing, note_protection, protect_range,
    replace_range, validate_protection,
};

const PAGE: u64 = 16384;
const SLOTS: usize = 4096;
const RETIRED: usize = usize::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}
impl Access {
    fn protection(self) -> i32 {
        match self {
            Self::Read => libc::PROT_READ,
            Self::Write => libc::PROT_WRITE,
            Self::Execute => libc::PROT_EXEC,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultResult {
    Unowned,
    Retry,
    Permission,
    Verified,
    Bus { address: u64 },
}
struct Mapping {
    generation: u64,
    base: u64,
    length: u64,
    offset: u64,
    logical_protection: i32,
    shared: bool,
    source: Arc<Source>,
    /// The source's identity, fixed for its open file: taken once, since
    /// every mapping change rereads all of them.
    identity: Identity,
    retired: AtomicBool,
    failed: AtomicBool,
    pending: AtomicBool,
    pending_gate: Mutex<bool>,
    pending_wake: std::sync::Condvar,
    operation: Mutex<Vec<PageState>>,
}
#[derive(Clone, Copy)]
struct PageState {
    ready: bool,
    protection: i32,
}
struct Slot {
    // Published before readers opens. A replacement in the same live slot
    // keeps the range. Reuse after retirement still needs the pinned check.
    base: AtomicU64,
    end: AtomicU64,
    readers: AtomicUsize,
    mapping: AtomicPtr<Mapping>,
}
impl Slot {
    const fn new() -> Self {
        Self {
            base: AtomicU64::new(0),
            end: AtomicU64::new(0),
            readers: AtomicUsize::new(RETIRED),
            mapping: AtomicPtr::new(std::ptr::null_mut()),
        }
    }
}
static REGISTRY: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
/// Slots at or above this index have never held a mapping (slots are taken
/// lowest first), and the number that hold one now: a page fault or a kernel
/// copy looks only at slots that can hold a mapping.
static HIGH: AtomicUsize = AtomicUsize::new(0);
static USED: AtomicUsize = AtomicUsize::new(0);
fn used_slots() -> &'static [Slot] {
    if USED.load(Ordering::Acquire) == 0 {
        return &[];
    }
    &REGISTRY[..HIGH.load(Ordering::Acquire)]
}
static WRITERS: Mutex<()> = Mutex::new(());
static MAPPINGS: Mutex<Vec<Registration>> = Mutex::new(Vec::new());
static LIFECYCLE: Mutex<()> = Mutex::new(());
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static VM_EPOCH: parking_lot::RwLock<()> = parking_lot::RwLock::new(());
static MEMBERSHIPS: Mutex<std::collections::BTreeSet<[u8; 36]>> =
    Mutex::new(std::collections::BTreeSet::new());
// Adding mappings cannot drop a coordinator membership. Invalidate on
// retirement or identity replacement, under the mappings lock.
static CHECK_RETIREMENTS: AtomicBool = AtomicBool::new(false);

pub fn publish_membership(
    identity: Identity,
    admission: aim_storage::verity_control::RemoteAdmission,
) -> io::Result<()> {
    let mut memberships = MEMBERSHIPS.lock().unwrap();
    let identity = identity.to_bytes();
    if !MAPPINGS.lock().unwrap().iter().any(|registration| {
        // SAFETY: the mappings lock pins the current registration.
        unsafe { &*registration.mapping }.identity.to_bytes() == identity
    }) {
        return admission.abort();
    }
    admission.published()?;
    memberships.insert(identity);
    Ok(())
}
pub fn tracked_identities() -> io::Result<std::collections::BTreeSet<[u8; 36]>> {
    Ok(MAPPINGS
        .lock()
        .unwrap()
        .iter()
        .map(|registration| unsafe { &*registration.mapping }.identity.to_bytes())
        .collect())
}
/// Restored VM owners join with the child's real coordinator process epoch
/// before the fork owner sends its ready acknowledgement.
pub fn restore_memberships() -> io::Result<()> {
    let tracked = tracked_identities()?;
    if tracked.is_empty() {
        return Ok(());
    }
    // The parent's fork lease makes the coordinator add this process to the
    // inodes at handoff; it only has to be registered.
    if crate::verity_client().is_none() {
        return Ok(());
    }
    MEMBERSHIPS.lock().unwrap().extend(tracked);
    Ok(())
}
pub fn reconcile_memberships() -> io::Result<()> {
    let Some(client) = crate::started_verity_client() else {
        return Ok(());
    };
    let mut memberships = MEMBERSHIPS.lock().unwrap();
    check_retirements(&CHECK_RETIREMENTS, || {
        let tracked = tracked_identities()?;
        let removed: Vec<_> = memberships.difference(&tracked).copied().collect();
        if !removed.is_empty() {
            client.unmap_many(removed.iter().copied())?;
            for identity in removed {
                memberships.remove(&identity);
            }
        }
        Ok(())
    })
}

// Serialized by MEMBERSHIPS. Clear before the snapshot so a simultaneous
// retirement or a failed coordinator request always schedules another pass.
fn check_retirements(
    pending: &AtomicBool,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !pending.swap(false, Ordering::AcqRel) {
        return Ok(());
    }
    check().inspect_err(|_| pending.store(true, Ordering::Release))
}

pub struct VmMutation {
    _guard: parking_lot::RwLockReadGuard<'static, ()>,
}
pub fn mutation() -> VmMutation {
    VmMutation {
        _guard: VM_EPOCH.read(),
    }
}
pub struct VmExclusive {
    _guard: parking_lot::RwLockWriteGuard<'static, ()>,
}
pub fn exclusive_mutation() -> VmExclusive {
    VmExclusive {
        _guard: VM_EPOCH.write(),
    }
}

pub fn retain(registration: Registration) {
    MAPPINGS.lock().unwrap().push(registration);
}
pub fn wait_pending(start: u64, length: u64) {
    let end = start.saturating_add(length);
    loop {
        let intent = used_slots().iter().enumerate().find_map(|(index, slot)| {
            let readers = slot.readers.load(Ordering::Acquire);
            // As in fault_intent, reject disjoint ranges before taking a
            // reader, then recheck the pinned mapping in case of slot reuse.
            if readers == RETIRED
                || start >= slot.end.load(Ordering::Relaxed)
                || end <= slot.base.load(Ordering::Relaxed)
            {
                return None;
            }
            if slot
                .readers
                .compare_exchange(readers, readers + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return None;
            }
            let mapping = slot.mapping.load(Ordering::Acquire);
            if !mapping.is_null() {
                let map = unsafe { &*mapping };
                if start < map.base + map.length
                    && map.base < end
                    && map.pending.load(Ordering::Acquire)
                {
                    return Some(FaultIntent {
                        slot: index,
                        mapping,
                        address: map.base,
                        access: Access::Read,
                        pending: true,
                    });
                }
            }
            slot.readers.fetch_sub(1, Ordering::Release);
            None
        });
        let Some(intent) = intent else {
            return;
        };
        let _ = resolve(&intent);
        drop(intent);
    }
}
pub fn failed_range(start: u64, length: u64) -> bool {
    MAPPINGS.lock().unwrap().iter().any(|registration| {
        let map = unsafe { &*registration.mapping };
        start < map.base + map.length
            && map.base < start.saturating_add(length)
            && map.failed.load(Ordering::Acquire)
    })
}
pub fn overlaps(start: u64, length: u64) -> bool {
    let end = start.saturating_add(length);
    MAPPINGS.lock().unwrap().iter().any(|registration| {
        let map = unsafe { &*registration.mapping };
        start < map.base + map.length && map.base < end
    })
}
fn overlaps_unlocked(mappings: &[Registration], start: u64, length: u64) -> bool {
    mappings.iter().any(|registration| {
        let map = unsafe { &*registration.mapping };
        start < map.base + map.length && map.base < start.saturating_add(length)
    })
}
pub fn remap(
    start: u64,
    old_length: u64,
    new: u64,
    new_length: u64,
    keep_old: bool,
    operation: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let mut mappings = MAPPINGS.lock().unwrap();
    let Some(index) = mappings.iter().position(|registration| {
        let map = unsafe { &*registration.mapping };
        map.base == start && map.length == old_length
    }) else {
        return Ok(false);
    };
    if new != start && overlaps_unlocked(&mappings, new, new_length) {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    if keep_old && new == start {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let map = unsafe { &*mappings[index].mapping };
    let source = map.source.clone();
    let offset = map.offset;
    let shared = map.shared;
    let pages = map.operation.lock().unwrap().clone();
    let protection = pages.last().map_or(libc::PROT_READ, |page| page.protection);
    let mut registration = mappings.remove(index);
    registration.retire();
    if let Err(error) = operation() {
        let restored = register_inner(start, old_length, offset, protection, shared, source)?;
        *unsafe { &*restored.mapping }.operation.lock().unwrap() = pages;
        mappings.push(restored);
        return Err(error);
    }
    let next = register_inner(new, new_length, offset, protection, shared, source.clone())?;
    {
        let mut state = unsafe { &*next.mapping }.operation.lock().unwrap();
        let count = state.len().min(pages.len());
        state[..count].copy_from_slice(&pages[..count]);
    }
    mappings.push(next);
    if keep_old {
        let old = register_inner(start, old_length, offset, protection, shared, source)?;
        mappings.push(old);
    }
    Ok(true)
}

pub struct Registration {
    slot: usize,
    mapping: *mut Mapping,
}
unsafe impl Send for Registration {}
impl Registration {
    /// Discard verified residency after a mapping-owned invalidation. The next
    /// access must authenticate backing bytes again, including private COW.
    pub fn discard(&self, start: u64, length: u64) -> io::Result<()> {
        if start % PAGE != 0 || length % PAGE != 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let map = unsafe { &*self.mapping };
        if start < map.base
            || start
                .checked_add(length)
                .is_none_or(|end| end > map.base + map.length)
        {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut ready = map.operation.lock().unwrap();
        if map.retired.load(Ordering::Acquire) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // Replace only caller-owned pages with inaccessible empty reservations.
        let fresh = unsafe {
            libc::mmap(
                start as *mut _,
                length as usize,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if fresh == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        for at in (start..start + length).step_by(PAGE as usize) {
            map.source
                .cache
                .evict(&map.source, map.offset + at - map.base)?;
            ready[((at - map.base) / PAGE) as usize].ready = false;
        }
        Ok(())
    }
    /// Retire lookup first; outstanding fault intents retain the mapping until
    /// their safe trampoline completes. VM unmap must follow this barrier.
    pub fn retire(&mut self) {
        if self.mapping.is_null() {
            return;
        }
        let _writer = WRITERS.lock().unwrap();
        let slot = &REGISTRY[self.slot];
        unsafe {
            (*self.mapping).retired.store(true, Ordering::Release);
        }
        loop {
            if slot
                .readers
                .compare_exchange(0, RETIRED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            std::thread::yield_now();
        }
        slot.mapping.store(std::ptr::null_mut(), Ordering::Release);
        CHECK_RETIREMENTS.store(true, Ordering::Release);
        USED.fetch_sub(1, Ordering::Release);
        unsafe {
            drop(Box::from_raw(self.mapping));
        }
        self.mapping = std::ptr::null_mut();
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.retire();
    }
}

/// The caller owns a PROT_NONE reservation. A successful registration does not
/// publish or enable fs-verity; cross-process ENABLE coordination is separate.
pub fn register_segment(
    base: u64,
    length: u64,
    offset: u64,
    file_bytes: u64,
    protection: i32,
    source: Arc<Source>,
) -> io::Result<()> {
    if file_bytes > length {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // Source extent carries the authenticated segment's file boundary.
    if source.extent != Some((offset, offset + file_bytes)) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let registration = register(base, length, offset, protection, false, source)?;
    retain(registration);
    Ok(())
}
pub fn register_composed(base: u64, source: Source, pages: Arc<ComposedPages>) -> io::Result<()> {
    let length = pages.length;
    let source = Arc::new(source.with_composed(pages.clone())?);
    let registration = register(base, length, 0, libc::PROT_NONE, false, source)?;
    for (state, &protection) in unsafe { &*registration.mapping }
        .operation
        .lock()
        .unwrap()
        .iter_mut()
        .zip(&pages.protections)
    {
        state.protection = protection;
    }
    retain(registration);
    Ok(())
}
pub fn track_existing(
    base: u64,
    length: u64,
    offset: u64,
    protection: i32,
    shared: bool,
    source: Arc<Source>,
) -> io::Result<()> {
    let registration = register(base, length, offset, protection, shared, source)?;
    {
        let map = unsafe { &*registration.mapping };
        for page in map.operation.lock().unwrap().iter_mut() {
            page.ready = true;
        }
    }
    retain(registration);
    Ok(())
}
pub fn register(
    base: u64,
    length: u64,
    offset: u64,
    protection: i32,
    shared: bool,
    source: Arc<Source>,
) -> io::Result<Registration> {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    register_inner(base, length, offset, protection, shared, source)
}
fn register_inner(
    base: u64,
    length: u64,
    offset: u64,
    protection: i32,
    shared: bool,
    source: Arc<Source>,
) -> io::Result<Registration> {
    if base % PAGE != 0
        || length == 0
        || length % PAGE != 0
        || offset % PAGE != 0
        || base.checked_add(length).is_none()
        || offset.checked_add(length).is_none()
    {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if source.proof.is_some() && shared && protection & libc::PROT_WRITE != 0 {
        return Err(io::Error::from_raw_os_error(libc::EACCES));
    }
    let _writer = WRITERS.lock().unwrap();
    for slot in &REGISTRY[..HIGH.load(Ordering::Acquire)] {
        let ptr = slot.mapping.load(Ordering::Acquire);
        if !ptr.is_null() {
            let map = unsafe { &*ptr };
            if base < map.base + map.length && map.base < base + length {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
        }
    }
    let slot = REGISTRY
        .iter()
        .position(|slot| slot.mapping.load(Ordering::Acquire).is_null())
        .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))?;
    let identity = source.identity()?;
    let mapping = Box::into_raw(Box::new(Mapping {
        generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        base,
        length,
        offset,
        logical_protection: protection,
        shared,
        source,
        identity,
        retired: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        pending: AtomicBool::new(false),
        pending_gate: Mutex::new(false),
        pending_wake: std::sync::Condvar::new(),
        operation: Mutex::new(vec![
            PageState {
                ready: false,
                protection
            };
            (length / PAGE) as usize
        ]),
    }));
    REGISTRY[slot].base.store(base, Ordering::Relaxed);
    REGISTRY[slot].end.store(base + length, Ordering::Relaxed);
    REGISTRY[slot].mapping.store(mapping, Ordering::Release);
    REGISTRY[slot].readers.store(0, Ordering::Release);
    HIGH.fetch_max(slot + 1, Ordering::Release);
    USED.fetch_add(1, Ordering::Release);
    Ok(Registration { slot, mapping })
}

#[cfg(test)]
mod tests;
