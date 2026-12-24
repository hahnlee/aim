//! POSIX record locks of guest processes, kept as Linux's
//! `posix_lock_inode` does: per inode, by owning process. An owner alone
//! changes its records, and whoever meets a dead owner's drops them, so a
//! process that dies here leaves nothing to repair.
//!
//! Locks of open file descriptions stay the host kernel's, which alone
//! sees a description's last close. An inode with one has a mark here, for
//! the two kinds to conflict.
use super::inode_lock::{ProcessLock, current, gone, wait_word, wake_word};
use crate::{posix_control::Owner, process_namespace::ProcessIdentity};
use std::{
    io,
    sync::atomic::{
        AtomicI32, AtomicI64, AtomicU32, AtomicU64,
        Ordering::{Relaxed, SeqCst},
    },
    time::Duration,
};

pub const READ: i16 = 0;
pub const WRITE: i16 = 1;
pub const UNLOCK: i16 = 2;

/// A lock as `struct flock` has it, from the start of the file: a `len` of
/// 0 reaches to its end, however far that moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub kind: i16,
    pub start: i64,
    pub len: i64,
}
impl Range {
    fn last(self) -> i64 {
        match self.len {
            0 => i64::MAX,
            len => self.start + (len - 1),
        }
    }
    fn between(kind: i16, start: i64, last: i64) -> Self {
        let len = if last == i64::MAX {
            0
        } else {
            last - start + 1
        };
        Self { kind, start, len }
    }
}

/// `flock_to_posix_lock`: `current` is the file position, `size` its size.
pub fn normalize(
    kind: i16,
    whence: i16,
    start: i64,
    len: i64,
    current: i64,
    size: i64,
) -> io::Result<Range> {
    if !matches!(kind, READ | WRITE | UNLOCK) {
        return Err(error(libc::EINVAL));
    }
    let base = match whence {
        0 => 0,
        1 => current,
        2 => size,
        _ => return Err(error(libc::EINVAL)),
    } as i128;
    let position = base + start as i128;
    if position < 0 {
        return Err(error(libc::EINVAL));
    }
    if position > i64::MAX as i128 {
        return Err(error(libc::EOVERFLOW));
    }
    let (first, length) = if len < 0 {
        (position + len as i128, -(len as i128))
    } else {
        (position, len as i128)
    };
    if first < 0 {
        return Err(error(libc::EINVAL));
    }
    if length > 0 && first + length - 1 > i64::MAX as i128 {
        return Err(error(libc::EOVERFLOW));
    }
    Ok(Range {
        kind,
        start: first as i64,
        len: length as i64,
    })
}

/// A lock in the way; its owner is None for an open file description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    pub range: Range,
    pub guest_pid: Option<i32>,
    process: Process,
}
impl Held {
    pub fn by_description(range: Range) -> Self {
        Self {
            range,
            guest_pid: None,
            process: Process::default(),
        }
    }
}

fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// A process over its execs: its host pid and start time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Process {
    pid: i32,
    born: u64,
}
impl Process {
    fn of(identity: ProcessIdentity) -> Self {
        Self {
            pid: identity.host_pid,
            born: identity.start_seconds * 1_000_000 + identity.start_microseconds,
        }
    }
    /// Linux drops a process's locks as it exits, before it is reaped.
    fn dead(self) -> io::Result<bool> {
        match ProcessIdentity::metadata_strict(self.pid) {
            Ok(info) => Ok(info.pbi_status == libc::SZOMB
                || info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec != self.born),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(true),
            Err(error) => Err(error),
        }
    }
}

const BUCKETS: usize = 512;
const RECORDS: usize = 2048;
const WAITS: usize = 1024;
/// The `pid` of an inode's mark ([`InodeLocks::set_description`]).
const DESCRIPTIONS: i32 = -1;
/// What a waiter is not woken for: a description's last close, a holder's
/// death, a guest signal that found it awake.
const RECHECK: Duration = Duration::from_millis(25);

