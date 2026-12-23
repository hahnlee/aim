//! Cgroup create and bind hooks in the INET socket owner.
//! A bounded interpreter for the image's read-only programs; no
//! program/map names or permission policy live in this owner. Linux sources:
//! kernel/bpf/cgroup.c and net/ipv4/af_inet.c / net/ipv6/af_inet6.c.
use super::*;
use crate::errno::{EACCES, EOPNOTSUPP, Errno};
use std::path::Path;

const SOCK: u32 = 9;
pub(super) const ATTACH: u32 = 2;

fn io(error: std::io::Error) -> Errno {
    errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO))
}
/// Resolve pseudo map FDs while the loader owns them. Shared objects last for
/// the boot, so their names retain map identity after close, unpin and exec.
pub(super) fn prepare(a: &[u32]) -> Result<Vec<u8>, i64> {
    if a[1] == 0 {
        return Err(-(EINVAL as i64));
    }
    if a[1] > 4096 {
        return Err(-(E2BIG as i64));
    }
    let pointer = a[2] as u64 | (a[3] as u64) << 32;
    let mut code = guest_bytes(pointer, a[1] as usize * 8)?;
    let mut refs = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        if code[pc] == 0x18 {
            if pc + 16 > code.len() {
                return Err(-(EINVAL as i64));
            }
            if code[pc + 1] >> 4 == 1 {
                let fd = i32::from_ne_bytes(code[pc + 4..pc + 8].try_into().unwrap());
                let pin = fdtab::pin_guest(fd).map_err(|e| -(e as i64))?;
                let fd = pin.descriptor().as_raw_fd();
                let (header, _) = read_header(fd).ok_or(-(EINVAL as i64))?;
                if header.kind != KIND_MAP {
                    return Err(-(EINVAL as i64));
                }
                // The key survives descriptor close and unpin.
                let name = object_name(fd).ok_or(-(EBADF as i64))?;
                let name = name.as_bytes();
                refs.extend_from_slice(&(name.len() as u32).to_ne_bytes());
                refs.extend_from_slice(name);
                // The reference table is indexed by instruction, not guest FD.
                code[pc + 4..pc + 8].copy_from_slice(&(pc as u32).to_ne_bytes());
            }
            pc += 8;
        }
        pc += 8;
    }
    code.extend(refs);
    Ok(code)
}

struct Program {
    code: Vec<u8>,
    maps: HashMap<usize, Kernel>,
}
impl Program {
    fn read(obj: &Object) -> Result<Self, Errno> {
        let h = obj.header().ok_or(EINVAL)?;
        if h.kind != KIND_PROG || !matches!(h.ty, SOCK | 18) || h.max_entries > 4096 {
            return Err(EINVAL);
        }

        let data =
            unsafe { std::slice::from_raw_parts(obj.address() as *const u8, h.data_len as usize) };
        let size = h.max_entries as usize * 8;
        let code = data.get(..size).ok_or(EINVAL)?.to_vec();
        let mut refs = data.get(size..).ok_or(EINVAL)?;
        let mut maps = HashMap::new();
        for (pc, insn) in code.chunks_exact(8).enumerate() {
            if insn[0] != 0x18 || insn[1] >> 4 != 1 {
                continue;
            }
            let len = u32::from_ne_bytes(refs.get(..4).ok_or(EINVAL)?.try_into().unwrap()) as usize;
            let name = refs.get(4..4 + len).ok_or(EINVAL)?;
            refs = &refs[4 + len..];
            let path = objects_dir().join(std::ffi::OsStr::from_bytes(name));
            let map = mapped_object(Object::by_key(&path).map_err(io)?)
                .map_err(|error| (-error) as Errno)?;
            maps.insert(pc * 8, Kernel(map));
        }
        let p = Self { code, maps };
        p.validate()?;
        Ok(p)
    }

