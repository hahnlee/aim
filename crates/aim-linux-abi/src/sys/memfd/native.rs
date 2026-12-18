//! The guest descriptor is the transferable endpoint. Only the daemon
//! resolves it to inode metadata and the shared open file description.
use super::*;
use aim_binder_host::{
    memfd::open::{Header, MAGIC, Position},
    wire,
};
use std::{
    os::fd::{IntoRawFd, OwnedFd},
    sync::{Arc, atomic::Ordering::SeqCst},
};

pub struct Mapping<T>(*mut T);
// The shared fields mutated after publication are atomic.
unsafe impl<T: Sync> Send for Mapping<T> {}
unsafe impl<T: Sync> Sync for Mapping<T> {}
impl<T> std::ops::Deref for Mapping<T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.0 }
    }
}
impl<T> Drop for Mapping<T> {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.cast(), PAGE as usize) };
    }
}
fn map<T>(fd: OwnedFd) -> Result<Mapping<T>, i32> {
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(errno::last());
    }
    Ok(Mapping(p.cast()))
}
pub struct Open {
    pub inode: Arc<Mapping<Header>>,
    pub pos: Mapping<Position>,
}
impl Open {
    pub fn key(&self) -> Key {
        (0x41494d, self.inode.id)
    }
    pub fn name(&self) -> String {
        let n = &self.inode.name;
        String::from_utf8_lossy(&n[..n.iter().position(|&b| b == 0).unwrap_or(n.len())])
            .into_owned()
    }
    pub fn access(&self) -> i32 {
        self.pos.access as i32
    }
    pub fn stat(&self) -> libc::stat {
        let mut s: libc::stat = unsafe { std::mem::zeroed() };
        s.st_dev = self.key().0 as _;
        s.st_ino = self.key().1;
        s.st_uid = self.inode.uid;
        s.st_gid = self.inode.gid;
        s.st_mode = libc::S_IFREG | self.inode.mode.load(SeqCst) as u16;
        s.st_size = self.inode.len.load(SeqCst) as _;
        s.st_flags = MARK;
        s.st_blksize = PAGE as _;
        s
    }
    pub fn seek(&self, n: i64, how: i32) -> i64 {
        let _g = match state_lock() {
            Ok(g) => g,
            Err(e) => return e,
        };
        let end = self.inode.len.load(SeqCst) as i64;
        let v = match how {
            0 => Some(n),
            1 => self.pos.offset.load(SeqCst).checked_add(n),
            2 => end.checked_add(n),
            3 | 4 if n >= end => return -(libc::ENXIO as i64),
            3 => Some(n),
            4 if n >= 0 => Some(end),
            _ => None,
        };
        let Some(at) = v.filter(|v| *v >= 0) else {
            return -(EINVAL as i64);
        };
        self.pos.offset.store(at, SeqCst);
        at
    }
}
pub fn get(fd: i32) -> Option<Arc<Open>> {
    if let Some(Kind::Memory(o)) = fdtab::get(fd) {
        Some(o)
    } else {
        None
    }
}
fn unpack(fds: &mut Vec<OwnedFd>) -> Result<Arc<Open>, i32> {
    let pos = map(fds.pop().ok_or(wire::EPROTO)?)?;
    let inode = Arc::new(map::<Header>(fds.pop().ok_or(wire::EPROTO)?)?);
    if inode.magic != MAGIC {
        return Err(wire::EPROTO);
    }
    Ok(Arc::new(Open { inode, pos }))
}
pub fn resolve(fd: i32) -> Result<Arc<Open>, i32> {
    let mut fds = super::super::binder::memfd_open(wire::MEMFD_RESOLVE, Some(fd), vec![])?;
    unpack(&mut fds)
}
pub fn open(source: Option<i32>, data: Vec<u8>, cloexec: bool) -> i64 {
    let id = if source.is_some() {
        wire::MEMFD_REOPEN
    } else {
        wire::MEMFD_CREATE
    };
    let result = (|| {
        let mut fds = super::super::binder::memfd_open(id, source, data)?;
        let o = unpack(&mut fds)?;
        let token = fds.pop().ok_or(wire::EPROTO)?;
        let fd = token.as_raw_fd();
        fdtab::set_flags(fd, false, cloexec);
        fdtab::insert(fd, Kind::Memory(o));
        if let Err(e) = fdtab::publish_guest(fd) {
            fdtab::on_close(fd);
            return Err(e);
        }
        Ok(token.into_raw_fd())
    })();
    result.map_or_else(|e: i32| -(e as i64), i64::from)
}
pub fn viewer(h: &Header, range: Option<(u64, u64)>) -> Result<(), i32> {
    let me = std::process::id() as i32;
    // Prefer the current record even when an earlier slot became free.
    let owned = h.viewers.iter().find(|v| v.pid.load(SeqCst) == me);
    for slot in owned.into_iter().chain(&h.viewers) {
        let pid = slot.pid.load(SeqCst);
        if pid != me
            && (range.is_none()
                || pid != 0 && alive(pid)
                || slot.pid.compare_exchange(pid, me, SeqCst, SeqCst).is_err())
        {
            continue;
        }
        if let Some((base, len)) = range {
            slot.base.store(base, SeqCst);
            slot.len.store(len, SeqCst);
        } else {
            slot.pid.store(0, SeqCst);
        }
        return Ok(());
    }
    if range.is_some() {
        Err(errno::ENOMEM)
    } else {
        Ok(())
    }
}

pub fn allocate(fd: i32, o: &Open, mode: u64, off: u64, end: u64) -> i64 {
    let _lock = match state_lock() {
        Ok(g) => g,
        Err(e) => return e,
    };
    let size = o.inode.len.load(SeqCst);
    let k = o.key();
    if mode == 3 && write_sealed(fd) {
        return -(EPERM as i64);
    }
    if mode == 0 && resize_sealed(fd, end.max(size)) {
        return -(EPERM as i64);
    }
    let _guard = RECLAIM.lock().unwrap();
    let limit = if mode == 3 { end.min(size) } else { end };
    if off < limit {
        let (base, _) = match convert(k, Some(fd), limit) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if mode == 3 {
            // RECLAIM pins the writable source through the complete hole.
            unsafe { std::ptr::write_bytes((base + off) as *mut u8, 0, (limit - off) as usize) };
        }
    }
    if mode == 0 && end > size {
        o.inode.len.store(end, SeqCst);
        if let Err(e) = eof::resized(k, fd, end) {
            return -(e as i64);
        }
    }
    0
}