#[repr(C)]
struct Record {
    pid: AtomicI32,
    guest_pid: AtomicI32,
    born: AtomicU64,
    inode: AtomicU64,
    device: AtomicI32,
    kind: AtomicI32,
    start: AtomicI64,
    last: AtomicI64,
}
impl Record {
    fn process(&self) -> Process {
        Process {
            pid: self.pid.load(Relaxed),
            born: self.born.load(Relaxed),
        }
    }
    fn range(&self) -> (i16, i64, i64) {
        (
            self.kind.load(Relaxed) as i16,
            self.start.load(Relaxed),
            self.last.load(Relaxed),
        )
    }
    fn clear(&self) {
        self.pid.store(0, Relaxed);
    }
}

#[repr(C)]
struct Bucket {
    gate: ProcessLock,
    waiting: AtomicU32,
    /// Records past it are free.
    used: AtomicU32,
    /// Moves as records go, where `sleeping` waiters look for it.
    changes: AtomicU32,
    sleeping: AtomicU32,
}

/// A process waiting for another's lock, for deadlocks.
#[repr(C)]
struct Wait {
    /// The waiting program ([`current`]); its exec ends the wait.
    program: AtomicU64,
    pid: AtomicI32,
    blocker: AtomicI32,
    born: AtomicU64,
    blocker_born: AtomicU64,
    bucket: AtomicU32,
}

#[repr(C)]
pub(super) struct RecordLocks {
    gate: ProcessLock,
    waiting: AtomicU32,
    waits: [Wait; WAITS],
    buckets: [Bucket; BUCKETS],
    records: [[Record; RECORDS]; BUCKETS],
}

struct Gate<'a>(&'a ProcessLock, &'a AtomicU32);
impl Drop for Gate<'_> {
    fn drop(&mut self) {
        self.0.release_record(self.1);
    }
}
fn enter<'a>(gate: &'a ProcessLock, waiting: &'a AtomicU32) -> io::Result<Gate<'a>> {
    gate.acquire_record(waiting)?;
    Ok(Gate(gate, waiting))
}

impl RecordLocks {
    pub(super) fn inode(&self, device: i32, inode: u64) -> InodeLocks<'_> {
        let hash = (inode ^ (device as u32 as u64) << 32).wrapping_mul(0x9e3779b97f4a7c15);
        InodeLocks {
            table: self,
            bucket: hash as usize >> (64 - BUCKETS.ilog2()),
            device,
            inode,
        }
    }

    /// Whether `owner` holds a lock on any inode.
    pub(super) fn any(&self, owner: Owner) -> bool {
        let process = Process::of(owner.process);
        self.buckets
            .iter()
            .zip(&self.records)
            .any(|(bucket, records)| {
                records[..bucket.used.load(Relaxed) as usize]
                    .iter()
                    .any(|record| record.process() == process)
            })
    }
}

/// The record locks of one inode.
pub struct InodeLocks<'a> {
    table: &'a RecordLocks,
    bucket: usize,
    device: i32,
    inode: u64,
}

