//! `vm.memfd_noexec`.

use super::*;

/// `vm.memfd_noexec` starts at zero. Its recorded value is shared by all
/// processes of the runtime, including children and exec successors.
pub fn noexec_scope() -> Result<u32, errno::Errno> {
    let _guard = state_lock().map_err(|error| -error as i32)?;
    read_noexec_scope()
}

fn read_noexec_scope() -> Result<u32, errno::Errno> {
    let (host, area) = crate::vfs::lookup(NOEXEC_SYSCTL);
    if area != crate::vfs::Area::Kernfs {
        return Ok(0);
    }
    match aim_storage::kernfs::read(host) {
        Ok(bytes) => parse_noexec(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(errno::from_darwin(
            error.raw_os_error().unwrap_or(libc::EIO),
        )),
    }
}

fn parse_noexec(bytes: &[u8]) -> Result<u32, errno::Errno> {
    let text = std::str::from_utf8(bytes).map_err(|_| EINVAL)?;
    text.trim()
        .parse::<u32>()
        .ok()
        .filter(|&n| n <= 2)
        .ok_or(EINVAL)
}

pub fn open_noexec(flags: u64) -> i64 {
    let write = flags & 3 != 0;
    let id = cred::current();
    if write && id.uid[crate::sys::attrs::FS] != 0 && !cred::capable(CAP_DAC_OVERRIDE) {
        return -(errno::EACCES as i64);
    }
    let scope = match noexec_scope() {
        Ok(scope) => scope,
        Err(error) => return -(error as i64),
    };
    if !write {
        return crate::sys::control::snapshot(
            NOEXEC_SYSCTL,
            format!("{scope}\n").as_bytes(),
            flags,
        );
    }
    crate::sys::control::transaction(
        NOEXEC_SYSCTL,
        format!("{scope}\n").as_bytes(),
        flags,
        Some(crate::sys::knob::Knob::MemfdNoexec),
    )
}

pub(in crate::sys) fn write_noexec(bytes: &[u8]) -> Result<u32, errno::Errno> {
    if !cred::capable(CAP_SYS_ADMIN) {
        return Err(EPERM);
    }
    let value = parse_noexec(bytes)?;
    let _guard = state_lock().map_err(|error| -error as i32)?;
    let (host, area) = crate::vfs::lookup(NOEXEC_SYSCTL);
    if area != crate::vfs::Area::Kernfs {
        return Err(errno::EACCES);
    }
    let store = || -> std::io::Result<()> {
        std::fs::create_dir_all(host.parent().unwrap())?;
        aim_storage::kernfs::create(&host, 0o644, [])?;
        aim_storage::kernfs::write(&host, format!("{value}\n"))
    };
    store().map_err(|e| errno::from_darwin(e.raw_os_error().unwrap_or(libc::EIO)))?;
    Ok(value)
}

/// `check_sysctl_memfd_noexec`: a memfd asked for with neither MFD_EXEC
/// nor MFD_NOEXEC_SEAL gets MFD_NOEXEC_SEAL from scope 1 (NOEXEC_SEAL) up,
/// MFD_EXEC below; from scope 2 (NOEXEC_ENFORCED) one without
/// MFD_NOEXEC_SEAL is EACCES.
pub(super) fn noexec_flags(mut flags: u64, scope: u32) -> Result<u64, crate::errno::Errno> {
    const NOEXEC_SEAL: u32 = 1;
    const NOEXEC_ENFORCED: u32 = 2;
    if flags & (MFD_EXEC | MFD_NOEXEC_SEAL) == 0 {
        flags |= if scope >= NOEXEC_SEAL {
            MFD_NOEXEC_SEAL
        } else {
            MFD_EXEC
        };
    }
    if flags & MFD_NOEXEC_SEAL == 0 && scope >= NOEXEC_ENFORCED {
        return Err(crate::errno::EACCES);
    }
    Ok(flags)
}
