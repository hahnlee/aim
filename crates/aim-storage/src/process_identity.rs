//! Boot-scoped credentials. A live entry names one Darwin process incarnation.
//! Init service links remain readable until a process publishes its own record.
use crate::{
    process_namespace::ProcessIdentity,
    shared_table::{Kind, MemoryStripe, Records},
};
use std::{
    fs::File,
    io::{self, Read},
    os::fd::AsFd,
    path::{Path, PathBuf},
};

const SIZE: usize = 1020;
// Positive keys are process headers. A long identity uses negative keys for
// its continuation blocks. Publish the new generation's header last so an
// interrupted write cannot mix old and new supplementary groups.
const HEADER: usize = 32;
const PAYLOAD: usize = SIZE - HEADER;
type Table = MemoryStripe<SIZE>;
fn open(dir: &Path, create: bool) -> io::Result<Table> {
    Ok(MemoryStripe(Records::open(dir, Kind::Credentials, create)?))
}
fn identity(bytes: &[u8; SIZE]) -> ProcessIdentity {
    ProcessIdentity {
        host_pid: i32::from_le_bytes(bytes[..4].try_into().unwrap()),
        start_seconds: u64::from_le_bytes(bytes[4..12].try_into().unwrap()),
        start_microseconds: u64::from_le_bytes(bytes[12..20].try_into().unwrap()),
    }
}
fn length(b: &[u8; SIZE]) -> usize {
    u32::from_le_bytes(b[20..24].try_into().unwrap()) as usize
}
fn key(b: &[u8; SIZE]) -> i32 {
    i32::from_le_bytes(b[..4].try_into().unwrap())
}
fn reclaim(table: &mut Table, pid: i32, keep: Option<&[u8]>) -> io::Result<()> {
    while table
        .find(Some(-pid), None, true, |b| {
            Ok((key(b) == -pid && Some(&b[24..32]) != keep).then_some(()))
        })?
        .is_some()
    {}
    Ok(())
}
fn retire(table: &mut Table, pid: i32) -> io::Result<()> {
    table.find(Some(pid), None, true, |b| Ok((key(b) == pid).then_some(())))?;
    reclaim(table, pid, None)
}
fn unlink(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
pub fn publish(dir: &Path, pid: i32, text: &str) -> io::Result<()> {
    let mut table = open(dir, true)?;
    let actor = ProcessIdentity::running_strict(pid)?;
    let len = u32::try_from(text.len()).map_err(|_| io::Error::from_raw_os_error(libc::EFBIG))?;
    let mut record = [0; SIZE];
    record[..4].copy_from_slice(&pid.to_le_bytes());
    record[4..12].copy_from_slice(&actor.start_seconds.to_le_bytes());
    record[12..20].copy_from_slice(&actor.start_microseconds.to_le_bytes());
    record[20..24].copy_from_slice(&len.to_le_bytes());
    let mut chunks = text.as_bytes().chunks(PAYLOAD);
    let first = chunks.next().unwrap_or_default();
    record[HEADER..HEADER + first.len()].copy_from_slice(first);
    if len as usize > PAYLOAD {
        unsafe { libc::arc4random_buf(record[24..32].as_mut_ptr().cast(), 8) };
        for (index, chunk) in chunks.enumerate() {
            let mut part = record;
            part[..4].copy_from_slice(&(-pid).to_le_bytes());
            part[20..24].copy_from_slice(&(index as u32).to_le_bytes());
            part[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
            table.access::<()>(Some(&part), false, |_| Ok(None))?;
        }
    }
    let old = table.find(Some(pid), Some(&record), false, |b| {
        Ok((key(b) == pid).then(|| (identity(b), length(b))))
    })?;
    if old.is_none_or(|(previous, _)| previous != actor) {
        unlink(&dir.join(pid.to_string()))?;
    }
    if old.is_some_and(|(_, n)| n > PAYLOAD) {
        reclaim(
            &mut table,
            pid,
            (text.len() > PAYLOAD).then_some(&record[24..32]),
        )?;
    }
    Ok(())
}
fn reap_marker_path(dir: &Path, pid: i32) -> PathBuf {
    dir.join(format!("{pid}.reap"))
}
/// A file that whoever reaps `pid` deletes ([`forget`]): Darwin tells no
/// other process of the reap of one that was a zombie when it asked.
pub fn reap_marker(dir: &Path, pid: i32) -> io::Result<File> {
    File::options()
        .read(true)
        .append(true)
        .create(true)
        .open(reap_marker_path(dir, pid))
}
pub fn forget(dir: &Path, pid: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    match open(dir, false) {
        Ok(mut table) => {
            if pid != unsafe { libc::getpid() }
                && ProcessIdentity::running(pid).is_ok_and(|p| p.is_live())
            {
                return Ok(());
            }
            unlink(&dir.join(pid.to_string()))?;
            retire(&mut table, pid)?;
            unlink(&reap_marker_path(dir, pid))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => unlink(&dir.join(pid.to_string())),
        Err(e) => Err(e),
    }
}
pub fn lookup(dir: &Path, pid: i32) -> io::Result<Option<String>> {
    lookup_record(dir, pid, false)
}
/// Only for wait status, never permission checks. Darwin may already have
/// removed a reaped child when its parent collects the final credentials.
pub fn exit_record(dir: &Path, pid: i32) -> io::Result<Option<String>> {
    lookup_record(dir, pid, true)
}
fn lookup_record(dir: &Path, pid: i32, exited: bool) -> io::Result<Option<String>> {
    let mut table = match open(dir, false) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(record) = table.find(Some(pid), None, false, |b| Ok((key(b) == pid).then(|| *b)))?
    else {
        return Ok(None);
    };
    match ProcessIdentity::running_strict(pid) {
        Ok(actor) if actor == identity(&record) => {}
        Ok(_) => return Err(io::Error::from_raw_os_error(libc::ESRCH)),
        Err(e) if exited && e.raw_os_error() == Some(libc::ESRCH) => {}
        Err(e) => return Err(e),
    }
    let len = length(&record);
    let mut text = record[HEADER..HEADER + len.min(PAYLOAD)].to_vec();
    let invalid = || io::Error::from_raw_os_error(libc::EIO);
    if len > PAYLOAD {
        let mut parts = std::collections::BTreeMap::new();
        table.find::<()>(Some(-pid), None, false, |b| {
            if key(b) == -pid && b[4..20] == record[4..20] && b[24..32] == record[24..32] {
                if parts.insert(length(b), b[HEADER..].to_vec()).is_some() {
                    return Err(invalid());
                }
            }
            Ok(None)
        })?;
        if parts.len() != len.div_ceil(PAYLOAD) - 1 {
            return Err(invalid());
        }
        for (index, (number, part)) in parts.into_iter().enumerate() {
            if index != number {
                return Err(invalid());
            }
            text.extend_from_slice(&part[..(len - text.len()).min(PAYLOAD)]);
        }
    }
    Ok(Some(String::from_utf8(text).map_err(|_| invalid())?))
}
/// Watchers retain a directory descriptor even when its path is replaced.
/// Keep the records of table `directory` readable in this process after
/// their maker exits, which removes their name.
pub fn hold(directory: &File) -> io::Result<()> {
    let id = crate::inode_lease::Identity::from_fd(directory.as_fd())?;
    Records::new(id, Kind::Credentials, true).map(drop)
}
pub fn entries(directory: &File) -> io::Result<Vec<ProcessIdentity>> {
    let id = crate::inode_lease::Identity::from_fd(directory.as_fd())?;
    let mut table: Table = match Records::new(id, Kind::Credentials, false) {
        Ok(records) => MemoryStripe(records),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    table.access::<()>(None, false, |b| {
        if key(b) > 0 {
            entries.push(identity(b));
        }
        Ok(None)
    })?;
    Ok(entries)
}
pub fn pids(dir: &Path) -> io::Result<Vec<i32>> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        if let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        {
            pids.push(pid);
        }
    }
    for actor in entries(&File::open(dir)?)? {
        if ProcessIdentity::running(actor.host_pid).ok() == Some(actor) {
            pids.push(actor.host_pid);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}
pub fn with_entry<T>(path: &Path, inspect: impl FnOnce(&str) -> T) -> io::Result<T> {
    let shared = || match path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse().ok())
    {
        Some(pid) => lookup(path.parent().unwrap(), pid),
        None => Ok(None),
    };
    if let Some(text) = shared()? {
        return Ok(inspect(&text));
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A publisher may have replaced init's link after our first lookup.
            if let Some(text) = shared()? {
                return Ok(inspect(&text));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    file.lock_shared()?;
    let mut text = String::new();
    (&file).read_to_string(&mut text)?;
    Ok(inspect(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_reused_pid_and_incomplete_generation() {
        let pid = std::process::id() as i32;
        let dir = std::env::temp_dir().join(format!("aim-identity-incarnation-{pid}"));
        std::fs::create_dir(&dir).unwrap();
        let text = "x".repeat(PAYLOAD + 1);
        publish(&dir, pid, &text).unwrap();
        {
            let mut table = open(&dir, false).unwrap();
            // An interrupted writer has filled a continuation but has not
            // switched the published header to its generation.
            let mut part = table
                .access(None, false, |b| Ok((key(b) == -pid).then(|| *b)))
                .unwrap()
                .unwrap();
            part[24] ^= 1;
            part[HEADER] = b'y';
            table
                .access::<()>(Some(&part), false, |_| Ok(None))
                .unwrap();
        }
        assert_eq!(lookup(&dir, pid).unwrap().unwrap(), text);
        {
            let mut table = open(&dir, false).unwrap();
            reclaim(&mut table, pid, None).unwrap();
        }
        assert_eq!(
            lookup(&dir, pid).unwrap_err().raw_os_error(),
            Some(libc::EIO)
        );
        {
            let mut table = open(&dir, false).unwrap();
            let mut record = table
                .access(None, false, |b| Ok((key(b) == pid).then(|| *b)))
                .unwrap()
                .unwrap();
            record[4] ^= 1;
            table
                .access(Some(&record), false, |b| Ok((key(b) == pid).then_some(())))
                .unwrap();
        }
        assert_eq!(
            lookup(&dir, pid).unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(pids(&dir).unwrap().is_empty());
        publish(&dir, pid, "replacement").unwrap();
        assert_eq!(lookup(&dir, pid).unwrap().unwrap(), "replacement");
        forget(&dir, pid).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