impl InodeLocks<'_> {
    fn bucket(&self) -> &Bucket {
        &self.table.buckets[self.bucket]
    }
    fn used(&self) -> &[Record] {
        &self.table.records[self.bucket][..self.bucket().used.load(Relaxed) as usize]
    }
    fn enter(&self) -> io::Result<Gate<'_>> {
        let bucket = self.bucket();
        enter(&bucket.gate, &bucket.waiting)
    }
    fn records(&self) -> impl Iterator<Item = &Record> {
        self.used().iter().filter(|record| {
            record.pid.load(Relaxed) != 0
                && record.inode.load(Relaxed) == self.inode
                && record.device.load(Relaxed) == self.device
        })
    }

    /// The lock of another owner that conflicts with `range`, lowest first;
    /// `host` finds one of an open file description where the inode had one.
    fn conflict(
        &self,
        process: Option<Process>,
        range: Range,
        host: impl FnOnce() -> io::Result<Option<Range>>,
    ) -> io::Result<Option<Held>> {
        let mut found: Option<Held> = None;
        let mut descriptions = false;
        for record in self.records() {
            let holder = record.process();
            if holder.pid == DESCRIPTIONS {
                descriptions = true;
                continue;
            }
            let (kind, start, last) = record.range();
            if Some(holder) == process
                || kind != WRITE && range.kind != WRITE
                || last < range.start
                || range.last() < start
                || found.is_some_and(|found| found.range.start <= start)
            {
                continue;
            }
            if holder.dead()? {
                record.clear();
                continue;
            }
            found = Some(Held {
                range: Range::between(kind, start, last),
                guest_pid: Some(record.guest_pid.load(Relaxed)),
                process: holder,
            });
        }
        if found.is_none() && descriptions {
            found = host()?.map(Held::by_description);
        }
        Ok(found)
    }

    /// The index of a free record.
    fn free(&self, but: Option<usize>) -> io::Result<usize> {
        let records = &self.table.records[self.bucket];
        let vacant = |used: usize| {
            (0..used).find(|&index| Some(index) != but && records[index].pid.load(Relaxed) == 0)
        };
        let used = self.used().len();
        if let Some(index) = vacant(used) {
            return Ok(index);
        }
        // Owners that exited holding locks nobody asked for since.
        if used >= 32 && used.is_power_of_two() {
            for record in self.used() {
                let holder = record.process();
                if holder.pid > 0 && holder.dead()? {
                    record.clear();
                }
            }
            if let Some(index) = vacant(used) {
                return Ok(index);
            }
        }
        if used == RECORDS {
            return Err(error(libc::ENOLCK));
        }
        records[used].clear();
        self.bucket().used.store(used as u32 + 1, Relaxed);
        Ok(used)
    }

    fn write(&self, index: usize, owner: Option<Owner>, (kind, start, last): (i16, i64, i64)) {
        let record = &self.table.records[self.bucket][index];
        let process = owner.map_or(
            Process {
                pid: DESCRIPTIONS,
                born: 0,
            },
            |owner| Process::of(owner.process),
        );
        record
            .guest_pid
            .store(owner.map_or(0, |owner| owner.guest_pid), Relaxed);
        record.born.store(process.born, Relaxed);
        record.inode.store(self.inode, Relaxed);
        record.device.store(self.device, Relaxed);
        record.kind.store(kind.into(), Relaxed);
        record.start.store(start, Relaxed);
        record.last.store(last, Relaxed);
        record.pid.store(process.pid, Relaxed);
    }

    /// Makes `range` the owner's lock there, or none. What is new comes
    /// before what it replaces goes, so that an exec of another thread
    /// that ends this one midway leaves more locked, not less.
    fn apply(&self, owner: Owner, range: Range) -> io::Result<()> {
        let process = Process::of(owner.process);
        let (first, last) = (range.start, range.last());
        let (mut from, mut to) = (first, last);
        let mut touched = Vec::new();
        let mut split = None;
        for record in self.records() {
            if record.process() != process {
                continue;
            }
            let (kind, start, end) = record.range();
            if kind == range.kind {
                if start <= first && end >= last {
                    return Ok(());
                }
                // It becomes part of the new one, as a neighbor does.
                if start <= last.saturating_add(1) && end.saturating_add(1) >= first {
                    (from, to) = (from.min(start), to.max(end));
                    touched.push(record);
                }
            } else if start <= last && end >= first {
                if start < first && end > last {
                    split = Some((kind, last + 1, end));
                }
                touched.push(record);
            }
        }
        let new = match range.kind {
            UNLOCK => None,
            _ => Some(self.free(None)?),
        };
        if let Some(rest) = split {
            self.write(self.free(new)?, Some(owner), rest);
        }
        if let Some(index) = new {
            self.write(index, Some(owner), (range.kind, from, to));
        }
        for record in touched {
            let (kind, start, end) = record.range();
            if kind == range.kind || start >= first && end <= last {
                record.clear();
            } else if start < first {
                record.last.store(first - 1, Relaxed);
            } else {
                record.start.store(last + 1, Relaxed);
            }
        }
        self.trim();
        Ok(())
    }
    fn trim(&self) {
        let used = self.used();
        let kept = used
            .iter()
            .rposition(|record| record.pid.load(Relaxed) != 0)
            .map_or(0, |index| index + 1);
        self.bucket().used.store(kept as u32, Relaxed);
    }

    /// `process`, or a description, let go of locks in this bucket: those
    /// waiting look again, and until then wait for nobody.
    fn released(&self, process: Option<Process>) -> io::Result<()> {
        let bucket = self.bucket();
        bucket.changes.fetch_add(1, SeqCst);
        if bucket.sleeping.load(SeqCst) == 0 {
            return Ok(());
        }
        let gate = enter(&self.table.gate, &self.table.waiting)?;
        // One that waits for another stays a link, so its blocker has to
        // come here too.
        let mut linked = false;
        for wait in &self.table.waits {
            if wait.program.load(Relaxed) == 0
                || wait.bucket.load(Relaxed) != self.bucket as u32
                || wait.blocker.load(Relaxed) == 0
            {
                continue;
            }
            if process.is_some_and(|process| {
                wait.blocker.load(Relaxed) == process.pid
                    && wait.blocker_born.load(Relaxed) == process.born
            }) {
                wait.blocker.store(0, Relaxed);
            } else {
                linked = true;
            }
        }
        bucket.sleeping.store(linked.into(), SeqCst);
        drop(gate);
        wake_word(&bucket.changes);
        Ok(())
    }

    /// F_GETLK, and for a description (no owner) F_OFD_GETLK.
    pub fn test(
        &self,
        owner: Option<Owner>,
        range: Range,
        host: impl FnOnce() -> io::Result<Option<Range>>,
    ) -> io::Result<Option<Held>> {
        let _gate = self.enter()?;
        self.conflict(owner.map(|owner| Process::of(owner.process)), range, host)
    }

    /// F_SETLK, and with `wait` F_SETLKW, which it ends when it says that a
    /// signal came. `host` is [`test`](Self::test)'s.
    pub fn set(
        &self,
        owner: Owner,
        range: Range,
        host: impl Fn() -> io::Result<Option<Range>>,
        wait: Option<&dyn Fn() -> bool>,
    ) -> io::Result<()> {
        let process = Process::of(owner.process);
        if range.kind == UNLOCK {
            let gate = self.enter()?;
            self.apply(owner, range)?;
            drop(gate);
            return self.released(Some(process));
        }
        self.acquire(Some(process), wait, || {
            let gate = self.enter()?;
            if let Some(held) = self.conflict(Some(process), range, &host)? {
                return Ok(Some(held));
            }
            self.apply(owner, range)?;
            drop(gate);
            // A write lock may have become a read lock.
            if range.kind == READ {
                self.released(Some(process))?;
            }
            Ok(None)
        })
    }

    /// F_OFD_SETLK or, with `wait`, F_OFD_SETLKW: `host` takes the lock from
    /// the host, saying whether nothing was in its way.
    pub fn set_description(
        &self,
        range: Range,
        host: impl Fn() -> io::Result<bool>,
        wait: Option<&dyn Fn() -> bool>,
    ) -> io::Result<()> {
        if range.kind == UNLOCK {
            host()?;
            return self.released(None);
        }
        self.acquire(None, wait, || {
            let gate = self.enter()?;
            if let Some(held) = self.conflict(None, range, || Ok(None))? {
                return Ok(Some(held));
            }
            if !self
                .records()
                .any(|record| record.pid.load(Relaxed) == DESCRIPTIONS)
            {
                self.write(self.free(None)?, None, (READ, 0, 0));
            }
            if !host()? {
                return Ok(Some(Held::by_description(range)));
            }
            drop(gate);
            if range.kind == READ {
                self.released(None)?;
            }
            Ok(None)
        })
    }

    fn acquire(
        &self,
        process: Option<Process>,
        wait: Option<&dyn Fn() -> bool>,
        attempt: impl Fn() -> io::Result<Option<Held>>,
    ) -> io::Result<()> {
        let bucket = self.bucket();
        let mut waiting = Waiting(None);
        loop {
            let seen = bucket.changes.load(SeqCst);
            let Some(held) = attempt()? else {
                return Ok(());
            };
            let Some(interrupted) = wait else {
                return Err(error(libc::EAGAIN));
            };
            if interrupted() {
                return Err(error(libc::EINTR));
            }
            if waiting.on(self, seen, process, held.process)? {
                wait_word(&bucket.changes, seen, RECHECK)?;
            }
        }
    }

    /// Drops the owner's locks on the inode, as Linux's `locks_remove_posix`
    /// does when the process closes any descriptor of it.
    pub fn remove(&self, owner: Owner) -> io::Result<()> {
        let process = Process::of(owner.process);
        // Only this process adds a record of its own.
        if !self.records().any(|record| record.process() == process) {
            return Ok(());
        }
        let gate = self.enter()?;
        for record in self.records() {
            if record.process() == process {
                record.clear();
            }
        }
        self.trim();
        drop(gate);
        self.released(Some(process))
    }
}

