//! Anonymous ashmem VM objects for native producers and the Linux ABI.
use aim_storage::{kernfs::ProcessLock, shm};
use std::{
    fs::File,
    io,
    os::fd::AsRawFd,
    sync::atomic::{
        AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
};
const PREFIX: &str = "aimash";
const PAGE: u64 = 16384;
const BANK: usize = 65536;
const META: u64 = 9 * PAGE;
/// A region's state besides its size.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub size: u64,
    pub prot: u32,
    pub mapped: bool,
    /// Unpinned page ranges, inclusive, sorted and disjoint.
    pub unpinned: Vec<(u64, u64)>,
    pub name: Vec<u8>,
}

impl State {
    /// "size prot mapped [start-end ...]\nname".
    pub fn encode(&self) -> Vec<u8> {
        let ranges: Vec<String> = self
            .unpinned
            .iter()
            .map(|(a, b)| format!(" {a}-{b}"))
            .collect();
        let mut v = format!(
            "{} {} {}{}\n",
            self.size,
            self.prot,
            self.mapped as u8,
            ranges.concat()
        )
        .into_bytes();
        v.extend_from_slice(&self.name);
        v
    }

    pub fn decode(b: &[u8]) -> Option<State> {
        let nl = b.iter().position(|&c| c == b'\n')?;
        let head = std::str::from_utf8(&b[..nl]).ok()?;
        let mut w = head.split(' ');
        let size = w.next()?.parse().ok()?;
        let prot = w.next()?.parse().ok()?;
        let mapped = w.next()? == "1";
        let unpinned = w
            .map(|r| {
                let (a, b) = r.split_once('-')?;
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .collect::<Option<_>>()?;
        Some(State {
            size,
            prot,
            mapped,
            unpinned,
            name: b[nl + 1..].to_vec(),
        })
    }
}

impl Default for State {
    fn default() -> State {
        State {
            size: 0,
            prot: 7,
            mapped: false,
            unpinned: Vec::new(),
            name: Vec::new(),
        }
    }
}

#[repr(C)]
struct Header {
    lock: ProcessLock,
    position: AtomicU64,
    active: AtomicU64,
    banks: [std::cell::UnsafeCell<[u8; BANK]>; 2],
}
const _: () = assert!(size_of::<Header>() <= META as usize);
pub struct Region {
    view: shm::View,
    capacity: u64,
}
// SAFETY: the control pages are read and written under the header's lock,
// which any process and thread may take.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}
fn invalid() -> io::Error {
    io::Error::from_raw_os_error(libc::EINVAL)
}
impl Region {
    pub fn open(fd: i32) -> io::Result<Self> {
        let mut st = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        identity(fd, &st).ok_or_else(invalid)?;
        let capacity = st.st_size as u64 - META;
        let view = shm::View::map(fd, capacity, META as usize)?;
        Ok(Self { view, capacity })
    }
    fn header(&self) -> &Header {
        // The trailer is page aligned, zero-initialized, and outside guest mappings.
        unsafe { &*self.view.ptr().cast::<Header>() }
    }
    pub fn access<T>(
        &self,
        change: impl FnOnce(&mut State, &mut u64) -> io::Result<T>,
    ) -> io::Result<T> {
        let h = self.header();
        let _guard = h.lock.lock()?;
        let word = h.active.load(Acquire);
        let index = (word & 1) as usize;
        let len = (word >> 1) as usize;
        if len > BANK {
            return Err(invalid());
        }
        let bytes = unsafe { std::slice::from_raw_parts(h.banks[index].get().cast::<u8>(), len) };
        let mut state = if word == 0 {
            State::default()
        } else {
            State::decode(bytes).ok_or_else(invalid)?
        };
        if state.size > self.capacity {
            return Err(invalid());
        }
        let mut position = h.position.load(Relaxed);
        let before = state.clone();
        let result = change(&mut state, &mut position)?;
        if state.size > self.capacity {
            return Err(io::Error::from_raw_os_error(libc::ENOMEM));
        }
        if state != before {
            let encoded = state.encode();
            if encoded.len() > BANK {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            let next = 1 - index;
            unsafe {
                h.banks[next]
                    .get()
                    .cast::<u8>()
                    .copy_from_nonoverlapping(encoded.as_ptr(), encoded.len());
            }
            h.active
                .store((encoded.len() as u64) << 1 | next as u64, Release);
        }
        h.position.store(position, Relaxed);
        Ok(result)
    }
    pub fn state(&self) -> io::Result<State> {
        self.access(|s, _| Ok(s.clone()))
    }
}
/// The id of the region behind `fd`, whose host stat is `st`.
pub fn identity(fd: i32, st: &libc::stat) -> Option<u64> {
    if st.st_mode & libc::S_IFMT != 0 || st.st_size < META as i64 {
        return None;
    }
    shm::identity(fd, PREFIX)
}
/// Darwin fixes the size at creation. Only pages touched after SET_SIZE
/// consume physical memory. Linux pin ranges use 32-bit byte offsets.
pub fn create() -> io::Result<File> {
    shm::create(PREFIX, (1u64 << 32) + META)
}
pub fn read_only_region(name: &[u8], size: u64) -> io::Result<File> {
    let capacity = size
        .checked_next_multiple_of(PAGE)
        .and_then(|v| v.checked_add(META))
        .ok_or_else(invalid)?;
    let file = shm::create(PREFIX, capacity)?;
    Region::open(file.as_raw_fd())?.access(|s, _| {
        s.size = size;
        s.name = name.to_vec();
        s.mapped = true;
        s.prot = libc::PROT_READ as u32;
        Ok(())
    })?;
    Ok(file)
}
pub fn immutable_blob(bytes: &[u8]) -> io::Result<File> {
    let file = read_only_region(b"Parcel Blob", bytes.len() as u64)?;
    if !bytes.is_empty() {
        let data = shm::View::map(file.as_raw_fd(), 0, bytes.len())?;
        unsafe {
            data.ptr()
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        }
    }
    Ok(file)
}
