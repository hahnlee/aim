//! Socket addresses: Linux's `sockaddr`s to and from the host's, and the
//! paths unix sockets stand at.

use super::create::Cred;
use super::*;

pub(super) const FRAME: usize = 16;

pub(super) const DGRAM_MAGIC: u32 = 0x5243_584c; // "LXCR"

pub(super) fn header(first: u32, c: Cred) -> [u8; FRAME] {
    let mut h = [0u8; FRAME];
    h[0..4].copy_from_slice(&first.to_le_bytes());
    h[4..8].copy_from_slice(&c.pid.to_le_bytes());
    h[8..12].copy_from_slice(&c.uid.to_le_bytes());
    h[12..16].copy_from_slice(&c.gid.to_le_bytes());
    h
}

pub(super) fn parse_header(h: &[u8; FRAME]) -> (u32, Cred) {
    let w = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    (
        w(0),
        Cred {
            pid: w(4) as i32,
            uid: w(8),
            gid: w(12),
        },
    )
}

// ---- addresses ------------------------------------------------------------

unsafe extern "C" {
    /// Sets the calling thread's working directory; -1 returns it to the
    /// process's.
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// Where an address points on the host.
pub(in crate::sys) enum Target {
    /// A ready Darwin sockaddr.
    Host(Vec<u8>),
    /// An AF_UNIX name relative to a directory.
    UnixAt { dir: PathBuf, name: Vec<u8> },
    /// An AF_UNIX address with no name (Linux autobind).
    Unnamed,
}

pub(super) fn sun(name: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; std::mem::size_of::<libc::sockaddr_un>()];
    v[0] = v.len() as u8;
    v[1] = libc::AF_UNIX as u8;
    v[2..2 + name.len()].copy_from_slice(name);
    v
}

/// Run `f` with the host sockaddr of `t`.
pub(in crate::sys) fn with_target(
    t: &Target,
    f: impl FnOnce(*const libc::sockaddr, u32) -> i64,
) -> i64 {
    match t {
        Target::Host(sa) => f(sa.as_ptr().cast(), sa.len() as u32),
        Target::Unnamed => -(EINVAL as i64),
        Target::UnixAt { dir, name } => {
            let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
                return -(EINVAL as i64);
            };
            // SAFETY: a directory fd made this thread's cwd for one call,
            // then restored.
            unsafe {
                let dfd = libc::open(
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                );
                if dfd < 0 {
                    return -(errno::last() as i64);
                }
                if pthread_fchdir_np(dfd) != 0 {
                    let e = errno::last();
                    libc::close(dfd);
                    return -(e as i64);
                }
                let sa = sun(name);
                let r = f(sa.as_ptr().cast(), sa.len() as u32);
                let e = errno::last();
                pthread_fchdir_np(-1);
                libc::close(dfd);
                if r < 0 { -(e as i64) } else { r }
            }
        }
    }
}

/// Directory holding abstract-namespace sockets: one per guest instance.
pub(super) fn abstract_dir() -> PathBuf {
    let d = match vfs::runtime_dir() {
        Some(r) => r.join("abstract"),
        None => {
            use sha2::Digest;
            let h = sha2::Sha256::digest(vfs::root().as_os_str().as_bytes());
            let tag: String = h[..6].iter().map(|b| format!("{b:02x}")).collect();
            // SAFETY: trivial.
            std::env::temp_dir().join(format!("linux-abi-abstract-{}-{tag}", unsafe {
                libc::getuid()
            }))
        }
    };
    let _ = std::fs::create_dir_all(&d);
    d
}

pub(super) fn escape(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &b in name {
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            out.push(b);
        } else {
            out.extend_from_slice(format!("%{b:02x}").as_bytes());
        }
    }
    if out.len() > 100 {
        use sha2::Digest;
        let h = sha2::Sha256::digest(name);
        out = h
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into_bytes();
    }
    out
}

pub(super) fn unescape(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < name.len() {
        if name[i] == b'%'
            && i + 2 < name.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&name[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(name[i]);
            i += 1;
        }
    }
    out
}

pub(in crate::sys) fn host_target_of_path(host: &Path) -> Target {
    let bytes = host.as_os_str().as_bytes();
    if bytes.len() < 104 {
        return Target::Host(sun(bytes));
    }
    Target::UnixAt {
        dir: host.parent().map(Path::to_path_buf).unwrap_or_default(),
        name: host
            .file_name()
            .map(|n| n.as_bytes().to_vec())
            .unwrap_or_default(),
    }
}

/// Whether `addr` is an AF_INET6 address for an AF_INET socket, which
/// Linux refuses with EAFNOSUPPORT (Darwin: EINVAL). libcore relies on it:
/// it tries a v4-mapped IPv6 address first and falls back to AF_INET on
/// that errno.
pub(super) fn family_mismatch(fd: i32, addr: &[u8]) -> bool {
    if addr.len() < 2 || u16::from_le_bytes([addr[0], addr[1]]) != L_AF_INET6 {
        return false;
    }
    let mut sa: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as u32;
    // SAFETY: getsockname into local storage.
    unsafe {
        libc::getsockname(
            fd,
            (&mut sa as *mut libc::sockaddr_storage).cast(),
            &mut len,
        )
    };
    sa.ss_family as i32 == libc::AF_INET
}