/// This thread's entry of [`RecordLocks::waits`].
struct Waiting<'a>(Option<&'a Wait>);
impl<'a> Waiting<'a> {
    /// `process` is about to wait for `blocker`, unless locks went since
    /// `changes` was `seen`: EDEADLK if that waits, through up to ten
    /// others, for `process` (`posix_locks_deadlock`). A description has
    /// no process to follow.
    fn on(
        &mut self,
        locks: &InodeLocks<'a>,
        seen: u32,
        process: Option<Process>,
        blocker: Process,
    ) -> io::Result<bool> {
        let table = locks.table;
        let _gate = enter(&table.gate, &table.waiting)?;
        // Whoever lets go moves the one, then looks at the other.
        let bucket = &table.buckets[locks.bucket];
        bucket.sleeping.store(1, SeqCst);
        if bucket.changes.load(SeqCst) != seen {
            return Ok(false);
        }
        let Some(process) = process else {
            return Ok(true);
        };
        let used = |wait: &&Wait| wait.program.load(Relaxed) != 0;
        let mut next = blocker;
        for _ in 0..10 {
            let mut found = None;
            for wait in table.waits.iter().filter(used) {
                if wait.pid.load(Relaxed) == next.pid
                    && wait.born.load(Relaxed) == next.born
                    && wait.blocker.load(Relaxed) != 0
                {
                    if gone(wait.program.load(Relaxed))? {
                        wait.program.store(0, Relaxed);
                        continue;
                    }
                    found = Some(Process {
                        pid: wait.blocker.load(Relaxed),
                        born: wait.blocker_born.load(Relaxed),
                    });
                    break;
                }
            }
            match found {
                Some(found) if found == process => return Err(error(libc::EDEADLK)),
                Some(found) => next = found,
                None => break,
            }
        }
        let wait = match self.0 {
            Some(wait) => wait,
            None => {
                let mut free = table.waits.iter().find(|wait| !used(wait));
                if free.is_none() {
                    for wait in &table.waits {
                        if gone(wait.program.load(Relaxed))? {
                            free = Some(wait);
                            break;
                        }
                    }
                }
                free.ok_or_else(|| error(libc::ENOLCK))?
            }
        };
        wait.pid.store(process.pid, Relaxed);
        wait.born.store(process.born, Relaxed);
        wait.blocker.store(blocker.pid, Relaxed);
        wait.blocker_born.store(blocker.born, Relaxed);
        wait.bucket.store(locks.bucket as u32, Relaxed);
        wait.program.store(current()?, Relaxed);
        self.0 = Some(wait);
        Ok(true)
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(wait) = self.0 {
            wait.program.store(0, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests;
