//! A sorted snapshot of the image's path links. The first row identifies
//! the paths directory. Each remaining row is the raw SHA-256 of a relative
//! path followed by the existing link target and zero padding.
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::Ordering;

use sha2::{Digest, Sha256};

use super::{Cache, FileStat, STAGE_SEQ};

const NAME: &str = "paths-v1.bin";
const WIDTH: usize = 224;
type Row = [u8; WIDTH];

fn generation(paths: &Path) -> io::Result<Row> {
    let tag = FileStat::of_path(paths)?.image_tag();
    let mut row = [0; WIDTH];
    row[..tag.len()].copy_from_slice(tag.as_bytes());
    Ok(row)
}

impl Cache {
    /// Run after all image translation workers finish, before the volume
    /// is attached read-only. Old readers continue to use the links.
    pub fn publish_image_index(&self) -> io::Result<()> {
        let paths = self.dir.join("paths");
        if !self.is_image() || !paths.try_exists()? {
            return Ok(());
        }
        let header = generation(&paths)?;
        let mut rows = Vec::new();
        for entry in fs::read_dir(&paths)? {
            let entry = entry?;
            let name = entry.file_name();
            let key = name.as_bytes();
            if key.len() != 64 || !key.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                continue;
            }
            let target = fs::read_link(entry.path())?;
            let value = target.as_os_str().as_bytes();
            let mut row = [0; WIDTH];
            if value.len() >= row.len() - 32 {
                continue;
            }
            for (byte, pair) in row.iter_mut().zip(key.chunks_exact(2)) {
                *byte = u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap();
            }
            row[32..32 + value.len()].copy_from_slice(value);
            rows.push(row);
        }
        rows.sort_unstable();
        if generation(&paths)? != header {
            return Err(io::Error::other("image index changed during publication"));
        }
        let tmp = self.dir.join(format!(
            ".tmp-paths-{}-{}",
            std::process::id(),
            STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = fs::File::create_new(&tmp)?;
        let result = (|| {
            file.write_all(&header)?;
            file.write_all(rows.as_flattened())?;
            file.sync_all()?;
            super::set_mode(&tmp, 0o444)?;
            fs::rename(&tmp, self.dir.join(NAME))
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

#[derive(Debug)]
pub(super) struct Index {
    base: usize,
    len: usize,
}

impl Index {
    pub(super) fn open(dir: &Path) -> Option<Self> {
        let file = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(NAME))
            .ok()?;
        let fd = file.as_raw_fd();
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        if !meta.is_file()
            || len > isize::MAX as usize
            || !len.is_multiple_of(WIDTH)
            || len <= WIDTH
        {
            return None;
        }
        // SAFETY: fstatfs fills the local buffer. Only an immutable volume
        // can guarantee the backing file won't be truncated under readers.
        let mut info = unsafe { std::mem::zeroed::<libc::statfs>() };
        if unsafe { libc::fstatfs(fd, &mut info) } != 0
            || info.f_flags & libc::MNT_RDONLY as u32 == 0
        {
            return None;
        }
        let header = generation(&dir.join("paths")).ok()?;
        // SAFETY: read-only regular file, mapped for exactly its length.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        let index = Self {
            base: ptr as usize,
            len,
        };
        (index.rows()[0] == header).then_some(index)
    }

    fn rows(&self) -> &[Row] {
        // SAFETY: the mapping contains whole byte-aligned rows, kept alive by self.
        unsafe { std::slice::from_raw_parts(self.base as *const Row, self.len / WIDTH) }
    }

    pub(super) fn get(&self, relative: &Path) -> Option<&str> {
        let key = Sha256::digest(relative.as_os_str().as_bytes());
        Self::search(&self.rows()[1..], &key)
    }

    fn search<'a>(rows: &'a [Row], key: &[u8]) -> Option<&'a str> {
        let at = rows.binary_search_by(|row| row[..32].cmp(key)).ok()?;
        let value = &rows[at][32..];
        std::str::from_utf8(&value[..value.iter().position(|&b| b == 0)?]).ok()
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        // SAFETY: this object owns the complete mapping.
        unsafe { libc::munmap(self.base as *mut _, self.len) };
    }
}

#[cfg(test)]
mod tests {
    fn owned((sha, summary): (&str, Option<&str>)) -> (String, Option<String>) {
        (sha.to_owned(), summary.map(str::to_owned))
    }

