//! Private file mappings: anonymous memory standing in for them (ELF
//! segments the loader copied and rewrote, executable private mappings of
//! files that are not translated), and the file-backed ones (`mem::mmap`).
//! Linux would show all of them file-backed. Recording what file each came
//! from, and from where, lets `/proc/self/maps` name them and lets
//! MADV_DONTNEED restore the file's contents instead of zeros. A fork
//! child needs the offset of a file-backed one too: its copy of the
//! mapping reports offset 0 into a copy of the file's pages.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone)]
pub struct Copy {
    pub end: u64,
    pub guest: String,
    pub host: PathBuf,
    /// File offset of the copy's first byte.
    pub offset: u64,
    pub dev: u64,
    pub ino: u64,
}

static COPIES: Mutex<BTreeMap<u64, Copy>> = Mutex::new(BTreeMap::new());

// Records are disjoint. Walking backwards from hi can stop at the first
// record ending at or below lo.
fn overlaps(m: &BTreeMap<u64, Copy>, lo: u64, hi: u64) -> impl Iterator<Item = (&u64, &Copy)> {
    m.range(..hi)
        .rev()
        .take_while(move |(_, c)| lo < hi && c.end > lo)
}

/// Drop what is recorded for `[lo, hi)`, keeping the parts outside it.
pub fn forget(lo: u64, hi: u64) {
    remove(&mut COPIES.lock().unwrap(), lo, hi);
}

fn remove(m: &mut BTreeMap<u64, Copy>, lo: u64, hi: u64) {
    let hit: Vec<u64> = overlaps(m, lo, hi).map(|(&s, _)| s).collect();
    for s in hit {
        let c = m.remove(&s).unwrap();
        if s < lo {
            m.insert(
                s,
                Copy {
                    end: lo,
                    ..c.clone()
                },
            );
        }
        if c.end > hi {
            let offset = c.offset + (hi - s);
            m.insert(hi, Copy { offset, ..c });
        }
    }
}

/// `[start, start+len)` now holds a copy of `host` from `offset`.
pub fn note(start: u64, len: u64, host: &Path, guest: &str, offset: u64) {
    let (dev, ino) = std::fs::metadata(host).map_or((0, 0), |m| {
        use std::os::unix::fs::MetadataExt;
        (m.dev() as u32 as u64, m.ino())
    });
    note_file(
        start,
        len,
        host.to_owned(),
        guest.to_owned(),
        offset,
        (dev, ino),
    );
}

/// As [`note`], for the file with device and inode `id`.
pub fn note_file(start: u64, len: u64, host: PathBuf, guest: String, offset: u64, id: (u64, u64)) {
    if len == 0 {
        return;
    }
    let (dev, ino) = id;
    let mut m = COPIES.lock().unwrap();
    remove(&mut m, start, start + len);
    m.insert(
        start,
        Copy {
            end: start + len,
            guest,
            host,
            offset,
            dev,
            ino,
        },
    );
}

/// The copy containing `addr`, with the file offset of `addr`.
pub fn find(addr: u64) -> Option<(Copy, u64)> {
    lookup(addr, |c, off| (c.clone(), off))
}

pub fn offset(addr: u64) -> Option<u64> {
    lookup(addr, |_, off| off)
}

fn lookup<T>(addr: u64, f: impl FnOnce(&Copy, u64) -> T) -> Option<T> {
    let m = COPIES.lock().unwrap();
    let (s, c) = m.range(..=addr).next_back()?;
    (addr < c.end).then(|| f(c, c.offset + (addr - s)))
}

/// Snapshot only the file-backed pieces to refill, in address order.
/// No map lock is held while opening or reading the files.
pub fn pieces(lo: u64, hi: u64) -> Vec<(u64, Copy)> {
    clipped(&COPIES.lock().unwrap(), lo, hi)
}

fn clipped(m: &BTreeMap<u64, Copy>, lo: u64, hi: u64) -> Vec<(u64, Copy)> {
    let mut parts: Vec<_> = overlaps(m, lo, hi)
        .map(|(&s, c)| {
            let start = s.max(lo);
            let mut part = c.clone();
            part.offset += start - s;
            part.end = part.end.min(hi);
            (start, part)
        })
        .collect();
    parts.reverse();
    parts
}

/// mremap moved `[old, old+len)` to `new`.
pub fn moved(old: u64, new: u64, len: u64) {
    let mut m = COPIES.lock().unwrap();
    let parts = clipped(&m, old, old + len);
    remove(&mut m, old, old + len);
    remove(&mut m, new, new + len);
    for (s, mut c) in parts {
        c.end = new + (c.end - old);
        m.insert(new + (s - old), c);
    }
}

/// Fork: the record goes with the memory it describes.
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let m = COPIES.lock().unwrap();
    w.seq(m.iter(), |w, (s, c)| {
        w.u64(*s);
        w.u64(c.end);
        w.str(&c.guest);
        w.path(&c.host);
        w.u64(c.offset);
        w.u64(c.dev);
        w.u64(c.ino);
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let v = r.seq(|r| {
        (
            r.u64(),
            Copy {
                end: r.u64(),
                guest: r.str(),
                host: r.path(),
                offset: r.u64(),
                dev: r.u64(),
                ino: r.u64(),
            },
        )
    });
    COPIES.lock().unwrap().extend(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_copies_keep_file_offsets_across_holes_splits_and_moves() {
        if super::super::fdtab::isolated_kernel_test(
            "sys::copies::tests::disjoint_copies_keep_file_offsets_across_holes_splits_and_moves",
        ) {
            return;
        }
        let record =
            |start, len, off| note_file(start, len, "image".into(), "image".into(), off, (1, 2));
        let ranges = |lo, hi| {
            pieces(lo, hi)
                .into_iter()
                .map(|(start, c)| (start, c.end, c.offset))
                .collect::<Vec<_>>()
        };
        record(10, 30, 100);
        record(50, 20, 200);
        record(80, 30, 300);
        assert!(ranges(40, 50).is_empty());
        assert!(ranges(20, 20).is_empty());
        assert_eq!(ranges(15, 60), [(15, 40, 105), (50, 60, 200)]);
        forget(20, 30);
        assert_eq!(offset(19), Some(109));
        assert_eq!(offset(20), None);
        assert_eq!(offset(30), Some(120));
        assert_eq!(ranges(0, 40), [(10, 20, 100), (30, 40, 120)]);
        moved(35, 85, 20);
        assert_eq!(ranges(0, 80), [(10, 20, 100), (30, 35, 120), (55, 70, 205)]);
        assert_eq!(
            ranges(80, 110),
            [
                (80, 85, 300),
                (85, 90, 125),
                (100, 105, 200),
                (105, 110, 325)
            ]
        );
    }
}
