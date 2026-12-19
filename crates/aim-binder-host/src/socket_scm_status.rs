//! A daemon-wide negative answer only. An active carrier or reactor failure
//! requires the ordinary retirement barrier, including its error handling.
use crate::mach::{self, Port};
use std::sync::{
    LazyLock,
    atomic::{AtomicU32, Ordering},
};

const PAGE: u64 = 16384;
const ACTIVE: u32 = 1;
const FAILED: u32 = 2;

static OWNER: LazyLock<Option<(Port, &'static AtomicU32)>> = LazyLock::new(|| {
    let (writer, addr) = mach::new_shared_memory(PAGE).ok()?;
    mach::release_send(writer);
    let Ok(reader) = mach::share_read_only(addr, PAGE) else {
        mach::unmap(addr, PAGE);
        return None;
    };
    // The registry owns this zero-filled page and read-only right for its lifetime.
    Some((reader, unsafe { &*(addr as *const AtomicU32) }))
});

pub(crate) fn rights() -> Vec<(Port, u32)> {
    OWNER
        .iter()
        .map(|(port, _)| (*port, mach::COPY_SEND))
        .collect()
}

// Only the registry lock holder changes ACTIVE. A concurrent reactor
// failure is permanent and must survive the last backing's removal.
pub(super) fn active() {
    if let Some((_, word)) = *OWNER {
        word.fetch_or(ACTIVE, Ordering::Release);
    }
}
pub(super) fn empty() {
    if let Some((_, word)) = *OWNER {
        word.fetch_and(!ACTIVE, Ordering::Release);
    }
}
pub(super) fn failed() {
    if let Some((_, word)) = *OWNER {
        word.fetch_or(FAILED, Ordering::Release);
    }
}

pub(crate) struct View(u64);
impl View {
    pub(crate) fn map(port: Port) -> Option<Self> {
        mach::map_shared_reader(port, PAGE).ok().map(Self)
    }
    pub(crate) fn empty(&self) -> bool {
        // The read-only mapping remains live until this view is dropped.
        unsafe { &*(self.0 as *const AtomicU32) }.load(Ordering::Acquire) == 0
    }
}
impl Drop for View {
    fn drop(&mut self) {
        mach::unmap(self.0, PAGE);
    }
}

#[test]
fn reactor_failure_survives_last_close() {
    const MARKER: &str = "SOCKET_STATUS_FAILURE_EXECUTED";
    if super::tests::isolated_exec_fixture(
        "socket_scm::status::reactor_failure_survives_last_close",
        MARKER,
    ) {
        return;
    }
    let view = View::map(rights()[0].0).unwrap();
    assert!(view.empty());
    // Even the maximum mapping protection must exclude writes.
    assert_eq!(
        unsafe {
            libc::mprotect(
                view.0 as *mut _,
                PAGE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        },
        -1
    );
    active();
    failed();
    empty();
    assert!(!view.empty());
    println!("{MARKER}");
}