    fn validate(&self) -> Result<(), Errno> {
        let count = self.code.len() / 8;
        let mut pc = 0;
        while pc < count {
            let i = &self.code[pc * 8..pc * 8 + 8];
            if i[1] & 15 > 10 || i[1] >> 4 > 10 {
                return Err(EINVAL);
            }
            let imm = i32::from_ne_bytes(i[4..8].try_into().unwrap());
            match i[0] {
                0x18 if pc + 1 < count && self.code[(pc + 1) * 8] == 0 => pc += 1,
                0x07 | 0x57 | 0x5f | 0x67 | 0x6f | 0x77 | 0x7f | 0x97 | 0xa7 | 0xb7 | 0xbf
                | 0x63 | 0x61 | 0x71 | 0x79 | 0x95 => {}
                0x85 if matches!(imm, 1 | 15) => {}
                0x05 | 0x15 | 0x25 | 0x55 | 0x65 => {
                    let off = i16::from_ne_bytes(i[2..4].try_into().unwrap());
                    if off < 0 || pc + 1 + off as usize >= count {
                        return Err(EINVAL);
                    }
                }
                _ => return Err(EOPNOTSUPP),
            }
            pc += 1;
        }
        Ok(())
    }

    fn run(&self, uid: u32, gid: u32, context: &[u8]) -> Result<u64, Errno> {
        // Virtual offsets only: no register can address host/guest memory.
        // Offset 0 is NULL. r10 points one past the 512-byte BPF stack.
        let mut memory = Vec::with_capacity(1024);
        memory.resize(513, 0);
        let mut r = [0u64; 11];
        r[10] = 513;
        r[1] = 513;
        memory.extend_from_slice(context);
        let mut pc = 0usize;
        for _ in 0..4096 {
            let i = self.code.get(pc * 8..pc * 8 + 8).ok_or(EINVAL)?;
            let (dst, src) = ((i[1] & 15) as usize, (i[1] >> 4) as usize);
            let off = i16::from_ne_bytes(i[2..4].try_into().unwrap()) as i64;
            let imm = i32::from_ne_bytes(i[4..8].try_into().unwrap()) as i64 as u64;
            pc += 1;
            match i[0] {
                0x18 => {
                    let hi = self.code.get(pc * 8 + 4..pc * 8 + 8).ok_or(EINVAL)?;
                    r[dst] = imm as u32 as u64
                        | (u32::from_ne_bytes(hi.try_into().unwrap()) as u64) << 32;
                    pc += 1;
                }
                0xb7 => r[dst] = imm,
                0xbf => r[dst] = r[src],
                0x07 => r[dst] = r[dst].wrapping_add(imm),
                0x57 => r[dst] &= imm,
                0x5f => r[dst] &= r[src],
                0x67 => r[dst] <<= imm & 63,
                0x6f => r[dst] <<= r[src] & 63,
                0x77 => r[dst] >>= imm & 63,
                0x7f => r[dst] >>= r[src] & 63,
                0xa7 => r[dst] ^= imm,
                0x97 => {
                    if imm != 0 {
                        r[dst] %= imm;
                    }
                }
                0x63 | 0x61 | 0x71 | 0x79 => {
                    let at = r[dst_if_load(i[0], dst, src)].wrapping_add_signed(off) as usize;
                    if at == 0 {
                        return Err(EACCES);
                    }
                    if i[0] == 0x63 {
                        // STX W is permitted only on the BPF stack.
                        memory
                            .get_mut(at..at.checked_add(4).ok_or(EACCES)?)
                            .filter(|_| at + 4 <= 513)
                            .ok_or(EACCES)?
                            .copy_from_slice(&(r[src] as u32).to_ne_bytes());
                    } else {
                        let size = match i[0] {
                            0x61 => 4,
                            0x79 => 8,
                            _ => 1,
                        };
                        let bytes = memory
                            .get(at..at.checked_add(size).ok_or(EACCES)?)
                            .ok_or(EACCES)?;
                        let mut value = [0; 8];
                        value[..size].copy_from_slice(bytes);
                        r[dst] = u64::from_ne_bytes(value);
                    }
                }
                0x05 => pc += off as usize,
                0x15 | 0x25 | 0x55 | 0x65 => {
                    let jump = match i[0] {
                        0x15 => r[dst] == imm,
                        0x25 => r[dst] > imm,
                        0x55 => r[dst] != imm,
                        _ => (r[dst] as i64) > (imm as i64),
                    };
                    if jump {
                        pc += off as usize;
                    }
                }
                0x85 if imm == 15 => r[0] = uid as u64 | (gid as u64) << 32,
                0x85 if imm == 1 => {
                    let map = self.maps.get(&(r[1] as usize)).ok_or(EINVAL)?;
                    let at = usize::try_from(r[2]).map_err(|_| EACCES)?;
                    let len = map.0.params().key_size as usize;
                    if at == 0 {
                        return Err(EACCES);
                    }
                    let key = memory
                        .get(at..at.checked_add(len).ok_or(EACCES)?)
                        .ok_or(EACCES)?;
                    r[0] = match map.lookup(key) {
                        None => 0,
                        Some(value) => {
                            let pointer = memory.len() as u64;
                            memory.extend(value);
                            pointer
                        }
                    };
                }
                0x95 => return Ok(r[0]),
                _ => return Err(EINVAL),
            }
        }
        Err(E2BIG)
    }
}
fn dst_if_load(op: u8, dst: usize, src: usize) -> usize {
    if op != 0x63 { src } else { dst }
}

