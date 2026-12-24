//! Namespace-wide cyclic task IDs, as in Linux's alloc_pid (pid_namespaces(7)).
//! Darwin assigns process IDs below 100000, including future children, so that
//! range is reserved. Pthread IDs use the rest of Linux's 64-bit PID_MAX_LIMIT;
//! both kinds are strictly below the same /proc/sys/kernel/pid_max.
//! The sparse by-pid table retains each TID's owning process incarnation. A
//! killed process's reservations can be reclaimed without trusting a reused PID.
//! Without a by-pid table, the host process itself is the task namespace.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering::SeqCst},
};

use aim_storage::{private_fd::PrivateFile, process_namespace::ProcessIdentity};

pub(in crate::sys) const PID_MAX: i32 = 1 << 22;
const FIRST: i32 = 100000;
const RECORD: u64 = 24;
const HEADER: u64 = 8;
/// In a record's pid while that process fills it in: no owner yet, and not free.
const CLAIMED: u64 = 1 << 63;

#[repr(C)]
struct Record {
    pid: AtomicU64,
    seconds: AtomicU64,
    microseconds: AtomicU64,
}
impl Record {
    fn get(&self) -> ProcessIdentity {
        let pid = self.pid.load(SeqCst);
        let seconds = self.seconds.load(SeqCst);
        let microseconds = self.microseconds.load(SeqCst);
        ProcessIdentity {
            host_pid: if self.pid.load(SeqCst) == pid {
                i32::try_from(pid).unwrap_or(0)
            } else {
                0
            },
            start_seconds: seconds,
            start_microseconds: microseconds,
        }
    }
    /// Gives the record to `owner` if its pid still is `from`.
    fn claim(&self, from: u64, owner: ProcessIdentity) -> bool {
        let pid = owner.host_pid as u64;
        if self
            .pid
            .compare_exchange(from, CLAIMED | pid, SeqCst, SeqCst)
            .is_err()
        {
            return false;
        }
        // Publish the owner last. A reader racing release or allocation may
        // observe no owner; it must never pair a new PID with old start times.
        self.seconds.store(owner.start_seconds, SeqCst);
        self.microseconds.store(owner.start_microseconds, SeqCst);
        self.pid.store(pid, SeqCst);
        true
    }
    /// The pid to claim the record from: 0 if it is free, its owner's if
    /// that is dead. None while a live process has it.
    fn available(&self) -> io::Result<Option<u64>> {
        let pid = self.pid.load(SeqCst);
        let taken = if pid & CLAIMED != 0 {
            match ProcessIdentity::metadata_strict((pid & !CLAIMED) as i32) {
                Ok(info) => info.pbi_status != libc::SZOMB,
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => false,
                Err(e) => return Err(e),
            }
        } else {
            let owner = self.get();
            // Another allocation or release got in between.
            owner.host_pid as u64 != pid || alive(owner)?
        };
        Ok((!taken).then_some(pid))
    }
}
const _: () = assert!(std::mem::size_of::<Record>() as u64 == RECORD);
const SIZE: usize = (HEADER + (PID_MAX - FIRST) as u64 * RECORD) as usize;

struct Table {
    dir: PathBuf,
    addr: usize,
    inode: (u64, u64),
}
impl Drop for Table {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.addr as *mut _, SIZE) };
    }
}

// Attach before guest execution, including in a spawned fork child. Lookups
// then need no file I/O that could turn a namespace storage error into ESRCH.
static OWN: OnceLock<Namespace> = OnceLock::new();

enum Namespace {
    Shared(Arc<Table>),
    Process(Mutex<Local>),
}

struct Local {
    next: i32,
    used: HashSet<i32>,
}
impl Local {
    fn new() -> Self {
        Self {
            next: FIRST,
            used: HashSet::new(),
        }
    }