/// unix(7): binding a path makes a socket file in its directory
/// (`vfs_mknod`: write and search on the directory), and connecting or
/// sending to one needs write permission on it (`unix_find_bsd`).
fn path_socket_permission(
    r: &vfs::Resolved,
    bind: bool,
    id: &crate::sys::cred::Identity,
) -> Result<(), errno::Errno> {
    if !crate::sys::attrs::recording() {
        return Ok(());
    }
    let (stat, want) = if bind {
        (crate::sys::fs::stat_resolved_parent(r), 3)
    } else {
        (
            crate::sys::fs::stat_resolved(r, true).map_err(|error| (-error) as errno::Errno),
            2,
        )
    };
    let stat = match stat {
        Ok(stat) => stat,
        // A missing socket file is the connect's own ENOENT.
        Err(errno::ENOENT) if !bind => return Ok(()),
        Err(error) => return Err(error),
    };
    if crate::sys::attrs::permits(&stat, want, id, crate::sys::attrs::FS) {
        Ok(())
    } else {
        Err(errno::EACCES)
    }
}

/// A socket file a guest bound belongs to it (`unix_bind_bsd`: mode
/// `0777 & ~umask`, the binder's fs ids).
pub(super) fn record_bound(name: &[u8]) -> Result<(), errno::Errno> {
    if !crate::sys::attrs::recording() {
        return Ok(());
    }
    if name.get(..2) != Some(&L_AF_UNIX.to_le_bytes()[..]) {
        return Ok(());
    }
    let Some(guest) = unix_path_of(name) else {
        return Ok(());
    };
    let r = vfs::resolve(vfs::LINUX_AT_FDCWD, guest.as_bytes(), false)?;
    crate::sys::attrs::created(
        crate::sys::attrs::Host::Path(&r.host),
        || r.guest.clone(),
        Some(0o777 & !crate::sys::pstate::current_umask()),
    )
}

/// `sin6_scope_id` in a `sockaddr_in6`.
const SCOPE: std::ops::Range<usize> = 24..28;

/// The scope of a `sockaddr_in6`, the guest's index of an interface, as the
/// host's. Linux looks at it only where the address needs one
/// (`__ipv6_addr_needs_scope_id`).
fn host_scope(sa: &mut [u8]) -> Result<(), errno::Errno> {
    let index = u32::from_ne_bytes(sa[SCOPE].try_into().unwrap());
    let link_local = sa[8] == 0xfe && sa[9] & 0xc0 == 0x80;
    let link_multicast = sa[8] == 0xff && matches!(sa[9] & 0xf, 1 | 2);
    let host = match index {
        0 => 0,
        _ if !link_local && !link_multicast => 0,
        _ => {
            let link = crate::sys::netif::by_index(index).ok_or(errno::ENODEV)?;
            crate::sys::netif::host_index_of(&link.name)?
        }
    };
    sa[SCOPE].copy_from_slice(&host.to_ne_bytes());
    Ok(())
}

/// Translate a guest sockaddr. `bind`: the last path component is not
/// followed. Returns the target and the guest name to remember.
pub(super) fn target_of(ptr: u64, len: u32, bind: bool) -> Result<(Target, Vec<u8>), i64> {
    if ptr == 0 || !(2..=128).contains(&len) {
        return Err(-(EINVAL as i64));
    }
    // SAFETY: guest sockaddr of `len` bytes.
    let g = user_try!(crate::sys::user_memory::read_exact(ptr, len as usize));
    let fam = u16::from_le_bytes([g[0], g[1]]);
    match fam {
        L_AF_UNIX => {
            let path = &g[2..];
            if path.is_empty() {
                return Ok((Target::Unnamed, g));
            }
            if path[0] == 0 {
                let name = escape(&path[1..]);
                return Ok((
                    Target::UnixAt {
                        dir: abstract_dir(),
                        name,
                    },
                    g,
                ));
            }
            let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            let id = crate::sys::cred::current();
            let search = |directory: &str, known: Option<&libc::stat>| {
                crate::sys::attrs::search(directory, &id, crate::sys::attrs::FS, known)
            };
            // bind makes the socket's inode.
            let r = if bind {
                vfs::resolve_checked_new(vfs::LINUX_AT_FDCWD, &path[..end], false, search)
            } else {
                vfs::resolve_checked(vfs::LINUX_AT_FDCWD, &path[..end], true, search)
            }
            .map_err(|e| -(e as i64))?;
            if bind && r.read_only() {
                return Err(-(libc::EROFS as i64));
            }
            path_socket_permission(&r, bind, &id).map_err(|e| -(e as i64))?;
            let host = PathBuf::from(std::ffi::OsStr::from_bytes(r.host.as_bytes()));
            let mut name = (L_AF_UNIX).to_le_bytes().to_vec();
            name.extend_from_slice(r.guest.as_bytes());
            name.push(0);
            Ok((host_target_of_path(&host), name))
        }
        L_AF_INET if len >= 16 => {
            let mut h = g[..16].to_vec();
            h[0] = 16;
            h[1] = libc::AF_INET as u8;
            Ok((Target::Host(h), g))
        }
        L_AF_INET6 if len >= 24 => {
            let mut h = vec![0u8; 28];
            h[..len.min(28) as usize].copy_from_slice(&g[..len.min(28) as usize]);
            h[0] = 28;
            h[1] = libc::AF_INET6 as u8;
            // A guest address on eth0 is the Mac's to the host (`nat66`).
            crate::sys::nat66::translate(&mut h, crate::sys::nat66::to_host);
            host_scope(&mut h).map_err(|error| -(error as i64))?;
            Ok((Target::Host(h), g))
        }
        L_AF_INET | L_AF_INET6 => Err(-(EINVAL as i64)),
        _ => Err(-EAFNOSUPPORT),
    }
}

