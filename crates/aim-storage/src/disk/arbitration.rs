//! Mount the single APFS volume of an attached DATA image.
use super::registry::{CFTypeRef, Cf};
use std::ffi::{CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::null;
use std::time::Instant;

type Completion = extern "C" fn(CFTypeRef, CFTypeRef, *mut c_void);

aim_hostcall::dylib! {
    static DA = c"/System/Library/Frameworks/DiskArbitration.framework/DiskArbitration" {
        fn DASessionCreate(allocator: CFTypeRef) -> CFTypeRef;
        fn DADiskCreateFromBSDName(allocator: CFTypeRef, session: CFTypeRef, name: *const c_char) -> CFTypeRef;
        fn DASessionScheduleWithRunLoop(session: CFTypeRef, run_loop: CFTypeRef, mode: CFTypeRef);
        fn DASessionUnscheduleFromRunLoop(session: CFTypeRef, run_loop: CFTypeRef, mode: CFTypeRef);
        fn DADiskMountWithArguments(disk: CFTypeRef, url: CFTypeRef, flags: u32, callback: Completion, context: *mut c_void, args: *const CFTypeRef);
        fn DADissenterGetStatus(dissenter: CFTypeRef) -> i32;
    }
}

aim_hostcall::dylib! {
    static CF = c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation" {
        fn CFURLCreateFromFileSystemRepresentation(allocator: CFTypeRef, path: *const u8, len: isize, directory: bool) -> CFTypeRef;
        fn CFRunLoopGetCurrent() -> CFTypeRef;
        fn CFRunLoopRunInMode(mode: CFTypeRef, seconds: f64, return_after_source: bool) -> i32;
    }
}

extern "C" fn mounted(_: CFTypeRef, dissenter: CFTypeRef, context: *mut c_void) {
    // SAFETY: the session delivers this callback only on the calling
    // thread's run loop while the result slot is live.
    unsafe {
        *context.cast::<Option<i32>>() = Some(if dissenter.is_null() {
            0
        } else {
            DADissenterGetStatus(dissenter)
        });
    }
}

pub(super) fn mount(volume: &str, dir: &Path) -> Result<(), String> {
    let name = CString::new(volume).map_err(|e| e.to_string())?;
    let path = dir.as_os_str().as_bytes();
    let mode = Cf::string(c"aim.storage.mount").ok_or("mount run loop mode")?;
    let hidden = Cf::string(c"nobrowse").ok_or("mount option")?;
    let noatime = Cf::string(c"noatime").ok_or("mount option")?;
    let mut result: Option<i32> = None;
    // SAFETY: keep the session, disk, URL and arguments alive through
    // completion. A private mode avoids pumping unrelated callbacks.
    // Unschedule before returning, including on timeout.
    unsafe {
        let session = Cf::new(DASessionCreate(null())).ok_or("DASessionCreate")?;
        let disk = Cf::new(DADiskCreateFromBSDName(null(), session.0, name.as_ptr()))
            .ok_or_else(|| format!("Disk Arbitration did not find {volume}"))?;
        let url = Cf::new(CFURLCreateFromFileSystemRepresentation(
            null(),
            path.as_ptr(),
            path.len() as isize,
            true,
        ))
        .ok_or("mount point URL")?;
        let run_loop = CFRunLoopGetCurrent();
        let args = [hidden.0, noatime.0, null()];
        DASessionScheduleWithRunLoop(session.0, run_loop, mode.0);
        DADiskMountWithArguments(
            disk.0,
            url.0,
            0,
            mounted,
            (&raw mut result).cast(),
            args.as_ptr(),
        );
        const HANDLED_SOURCE: i32 = 4;
        let deadline = Instant::now() + super::LIMIT;
        while result.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero()
                || CFRunLoopRunInMode(mode.0, left.as_secs_f64(), true) != HANDLED_SOURCE
            {
                break;
            }
        }
        DASessionUnscheduleFromRunLoop(session.0, run_loop, mode.0);
    }
    match result {
        Some(0) if super::mount_of(dir).is_some_and(|(on, from)| on == dir && from == volume) => {
            Ok(())
        }
        Some(0) => Err(format!("{volume} did not mount at {}", dir.display())),
        Some(status) => Err(format!(
            "mount {volume}: Disk Arbitration status {status:#x}"
        )),
        None => Err(format!("mount {volume}: no Disk Arbitration reply")),
    }
}