    fn allocate(&mut self, end: i32) -> io::Result<i32> {
        for _ in FIRST..end {
            let tid = self.next;
            self.next = if tid + 1 == end { FIRST } else { tid + 1 };
            if self.used.insert(tid) {
                return Ok(tid);
            }
        }
        Err(io::Error::from_raw_os_error(libc::EAGAIN))
    }
}

impl Table {
    /// Maps the table in `dir`, made if it is missing.
    fn open(dir: &Path) -> io::Result<Self> {
        let (file, inode, len) = lock(dir, true)?;
        if len == 0 {
            if unsafe { libc::ftruncate(file.as_raw_fd(), SIZE as i64) } != 0 {
                return Err(io::Error::last_os_error());
            }
        } else if len != SIZE as u64 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            dir: dir.to_owned(),
            addr: mapped as usize,
            inode,
        })
    }

    fn cursor(&self) -> &AtomicU64 {
        // SAFETY: the mapping starts with the aligned cursor.
        unsafe { &*(self.addr as *const AtomicU64) }
    }

    fn record(&self, tid: i32) -> &Record {
        // SAFETY: all callers check FIRST <= tid < PID_MAX; the file has SIZE
        // bytes and the record is naturally aligned in its shared mapping.
        unsafe { &*((self.addr + offset(tid) as usize) as *const Record) }
    }

    /// Takes the first available ID from the cursor on. A free record needs
    /// no lock. A dead owner's changes only under the table's lock: two
    /// allocators could else judge the same owner, and the later one take
    /// the record from a new owner with that PID.
    fn allocate(&self, owner: ProcessIdentity, end: i32) -> io::Result<i32> {
        for _ in FIRST..end {
            // Each allocator tries IDs of its own. One that followed another
            // through the same IDs could find each taken until just after.
            let clamp = |cursor: u64| cursor.clamp(FIRST as u64, (end - 1) as u64) as i32;
            let tid = clamp(self.cursor().update(SeqCst, SeqCst, |cursor| {
                let next = clamp(cursor) + 1;
                (if next == end { FIRST } else { next }) as u64
            }));
            if self.take(tid, owner)? {
                return Ok(tid);
            }
        }
        // clone(2): the namespace's available task IDs have been exhausted.
        Err(io::Error::from_raw_os_error(libc::EAGAIN))
    }

    fn take(&self, tid: i32, owner: ProcessIdentity) -> io::Result<bool> {
        let record = self.record(tid);
        if record.claim(0, owner) {
            return Ok(true);
        }
        if record.available()?.is_none() {
            return Ok(false);
        }
        let (_file, inode, len) = lock(&self.dir, false)?;
        // The lock must protect the mapped inode.
        if len != SIZE as u64 || inode != self.inode {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(record
            .available()?
            .is_some_and(|from| record.claim(from, owner)))
    }
}

/// The locked table file of `dir`, its inode and its size.
fn lock(dir: &Path, create: bool) -> io::Result<(PrivateFile, (u64, u64), u64)> {
    let file = PrivateFile::allocate(|| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(dir.join("task-ids"))
    })?;
    // Each operation opens its own description: flock also serializes
    // different pthreads, and closes release it even after process death.
    while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
    let stat = file.metadata()?;
    Ok((file, (stat.dev(), stat.ino()), stat.len()))
}

fn offset(tid: i32) -> u64 {
    HEADER + (tid - FIRST) as u64 * RECORD
}