fn identity(group: &Path, root: &Path) -> Result<String, Errno> {
    use std::os::macos::fs::MetadataExt;
    group.strip_prefix(root).map_err(|_| EBADF)?;
    let stat = std::fs::metadata(group).map_err(io)?;
    // Cgroup identity, rather than its reusable pathname. Birth time also
    // distinguishes a removed directory if Darwin reuses its inode.
    Ok(format!(
        "{}-{}-{}-{}",
        stat.st_dev(),
        stat.st_ino(),
        stat.st_birthtime(),
        stat.st_birthtime_nsec()
    ))
}

fn attachment(group: &Path, root: &Path, hook: u32) -> Result<PathBuf, Errno> {
    Ok(directory(hook).join(identity(group, root)?))
}
fn directory(hook: u32) -> PathBuf {
    PathBuf::from(if hook == ATTACH {
        "sock-create".into()
    } else {
        format!("sock-{hook}")
    })
}

/// flags=0 is Linux's single, non-overridable attachment mode. Other modes
/// are explicitly unsupported; they must not report a successful attachment.
pub(super) fn attach(a: &[u32], detach: bool) -> Result<(), Errno> {
    let hook = a[2];
    if a[3] & !7 != 0 {
        return Err(EINVAL);
    }
    if a[3] != 0 {
        return Err(EOPNOTSUPP);
    }
    let target = fdtab::pin_guest(a[0] as i32)?;
    let root = vfs::kernel_fs_root("cgroup2").ok_or(EBADF)?;
    let root = root.canonicalize().map_err(io)?;
    let path = object_path(target.descriptor().as_raw_fd()).ok_or(EBADF)?;
    let group = Path::new(std::ffi::OsStr::from_bytes(path.as_bytes()))
        .canonicalize()
        .map_err(io)?;
    if !group.is_dir() {
        return Err(EBADF);
    }
    let path = attachment(&group, &root, hook)?;
    let mut hooks = Hooks::open(&objects_dir()).map_err(io)?;
    let program = if a[1] != 0 || !detach {
        Some(fdtab::pin_guest(a[1] as i32)?)
    } else {
        None
    };
    if detach {
        if let Some(p) = program {
            let (a, _) = read_header(p.descriptor().as_raw_fd()).ok_or(EINVAL)?;
            if Some(a.id) != hooks.access(&path, None, false).map_err(io)? {
                return Err(ENOENT);
            }
        }
        return hooks
            .access(&path, None, true)
            .map_err(io)?
            .map(|_| ())
            .ok_or(ENOENT);
    }
    let program = program.unwrap();
    let fd = program.descriptor().as_raw_fd();
    let (header, _) = read_header(fd).ok_or(EINVAL)?;
    let expected = u32::from_ne_bytes(header._pad[..4].try_into().unwrap());
    let ty = if hook == ATTACH { SOCK } else { 18 };
    if header.kind != KIND_PROG
        || header.ty != ty
        || (expected != hook && (ty != SOCK || expected != 0))
    {
        return Err(EINVAL);
    }
    program_for(header.id)?;
    for ancestor in group
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(&root))
    {
        if hooks
            .access(&attachment(ancestor, &root, hook)?, None, false)
            .map_err(io)?
            .is_some()
        {
            return Err(EPERM);
        }
    }
    fn has_program(hooks: &mut Hooks, group: &Path, root: &Path, hook: u32) -> Result<bool, Errno> {
        for entry in std::fs::read_dir(group).map_err(io)? {
            let entry = entry.map_err(io)?;
            if entry.file_type().map_err(io)?.is_dir()
                && (hooks
                    .access(&attachment(&entry.path(), root, hook)?, None, false)
                    .map_err(io)?
                    .is_some()
                    || has_program(hooks, &entry.path(), root, hook)?)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    if has_program(&mut hooks, &group, &root, hook)? {
        return Err(EPERM);
    }
    hooks.access(&path, Some(header.id), false).map_err(io)?;
    Ok(())
}

/// Run the creation program of the calling task's nearest cgroup that has
/// one, and return the identities of its cgroup and those above it. Socket
/// cgroup ancestry is fixed at creation (sock_cgroup_ptr), even if the task
/// migrates or passes the socket to a different process.
pub(crate) fn create() -> Result<Vec<String>, Errno> {
    let Some(root) = vfs::kernel_fs_root("cgroup2") else {
        return Ok(Vec::new());
    };
    let root = root.canonicalize().map_err(io)?;
    let group = super::super::cgroup::group_in(&root, super::super::thread::gettid() as i32);
    let groups = root
        .join(group.trim_start_matches('/'))
        .ancestors()
        .take_while(|p| p.starts_with(&root))
        .map(|p| identity(p, &root))
        .collect::<Result<Vec<_>, _>>()?;
    let hook = directory(ATTACH);
    for group in &groups {
        let Some(id) = Hooks::open(&objects_dir())
            .map_err(io)?
            .access(&hook.join(group), None, false)
            .map_err(io)?
        else {
            continue;
        };
        let (uid, gid) = super::super::attrs::ids(super::super::attrs::REAL);
        if program_for(id)?.run(uid, gid, &[])? != 1 {
            return Err(EPERM);
        }
        break;
    }
    Ok(groups)
}

// Program extents are immutable for the boot. Resolve the attachment on
// every call, but decode each program once. Its map references stay live.
use std::sync::Arc;
static BIND_PROGRAMS: Mutex<Option<HashMap<u64, Arc<Program>>>> = Mutex::new(None);
fn program_for(id: u32) -> Result<Arc<Program>, Errno> {
    let obj = Object::get(&objects_dir(), id).map_err(io)?;
    if let Some(p) = BIND_PROGRAMS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&obj.address()))
        .cloned()
    {
        return Ok(p);
    }
    let program = Arc::new(Program::read(&obj)?);
    let mut cache = BIND_PROGRAMS.lock().unwrap();
    let programs = cache.get_or_insert_with(HashMap::new);
    if programs.len() >= 64 {
        programs.clear()
    }
    programs.insert(obj.address(), program.clone());
    Ok(program)
}
pub(crate) fn bind(
    groups: &[String],
    family: u32,
    protocol: u32,
    ty: u32,
    address: &[u8],
) -> Result<(), Errno> {
    let hook = match family {
        2 => 8,
        10 => 9,
        _ => return Err(EINVAL),
    };
    // bpf_sock_addr UAPI. user_port is a zero-extended __be16, not ntohs.
    let mut context = [0; 72];
    context[..4].copy_from_slice(
        &(u16::from_ne_bytes(address[..2].try_into().unwrap()) as u32).to_ne_bytes(),
    );
    if family == 2 {
        context[4..8].copy_from_slice(&address[4..8]);
    } else {
        context[8..24].copy_from_slice(&address[8..24]);
    }
    context[24..28].copy_from_slice(
        &(u16::from_ne_bytes(address[2..4].try_into().unwrap()) as u32).to_ne_bytes(),
    );
    for (offset, value) in [(28, family), (32, ty), (36, protocol)] {
        context[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
    }
    let dir = directory(hook);
    for group in groups {
        let path = dir.join(group);
        let Some(id) = Hooks::open(&objects_dir())
            .map_err(io)?
            .access(&path, None, false)
            .map_err(io)?
        else {
            continue;
        };
        // Linux sock_addr returns EPERM unless bit 0 allows the operation.
        let (uid, gid) = super::super::attrs::ids(super::super::attrs::REAL);
        return if program_for(id)?.run(uid, gid, &context)? & 1 != 0 {
            Ok(())
        } else {
            Err(EPERM)
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests;
