//! The host user's translation cache, shared by init and the ELF loader.
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

fn caches() -> Option<PathBuf> {
    let mut buf = vec![0; 16384];
    loop {
        let mut result = std::ptr::null_mut();
        // SAFETY: the reentrant lookup writes into our entry and buffer.
        // Copy the home directory before either goes out of scope.
        unsafe {
            let mut entry = std::mem::zeroed();
            let status = libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            );
            if status == libc::ERANGE {
                buf.resize(buf.len().checked_mul(2)?, 0);
                continue;
            }
            if status != 0 || result.is_null() || entry.pw_dir.is_null() {
                return None;
            }
            let home = OsStr::from_bytes(CStr::from_ptr(entry.pw_dir).to_bytes());
            return Some(Path::new(home).join("Library/Caches"));
        }
    }
}

/// Init can pass an existing cache without triggering migration or creation.
pub fn existing_dir() -> Option<PathBuf> {
    let dir = caches()?.join("aim/translated");
    dir.is_dir().then_some(dir)
}

pub fn default_dir() -> Option<PathBuf> {
    let caches = caches()?;
    // Best effort: on failure the old tree stays where it was.
    let _ = migrate_legacy_dir(&caches.join("DarwinART"), &caches.join("aim"));
    Some(caches.join("aim/translated"))
}

/// Moves a directory from its pre-rename (darwin-art) location to the new
/// one with a single exclusive `rename`: only when `new` does not exist yet,
/// never copying, replacing or deleting anything. Returns whether it moved.
pub fn migrate_legacy_dir(old: &Path, new: &Path) -> io::Result<bool> {
    let from = CString::new(old.as_os_str().as_bytes())?;
    let to = CString::new(new.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::EEXIST) => Ok(false),
        _ => Err(error),
    }
}