fn alive(owner: ProcessIdentity) -> io::Result<bool> {
    if owner.host_pid == 0 {
        return Ok(false);
    }
    match ProcessIdentity::metadata_strict(owner.host_pid) {
        Ok(info) => Ok(info.pbi_status != libc::SZOMB
            && info.pbi_start_tvsec == owner.start_seconds
            && info.pbi_start_tvusec == owner.start_microseconds),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(in crate::sys) struct Reservation {
    pub tid: i32,
    table: Option<Arc<Table>>,
    owner: ProcessIdentity,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let Some(table) = &self.table else {
            if let Some(Namespace::Process(local)) = OWN.get() {
                local.lock().unwrap().used.remove(&self.tid);
            }
            return;
        };
        // A native fork child discards the copies of its parent's peers.
        if self.owner.host_pid != std::process::id() as i32 {
            return;
        }
        // Nobody else changes a live owner's record.
        let record = table.record(self.tid);
        if record.get() == self.owner {
            record.pid.store(0, SeqCst);
        }
    }
}

pub(in crate::sys) fn allocate() -> Result<Reservation, crate::errno::Errno> {
    let allocate = || -> io::Result<Reservation> {
        initialize()?;
        let owner = ProcessIdentity::running_strict(unsafe { libc::getpid() })?;
        let (tid, table) = match OWN.get().unwrap() {
            Namespace::Shared(table) => (table.allocate(owner, PID_MAX)?, Some(table.clone())),
            Namespace::Process(local) => (local.lock().unwrap().allocate(PID_MAX)?, None),
        };
        Ok(Reservation { tid, table, owner })
    };
    allocate().map_err(|error| crate::errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))
}

pub(crate) fn initialize() -> io::Result<()> {
    if OWN.get().is_none() {
        let namespace = match super::super::cred::by_pid_dir() {
            Some(dir) => Namespace::Shared(Arc::new(Table::open(dir)?)),
            None => Namespace::Process(Mutex::new(Local::new())),
        };
        // Concurrent initializers select the same namespace, fixed for life.
        let _ = OWN.set(namespace);
    }
    Ok(())
}

pub(in crate::sys) fn owner(tid: i32) -> Option<i32> {
    // As for pidns::contains, an exited or reused process no longer names a
    // task of this namespace. No filesystem operation is needed for lookup.
    held_by(tid, ProcessIdentity::is_live)
}

/// [`owner`], which may have exited since: for callers that check.
pub(in crate::sys) fn holder(tid: i32) -> Option<i32> {
    held_by(tid, |owner| owner.host_pid != 0)
}