    use super::*;

    #[test]
    fn snapshot_matches_links_and_rejects_stale_tags() {
        let dir = std::env::temp_dir().join(format!("aim-path-index-{}", std::process::id()));
        let root = dir.join("root");
        let cache = Cache::image(&root);
        fs::create_dir_all(&root).unwrap();
        let sha = "ab".repeat(32);
        for name in ["z", "a", "b"] {
            let path = root.join(name);
            fs::write(&path, name).unwrap();
            let st = FileStat::of_path(&path).unwrap();
            cache
                .record_index(&path, &st, &sha, "translated", Some(1))
                .unwrap();
        }
        cache.publish_image_index().unwrap();
        let bytes = fs::read(cache.dir.join(NAME)).unwrap();
        let (rows, tail) = bytes.as_chunks::<WIDTH>();
        assert!(tail.is_empty());
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], generation(&cache.dir.join("paths")).unwrap());
        for name in ["a", "b", "z"] {
            let path = root.join(name);
            let st = FileStat::of_path(&path).unwrap();
            let target = Index::search(&rows[1..], &Sha256::digest(name.as_bytes())).unwrap();
            assert_eq!(
                Cache::parse_index(target, &st.image_tag()).map(owned),
                cache.read_index(&path, &st, owned)
            );
            let changed = FileStat {
                size: st.size + 1,
                ..st
            };
            assert!(Cache::parse_index(target, &changed.image_tag()).is_none());
        }
        assert!(Index::search(&rows[1..], &[0; 32]).is_none());
        assert!(Index::search(&[[1; WIDTH]], &[1; 32]).is_none());
        // A writable volume must use the links even with a complete table.
        assert!(Cache::image_of(&root).unwrap().index.is_none());
        fs::write(cache.dir.join("paths/extra"), b"").unwrap();
        assert_ne!(rows[0], generation(&cache.dir.join("paths")).unwrap());
        super::super::remove_tree(&dir).unwrap();
    }

    #[test]
    fn mounted_image_uses_the_shared_index() {
        let Some(root) = aim_paths::input(aim_paths::derived_image(), "derived-image") else {
            return;
        };
        let Some(_) = aim_paths::input(
            root.parent().unwrap().join("translated").join(NAME),
            "translation-cache",
        ) else {
            return;
        };
        let cache = Cache::image_of(&root).unwrap();
        let relative = Path::new("system/lib64/libc++.so");
        let target = cache.index.as_ref().unwrap().get(relative).unwrap();
        let path = root.join(relative);
        let st = FileStat::of_path(&path).unwrap();
        let hit = Cache::parse_index(target, &st.image_tag())
            .map(owned)
            .unwrap();
        assert_eq!(Some(hit), Cache::image(&root).read_index(&path, &st, owned));
        let dir = std::env::temp_dir().join(format!("aim-index-miss-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let caches = [cache, Cache::new(dir.clone())];
        let fast = Cache::lookup_before_open(&caches, &path, &st).unwrap();
        assert_eq!(fast.key, caches[0].lookup(&path, &st).unwrap().key);

        // A stale image tag must leave the normal lookup available to
        // the descriptor path when the header identifies an ELF.
        let changed = FileStat {
            size: st.size + 1,
            ..st
        };
        caches[1]
            .record_index(&path, &changed, &"ab".repeat(32), "identity", Some(1))
            .unwrap();
        assert!(Cache::lookup_before_open(&caches, &path, &changed).is_none());
        let fallback = caches
            .iter()
            .find_map(|c| c.lookup(&path, &changed))
            .unwrap();
        assert_eq!(fallback.kind, super::super::EntryKind::Identity);
        super::super::remove_tree(&dir).unwrap();
    }
}
