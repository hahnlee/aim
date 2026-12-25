//! The lock of each pipe's writers, which the kernel's `pipe->mutex` is on
//! Linux: in shared memory of every process of this user. Pipes whose
//! identities fall together share one.

use std::io;
use std::sync::OnceLock;

use crate::kernfs::{InodeLock, ProcessLock};
use crate::shm::View;

/// The layout's version is in the name.
const NAME: &std::ffi::CStr = c"/aim-pipe-1";
const LOCKS: usize = 1 << u8::BITS;

#[repr(C, align(64))]
struct Slot(ProcessLock);

struct Locks(View);

// SAFETY: the mapping lasts as long as the value and holds only atomics.
unsafe impl Send for Locks {}
unsafe impl Sync for Locks {}

/// The lock of the pipe or FIFO that fstat finds on `device` as `inode`.
pub fn index(device: i32, inode: u64) -> u8 {
    ((inode ^ device as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 56) as u8
}

/// Takes lock `index`. The holder must not wait.
pub fn lock(index: u8) -> io::Result<InodeLock<'static>> {
    static TABLE: OnceLock<Locks> = OnceLock::new();
    let locks = match TABLE.get() {
        Some(locks) => locks,
        None => {
            let view = View::named(NAME, LOCKS * size_of::<Slot>())?;
            TABLE.get_or_init(|| Locks(view))
        }
    };
    // SAFETY: the mapping holds LOCKS slots.
    let slot = unsafe { &*locks.0.ptr().cast::<Slot>().add(index as usize) };
    slot.0.lock()
}