fn held_by(tid: i32, accept: impl FnOnce(ProcessIdentity) -> bool) -> Option<i32> {
    if tid < FIRST {
        return Some(tid);
    }
    if tid >= PID_MAX {
        return None;
    }
    let table = match OWN.get()? {
        Namespace::Shared(table) => table,
        Namespace::Process(local) => {
            return local
                .lock()
                .unwrap()
                .used
                .contains(&tid)
                .then(|| unsafe { libc::getpid() });
        }
    };
    let owner = table.record(tid).get();
    accept(owner).then_some(owner.host_pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "aim-task-ids-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Relaxed)
            ));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn me() -> ProcessIdentity {
        ProcessIdentity::running_strict(std::process::id() as i32).unwrap()
    }
    fn reserve(dir: &Path, end: i32) -> Reservation {
        let owner = me();
        let table = Table::open(dir).unwrap();
        Reservation {
            tid: table.allocate(owner, end).unwrap(),
            table: Some(Arc::new(table)),
            owner,
        }
    }

    #[test]
    fn local_ids_wrap_exhaust_and_reuse_released_ids() {
        let mut local = Local::new();
        assert_eq!(local.allocate(FIRST + 2).unwrap(), FIRST);
        assert_eq!(local.allocate(FIRST + 2).unwrap(), FIRST + 1);
        assert_eq!(
            local.allocate(FIRST + 2).unwrap_err().raw_os_error(),
            Some(libc::EAGAIN)
        );
        local.used.remove(&FIRST);
        assert_eq!(local.allocate(FIRST + 2).unwrap(), FIRST);
        local.next = PID_MAX - 1;
        assert_eq!(local.allocate(PID_MAX).unwrap(), PID_MAX - 1);
        assert_eq!(local.allocate(PID_MAX).unwrap(), FIRST + 2);
    }

    #[test]
    #[ignore = "subprocess helper for in_process_guest_threads_allocate_and_release_ids"]
    fn in_process_allocator() {
        assert!(super::super::super::cred::by_pid_dir().is_none());
        let main = crate::context::init_thread();
        assert_eq!(unsafe { (*main).tid }, std::process::id() as u64);
        let threads: Vec<_> = (0..16)
            .map(|_| {
                std::thread::spawn(|| {
                    let ctx = crate::context::init_thread();
                    let tid = unsafe { (*ctx).tid } as i32;
                    assert!((FIRST..PID_MAX).contains(&tid));
                    assert_eq!(owner(tid), Some(std::process::id() as i32));
                    tid
                })
            })
            .collect();
        let ids: HashSet<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(ids.len(), 16);
        let reservation = allocate().unwrap();
        let tid = reservation.tid;
        assert_eq!(owner(tid), Some(std::process::id() as i32));
        assert_eq!(holder(tid), owner(tid));
        drop(reservation);
        assert_eq!(owner(tid), None);
        assert_eq!(holder(tid), None);
        assert!(super::super::super::cred::by_pid_dir().is_none());
    }

    #[test]
    fn in_process_guest_threads_allocate_and_release_ids() {
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "sys::pidns::tids::tests::in_process_allocator",
                ])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn wraps_skips_live_ids_exhausts_and_releases() {
        let dir = Dir::new();
        let first = reserve(&dir.0, FIRST + 2);
        let second = reserve(&dir.0, FIRST + 2);
        assert_eq!((first.tid, second.tid), (FIRST, FIRST + 1));
        assert_eq!(
            Table::open(&dir.0)
                .unwrap()
                .allocate(me(), FIRST + 2)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EAGAIN)
        );
        drop(first);
        let reused = reserve(&dir.0, FIRST + 2);
        assert_eq!(reused.tid, FIRST);
        assert_eq!(Table::open(&dir.0).unwrap().record(reused.tid).get(), me());
        drop((second, reused));
    }

    #[test]
    fn stale_incarnation_is_reclaimed_and_bound_fits_cpu_clocks() {
        let dir = Dir::new();
        let mut previous = me();
        previous.start_seconds -= 1;
        let table = Table::open(&dir.0).unwrap();
        assert!(table.record(FIRST).claim(0, previous));
        let current = reserve(&dir.0, FIRST + 1);
        assert_eq!(current.tid, FIRST);
        for tid in [FIRST, PID_MAX - 1] {
            for bits in 0..=6 {
                let clock = (!(tid as u32) << 3 | bits) as i32;
                assert!(clock < 0);
                assert_eq!(!(clock >> 3), tid);
            }
        }
        drop(current);
    }

    #[test]
    fn last_id_wraps_and_existing_mapping_observes_publication_and_release() {
        let dir = Dir::new();
        let table = Table::open(&dir.0).unwrap();
        table.cursor().store((PID_MAX - 1) as u64, SeqCst);
        let last = reserve(&dir.0, PID_MAX);
        assert_eq!(last.tid, PID_MAX - 1);
        assert_eq!(table.record(last.tid).get(), me());
        let next = reserve(&dir.0, PID_MAX);
        assert_eq!(next.tid, FIRST);
        drop(last);
        assert_eq!(table.record(PID_MAX - 1).get().host_pid, 0);
        drop(next);
    }

    #[test]
    fn an_unfinished_claim_is_reclaimed_only_after_its_process() {
        let dir = Dir::new();
        let table = Table::open(&dir.0).unwrap();
        let record = table.record(FIRST);
        let mut child = Child(
            Command::new("/bin/cat")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        record.pid.store(CLAIMED | child.0.id() as u64, SeqCst);
        assert_eq!(record.get().host_pid, 0);
        assert!(!table.take(FIRST, me()).unwrap());
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(table.take(FIRST, me()).unwrap());
        assert_eq!(record.get(), me());
    }

    #[test]
    fn threads_take_and_release_distinct_ids() {
        let dir = Dir::new();
        let table = Arc::new(Table::open(&dir.0).unwrap());
        let owned: Vec<_> = (0..256).map(|_| AtomicU32::new(0)).collect();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..2000 {
                        let held = Reservation {
                            tid: table.allocate(me(), FIRST + 256).unwrap(),
                            table: Some(table.clone()),
                            owner: me(),
                        };
                        let count = &owned[(held.tid - FIRST) as usize];
                        assert_eq!(count.fetch_add(1, SeqCst), 0);
                        assert_eq!(count.fetch_sub(1, SeqCst), 1);
                    }
                });
            }
        });
        assert!((FIRST..FIRST + 256).all(|tid| table.record(tid).get().host_pid == 0));
    }

    #[test]
    fn reclaim_requires_the_same_locked_inode() {
        let dir = Dir::new();
        let table = Table::open(&dir.0).unwrap();
        let mut dead = me();
        dead.start_seconds -= 1;
        assert!(table.record(FIRST).claim(0, dead));
        let path = dir.0.join("task-ids");
        std::fs::rename(&path, dir.0.join("old")).unwrap();
        std::fs::File::create(path)
            .unwrap()
            .set_len(SIZE as u64)
            .unwrap();
        assert_eq!(
            table.take(FIRST, me()).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        assert!(table.take(FIRST + 1, me()).unwrap());
    }

    #[test]
    fn storage_failures_are_returned() {
        let dir = Dir::new();
        assert_eq!(
            Table::open(&dir.0.join("none")).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::write(dir.0.join("task-ids"), b"bad").unwrap();
        assert_eq!(
            Table::open(&dir.0).err().unwrap().raw_os_error(),
            Some(libc::EIO)
        );
    }

    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                self.0.kill().unwrap();
            }
            self.0.wait().unwrap();
        }
    }

    #[test]
    #[ignore = "subprocess helper for task_ids_are_shared_across_processes_and_reclaim_dead_owners"]
    fn allocator_process() {
        let mut path = String::new();
        std::io::stdin().read_line(&mut path).unwrap();
        let dir = Path::new(path.trim());
        let reservations: Vec<_> = (0..8).map(|_| reserve(dir, FIRST + 32)).collect();
        for r in &reservations {
            println!("{}", r.tid);
        }
        std::io::stdout().flush().unwrap();
        let mut done = String::new();
        std::io::stdin().read_line(&mut done).unwrap();
    }

    #[test]
    fn task_ids_are_shared_across_processes_and_reclaim_dead_owners() {
        let dir = Dir::new();
        let mut children = Vec::new();
        // Start all allocators before reading, so that they compete.
        for _ in 0..4 {
            let mut child = Child(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--ignored",
                        "--exact",
                        "sys::pidns::tids::tests::allocator_process",
                        "--nocapture",
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            writeln!(child.0.stdin.as_mut().unwrap(), "{}", dir.0.display()).unwrap();
            children.push(child);
        }
        let mut ids = HashSet::new();
        for child in &mut children {
            let mut reader = BufReader::new(child.0.stdout.take().unwrap());
            let mut count = 0;
            while count < 8 {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if let Ok(tid) = line.trim().parse::<i32>() {
                    assert!(ids.insert(tid));
                    let owner = Table::open(&dir.0).unwrap().record(tid).get();
                    assert_eq!(owner.host_pid, child.0.id() as i32);
                    count += 1;
                }
            }
        }
        assert_eq!(ids.len(), 32);
        assert_eq!(
            Table::open(&dir.0)
                .unwrap()
                .allocate(me(), FIRST + 32)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EAGAIN)
        );
        for child in &mut children {
            child.0.kill().unwrap();
            child.0.wait().unwrap();
        }
        let reclaimed: Vec<_> = (0..32).map(|_| reserve(&dir.0, FIRST + 32)).collect();
        assert_eq!(reclaimed.iter().map(|r| r.tid).collect::<HashSet<_>>(), ids);
        drop(reclaimed);
    }
}
