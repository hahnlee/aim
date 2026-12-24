//! `dumpsys <service>`: `IBinder.DUMP_TRANSACTION`, read as
//! `Binder.onTransact` reads it and guarded as
//! `DumpUtils.checkDumpPermission` guards it.

use std::io::Write;
use std::sync::Arc;

use aim_binder_host::local::{Call, LocalProcess};
use aim_binder_host::server::{RetainedFd, file_fd};

use crate::system::System;

/// `IBinder.DUMP_TRANSACTION`.
pub const DUMP_TRANSACTION: u32 = u32::from_be_bytes(*b"_DMP");
const DUMP: &str = "android.permission.DUMP";

/// Where the caller wants the dump of `tag`, and its arguments; `None`,
/// the denial written, for a caller that may not have it.
pub fn output(
    process: &Arc<LocalProcess>,
    system: &Arc<System>,
    call: &mut Call<'_>,
    tag: &str,
) -> Option<(RetainedFd, Vec<String>)> {
    let fd = call.data.read_fd().ok()?;
    let mut out = file_fd(&process.file(fd)?)?;
    let n = call.data.read_i32().ok()?;
    let args = (0..n)
        .map(|_| call.data.read_string16().map(Option::unwrap_or_default))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let (pid, uid) = (call.sender_pid, call.sender_euid as i32);
    if !system.check_permission(DUMP, pid, uid).unwrap_or(false) {
        let _ = writeln!(
            out,
            "Permission Denial: can't dump {tag} from from pid={pid}, uid={uid} due to missing \
             {DUMP} permission"
        );
        return None;
    }
    Some((out, args))
}