/// Whether a Linux sockaddr is an AF_UNIX abstract name.
pub(super) fn is_abstract(addr: &[u8]) -> bool {
    addr.len() > 2 && addr[..2] == L_AF_UNIX.to_le_bytes() && addr[2] == 0
}

/// Guest path of a Linux AF_UNIX sockaddr with a filesystem name.
pub(super) fn unix_path_of(addr: &[u8]) -> Option<String> {
    let p = addr.get(2..)?;
    if p.first().is_none_or(|&c| c == 0) {
        return None;
    }
    let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
    Some(String::from_utf8_lossy(&p[..end]).into_owned())
}

/// A Linux sockaddr for a host one.
pub(super) fn linux_addr_of_host(sa: &libc::sockaddr_storage, len: u32) -> Option<Vec<u8>> {
    // SAFETY: viewing the storage the kernel filled.
    let raw = unsafe {
        std::slice::from_raw_parts(
            (sa as *const libc::sockaddr_storage).cast::<u8>(),
            (len as usize).min(std::mem::size_of::<libc::sockaddr_storage>()),
        )
    };
    if raw.len() < 2 {
        return Some(L_AF_UNIX.to_le_bytes().to_vec());
    }
    let (fam, rest) = (raw[1] as i32, &raw[2..]);
    let lfam = match fam {
        libc::AF_UNIX => L_AF_UNIX,
        libc::AF_INET => L_AF_INET,
        libc::AF_INET6 => L_AF_INET6,
        _ => return None,
    };
    let mut out = lfam.to_le_bytes().to_vec();
    if fam != libc::AF_UNIX {
        out.extend_from_slice(rest);
        if fam == libc::AF_INET6 {
            // The Mac's address is the guest's own on eth0 (`nat66`).
            crate::sys::nat66::translate(&mut out, crate::sys::nat66::to_guest);
            if let Some(scope) = out.get_mut(SCOPE) {
                let index = u32::from_ne_bytes((&*scope).try_into().unwrap());
                scope.copy_from_slice(&crate::sys::netif::guest_index_of(index).to_ne_bytes());
            }
        }
        return Some(out);
    }
    let end = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
    let path = std::ffi::OsStr::from_bytes(&rest[..end]);
    if path.is_empty() {
        return Some(out);
    }
    let host = Path::new(path);
    let adir = abstract_dir();
    // `with_target` binds an abstract name relative to its directory.
    let name = if host.is_absolute() {
        host.strip_prefix(&adir).ok()
    } else {
        Some(host).filter(|name| adir.join(name).symlink_metadata().is_ok())
    };
    if let Some(name) = name {
        out.push(0);
        out.extend_from_slice(&unescape(name.as_os_str().as_bytes()));
        return Some(out);
    }
    match vfs::guest_path_of_host(host) {
        Some(g) if host.is_absolute() => out.extend_from_slice(g.as_bytes()),
        _ => out.extend_from_slice(path.as_bytes()),
    }
    out.push(0);
    Some(out)
}

/// Store a Linux sockaddr into guest (addr, *addrlen), Linux-style: the
/// length written back is the full length even when truncated.
pub(super) fn put_addr(addr: &[u8], out: u64, outlen: u64) -> Result<(), i32> {
    // SAFETY: guest socklen_t and buffer of that many bytes.
    {
        let Ok(cap) = usize::try_from(user_read!(outlen, i32)) else {
            return Err(EINVAL);
        };
        user_try!(unsafe {
            crate::sys::user_memory::copy_bytes(
                addr.as_ptr() as *const u8,
                out as *mut u8,
                cap.min(addr.len()),
            )
        });
        user_write!(outlen, u32, addr.len() as u32);
    }
    Ok(())
}
