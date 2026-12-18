//! Kernel-owned descriptor lifetime. The ABI registrar owns allocation/fork
//! serialization and visibility; callbacks alone are not a raw syscall gate.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    sync::{Arc, OnceLock},
};
pub trait AllocationGuard {}
/// enter must cover host allocation through adoption and close through closed.
/// The guard need not be reentrant: adapters must not allocate another private
/// wrapper inside adopt/closed, and producers must not nest allocate helpers.
pub trait Registrar: Send + Sync {
    fn enter(&self) -> Box<dyn AllocationGuard>;
    /// Consumes the actual fd, relocates/hides it, and rolls back on failure.
    fn adopt(&self, descriptor: OwnedFd) -> io::Result<OwnedFd>;
    /// Called under enter's guard just before the descriptor closes: once
    /// closed, its number can be reallocated and registered again.
    fn closing(&self, descriptor: RawFd);
    /// Called only after the actual descriptor has closed, under enter's guard.
    fn closed(&self, descriptor: RawFd);
}
static REGISTRAR: OnceLock<Arc<dyn Registrar>> = OnceLock::new();
/// ABI startup must install before any guest-private allocation. Earlier
/// native descriptors deliberately retain their native lifetime semantics.
pub fn install(registrar: Arc<dyn Registrar>) -> Result<(), Arc<dyn Registrar>> {
    REGISTRAR.set(registrar)
}
pub struct PrivateFd {
    descriptor: Option<OwnedFd>,
    registrar: Option<Arc<dyn Registrar>>,
}
/// Receive a nonblocking kernel allocation batch under one registration guard.
/// The caller waits for readiness before entering; it must not block here.
pub fn receive_allocations<T>(
    create: impl FnOnce() -> io::Result<(T, Vec<OwnedFd>)>,
) -> io::Result<(T, Vec<PrivateFd>)> {
    let registrar = REGISTRAR.get().cloned();
    let guard = registrar.as_ref().map(|owner| owner.enter());
    let (value, descriptors) = create()?;
    let mut private = Vec::with_capacity(descriptors.len());
    let mut descriptors = descriptors.into_iter();
    while let Some(descriptor) = descriptors.next() {
        let descriptor = match &registrar {
            Some(owner) => match owner.adopt(descriptor) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    drop(descriptors);
                    drop(guard);
                    drop(private);
                    return Err(error);
                }
            },
            None => descriptor,
        };
        private.push(PrivateFd {
            descriptor: Some(descriptor),
            registrar: registrar.clone(),
        });
    }
    drop(guard);
    Ok((value, private))
}
impl PrivateFd {
    pub fn allocate(create: impl FnOnce() -> io::Result<OwnedFd>) -> io::Result<Self> {
        let registrar = REGISTRAR.get().cloned();
        let descriptor = if let Some(registrar) = &registrar {
            let _guard = registrar.enter();
            registrar.adopt(create()?)?
        } else {
            create()?
        };
        Ok(Self {
            descriptor: Some(descriptor),
            registrar,
        })
    }
    /// Existing carriers must already have authenticated ownership. This does
    /// not claim to guard a prior host allocation performed by another caller.
    pub fn adopt(descriptor: OwnedFd) -> io::Result<Self> {
        Self::allocate(|| Ok(descriptor))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Self::allocate(|| {
            let fd = unsafe { libc::fcntl(self.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(fd) })
            }
        })
    }
    /// Plain extraction is allowed only for native descriptors that have never
    /// acquired a hidden role. Registered carriers retain this wrapper.
    pub fn into_fd(mut self) -> io::Result<OwnedFd> {
        if self.registrar.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        Ok(self.descriptor.take().unwrap())
    }
}
impl AsFd for PrivateFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.descriptor.as_ref().unwrap().as_fd()
    }
}
impl AsRawFd for PrivateFd {
    fn as_raw_fd(&self) -> RawFd {
        self.as_fd().as_raw_fd()
    }
}
impl Drop for PrivateFd {
    fn drop(&mut self) {
        if let Some(descriptor) = self.descriptor.take() {
            if let Some(registrar) = &self.registrar {
                let _guard = registrar.enter();
                let fd = descriptor.as_raw_fd();
                registrar.closing(fd);
                drop(descriptor);
                registrar.closed(fd);
            } else {
                drop(descriptor);
            }
        }
    }
}
/// File I/O borrows the wrapped open description without detaching its role.
pub struct PrivateFile {
    descriptor: PrivateFd,
}
impl PrivateFile {
    /// Preserve an already registered private descriptor without reallocating.
    pub fn from_private_fd(descriptor: PrivateFd) -> Self {
        Self { descriptor }
    }
    pub fn allocate(create: impl FnOnce() -> io::Result<File>) -> io::Result<Self> {
        Ok(Self {
            descriptor: PrivateFd::allocate(|| Ok(create()?.into()))?,
        })
    }
    pub fn adopt(file: File) -> io::Result<Self> {
        Self::allocate(|| Ok(file))
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            descriptor: self.descriptor.try_clone()?,
        })
    }
    pub fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.borrowed_file().metadata()
    }
    pub(crate) fn set_len(&self, len: u64) -> io::Result<()> {
        self.borrowed_file().set_len(len)
    }
    pub fn sync_all(&self) -> io::Result<()> {
        if unsafe { libc::fsync(self.as_raw_fd()) } < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    pub fn into_private_fd(self) -> PrivateFd {
        self.descriptor
    }
    pub fn into_file(self) -> io::Result<File> {
        Ok(File::from(self.descriptor.into_fd()?))
    }
    fn borrowed_file(&self) -> std::mem::ManuallyDrop<File> {
        std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(self.as_raw_fd()) })
    }
}
impl AsFd for PrivateFile {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }
}
impl AsRawFd for PrivateFile {
    fn as_raw_fd(&self) -> RawFd {
        self.descriptor.as_raw_fd()
    }
}
impl std::os::unix::fs::FileExt for PrivateFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.borrowed_file().read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        self.borrowed_file().write_at(buf, offset)
    }
}
impl Read for PrivateFile {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.borrowed_file().read(bytes)
    }
}
impl Write for PrivateFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.borrowed_file().write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.borrowed_file().flush()
    }
}
impl Seek for PrivateFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.borrowed_file().seek(from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    static GATE: Mutex<()> = Mutex::new(());
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static EVENTS: Mutex<Vec<(char, i32)>> = Mutex::new(Vec::new());
    struct Guard {
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl AllocationGuard for Guard {}
    impl Drop for Guard {
        fn drop(&mut self) {
            ENTERED.store(false, Ordering::SeqCst);
        }
    }
    struct Roles;
    impl Registrar for Roles {
        fn enter(&self) -> Box<dyn AllocationGuard> {
            let guard = GATE.lock().unwrap();
            assert!(!ENTERED.swap(true, Ordering::SeqCst));
            Box::new(Guard { _guard: guard })
        }
        fn adopt(&self, fd: OwnedFd) -> io::Result<OwnedFd> {
            assert!(ENTERED.load(Ordering::SeqCst));
            let copied = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) };
            if copied < 0 {
                return Err(io::Error::last_os_error());
            }
            drop(fd);
            EVENTS.lock().unwrap().push(('h', copied));
            Ok(unsafe { OwnedFd::from_raw_fd(copied) })
        }
        fn closing(&self, fd: i32) {
            assert!(ENTERED.load(Ordering::SeqCst));
            assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0);
            EVENTS.lock().unwrap().push(('u', fd));
        }
        fn closed(&self, fd: i32) {
            assert!(ENTERED.load(Ordering::SeqCst));
            assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
            EVENTS.lock().unwrap().push(('c', fd));
        }
    }
    #[test]
    fn registered_descriptor_lifecycle_runs_in_isolated_process() {
        const MARKER: &str = "private-fd-isolated-fixture";
        if !std::env::args().any(|arg| arg == MARKER) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "private_fd::tests::registered_descriptor_lifecycle_runs_in_isolated_process",
                    "--skip",
                    MARKER,
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("PRIVATE_FD_OWNER_EXECUTED"),
                "isolated fixture did not execute: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        // A descriptor allocated before registration remains a native owner;
        // ABI startup must install before it opens any guest-private storage.
        let native =
            PrivateFile::allocate(|| File::open(std::env::current_exe().unwrap())).unwrap();
        assert!(install(Arc::new(Roles)).is_ok());
        assert!(install(Arc::new(Roles)).is_err());
        let fd = PrivateFd::allocate(|| {
            assert!(ENTERED.load(Ordering::SeqCst));
            let raw =
                unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
            if raw < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(unsafe { OwnedFd::from_raw_fd(raw) })
            }
        })
        .unwrap();
        let alias = fd.try_clone().unwrap();
        let first = fd.as_raw_fd();
        let second = alias.as_raw_fd();
        assert_ne!(first, second);
        drop(fd);
        assert_eq!(
            unsafe { libc::fcntl(second, libc::F_GETFD) },
            libc::FD_CLOEXEC
        );
        assert_eq!(
            alias.into_fd().err().unwrap().raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(
            EVENTS.lock().unwrap().as_slice(),
            &[
                ('h', first),
                ('h', second),
                ('u', first),
                ('c', first),
                ('u', second),
                ('c', second)
            ]
        );
        let descriptor = native.into_file().unwrap();
        drop(descriptor);
        let path = std::env::temp_dir().join(format!("aim-private-file-{}", std::process::id()));
        let mut file = PrivateFile::allocate(|| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
        })
        .unwrap();
        file.write_all(b"actual private data").unwrap();
        file.sync_all().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"actual private data");
        let filefd = file.as_raw_fd();
        drop(file);
        assert!(EVENTS.lock().unwrap().contains(&('c', filefd)));
        std::fs::remove_file(path).unwrap();
        let directory =
            std::env::temp_dir().join(format!("aim-private-writer-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let source = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.join("source"))
            .unwrap();
        let inode =
            crate::inode_lease::Inode::open(&directory.join("locks"), source.as_fd()).unwrap();
        let writer = inode.admission().unwrap().writer().unwrap();
        let alias = writer.try_clone().unwrap();
        drop(writer);
        assert_eq!(
            inode
                .admission()
                .unwrap()
                .exclusive()
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EBUSY)
        );
        let carrier = alias.into_private_fd();
        let writer = inode.adopt_private_writer(carrier).unwrap();
        assert_eq!(
            inode
                .admission()
                .unwrap()
                .exclusive()
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EBUSY)
        );
        drop(writer);
        assert!(inode.admission().unwrap().exclusive().is_ok());
        drop(inode);
        drop(source);
        std::fs::remove_dir_all(directory).unwrap();
        assert!(!ENTERED.load(Ordering::SeqCst));
        let (tag, received) = receive_allocations(|| {
            assert!(ENTERED.load(Ordering::SeqCst));
            let mut descriptors = Vec::new();
            for _ in 0..2 {
                let raw =
                    unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
                if raw < 0 {
                    return Err(io::Error::last_os_error());
                }
                descriptors.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
            Ok((17, descriptors))
        })
        .unwrap();
        assert_eq!(tag, 17);
        assert_eq!(received.len(), 2);
        let slots = received.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
        drop(received);
        for slot in slots {
            assert!(EVENTS.lock().unwrap().contains(&('c', slot)));
        }
        println!("PRIVATE_FD_OWNER_EXECUTED");
    }
}

pub(crate) fn pipe() -> io::Result<(PrivateFd, PrivateFd)> {
    let (_, mut fds) = receive_allocations(|| {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let fds = fds
            .into_iter()
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
            .collect::<Vec<_>>();
        for fd in &fds {
            if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0
                || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(((), fds))
    })?;
    let write = fds.pop().unwrap();
    let read = fds.pop().unwrap();
    Ok((read, write))
}
