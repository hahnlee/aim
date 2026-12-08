//! Host-call module [`aim_hostcall::module::DISPLAY`]: the host side of
//! the composer HAL (`docs/composer.md`).
//!
//! The window lives in the display server, `aim-display` (this crate's
//! binary), not in the composer's process: AppKit needs the main thread,
//! which `linux-run` gives to the guest. The module connects to the server
//! named by `linux-run --display` and forwards the composer's requests
//! ([`wire`]). A buffer travels once, as its memfd over `SCM_RIGHTS`; the
//! server maps the same memory, so nothing is copied. A present carries its
//! fences the same way: the acquire fence the server waits for, and the
//! writer of the present fence it signals once the frame is on screen. The
//! guest gets the connection itself to read vsync events from.
//!
//! The guest's task bridge (`docs/windows.md`) gets a connection of its own
//! ([`FN_WINDOWS`]) and exchanges window records on it directly.

pub mod animation;
pub mod density;
pub mod input;
pub mod layers;
pub mod media;
pub mod notify;
pub mod screen;
pub mod shell;
pub mod text_input;
pub mod unixsock;
pub mod windows;
pub mod wire;

use aim_storage::{private_fd::PrivateFd, socket_inode::Receipt};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use aim_hostcall::display::{
    Buffer, Connect, Cursor, FN_CONNECT, FN_CURSOR, FN_IMPORT, FN_LAYERS, FN_PRESENT, FN_RELEASE,
    FN_SET_VSYNC, FN_WINDOWS, Import, Layer, Layers, Present, SetVsync, VERSION, Windows,
};
use aim_hostcall::{HostModule, args_mut, errno, module};
use wire::Request;

/// The software display clock, in Hz. Physical modes use the host display link.
pub const DEFAULT_HEADLESS_REFRESH_RATE: u16 = 60;

pub fn parse_headless_refresh_rate(value: &str) -> Result<u16, &'static str> {
    value
        .parse::<u16>()
        .ok()
        .filter(|hz| (1..=1000).contains(hz) && value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("--refresh-rate needs an integer from 1 to 1000 Hz")
}

pub static MODULE: HostModule = HostModule {
    id: module::DISPLAY,
    name: "display",
    version: VERSION,
    call,
};

static SERVER: OnceLock<PathBuf> = OnceLock::new();

/// The display server's socket (`linux-run --display SOCKET`). Without it
/// [`FN_CONNECT`] fails with `ENODEV`.
pub fn set_server(socket: &Path) {
    let _ = SERVER.set(socket.to_owned());
}

/// The module's end of the connection, for requests.
pub struct Hooks {
    pub allocated: fn(BorrowedFd<'_>) -> Result<Receipt, i32>,
    pub publish: fn(BorrowedFd<'_>, Receipt) -> Result<i32, i32>,
}
static HOOKS: OnceLock<Hooks> = OnceLock::new();
pub fn set_hooks(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}
struct NativeStream {
    fd: PrivateFd,
    receipt: Receipt,
}
impl AsFd for NativeStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
static CONNECTION: Mutex<Option<NativeStream>> = Mutex::new(None);

fn neg(e: i32) -> i64 {
    -(e as i64)
}

unsafe fn call(func: u32, args: u64, len: u64) -> i64 {
    // SAFETY (all arms): the registry passes the guest's argument block.
    let r = match func {
        FN_CONNECT => unsafe { args_mut::<Connect>(args, len) }.map(connect),
        FN_IMPORT => unsafe { args_mut::<Import>(args, len) }.map(|i| import(i)),
        FN_PRESENT => unsafe { args_mut::<Present>(args, len) }.map(present),
        FN_RELEASE => unsafe { args_mut::<Buffer>(args, len) }.map(|b| {
            request(
                &Request {
                    op: wire::OP_RELEASE,
                    id: b.id,
                    ..Default::default()
                },
                &[],
            )
        }),
        FN_SET_VSYNC => unsafe { args_mut::<SetVsync>(args, len) }.map(|v| {
            request(
                &Request {
                    op: wire::OP_SET_VSYNC,
                    flag: (v.enabled != 0) as u32,
                    ..Default::default()
                },
                &[],
            )
        }),
        FN_WINDOWS => unsafe { args_mut::<Windows>(args, len) }.map(windows),
        FN_CURSOR => unsafe { args_mut::<Cursor>(args, len) }.map(|c| cursor(c)),
        FN_LAYERS => unsafe { args_mut::<Layers>(args, len) }.map(layers),
        _ => Err(neg(errno::ENOSYS)),
    };
    r.unwrap_or_else(|e| e)
}

fn private_connect(path: &Path) -> std::io::Result<PrivateFd> {
    let descriptor = PrivateFd::allocate(|| {
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    })?;
    // Only allocation/adoption holds the descriptor lifecycle admission.
    unixsock::connect_fd(descriptor.as_raw_fd(), path)?;
    Ok(descriptor)
}

/// Connect to the server, send `hello` and read its answer.
fn open<T: Copy + Default>(hello: &Request) -> Result<(NativeStream, T), i64> {
    let path = SERVER.get().ok_or(neg(errno::ENODEV))?;
    let hooks = HOOKS.get().ok_or(neg(errno::ENODEV))?;
    let stream = private_connect(path).map_err(|_| neg(errno::ECONNREFUSED))?;
    let receipt = (hooks.allocated)(stream.as_fd()).map_err(neg)?;
    let stream = NativeStream {
        fd: stream,
        receipt,
    };
    // A write after the server has gone must fail, not raise SIGPIPE.
    let on: libc::c_int = 1;
    // SAFETY: setsockopt on our socket with a local int.
    unsafe {
        libc::setsockopt(
            stream.fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&on as *const libc::c_int).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    // The server answers at once; a hung one must not hang the guest.
    let timeout = libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            stream.fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    match wire::send(stream.as_fd(), wire::bytes(hello), None)
        .and_then(|()| wire::recv_record::<T>(stream.as_fd()))
    {
        Ok(Some(answer)) => {
            let timeout = libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            };
            unsafe {
                libc::setsockopt(
                    stream.fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&timeout as *const libc::timeval).cast(),
                    size_of::<libc::timeval>() as libc::socklen_t,
                );
            }
            Ok((stream, answer))
        }
        _ => Err(neg(errno::ECONNREFUSED)),
    }
}

/// The composer's mode through an independent native observer connection.
/// No guest descriptor is published and no composer state is reset.
pub fn display_info(socket: &Path) -> std::io::Result<Connect> {
    let stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    wire::send(
        stream.as_fd(),
        wire::bytes(&Request {
            op: wire::OP_VSYNC_OBSERVER,
            id: wire::VERSION,
            ..Default::default()
        }),
        None,
    )?;
    wire::recv_record(stream.as_fd())?.ok_or_else(|| std::io::ErrorKind::UnexpectedEof.into())
}

/// A guest fd for our end of `stream`; we keep the original.
fn give_to_guest(stream: &NativeStream) -> Result<i64, i64> {
    let hooks = HOOKS.get().ok_or(neg(errno::ENODEV))?;
    (hooks.publish)(stream.as_fd(), stream.receipt)
        .map(|fd| fd as i64)
        .map_err(neg)
}

fn connect(out: &mut Connect) -> i64 {
    let hello = Request {
        op: wire::OP_HELLO,
        flag: out.display,
        id: wire::VERSION,
        ..Default::default()
    };
    let r = open::<Connect>(&hello).and_then(|(stream, info)| {
        let guest = give_to_guest(&stream)?;
        *out = Connect {
            display: out.display,
            ..info
        };
        *CONNECTION.lock().unwrap() = Some(stream);
        Ok(guest)
    });
    r.unwrap_or_else(|e| e)
}

/// The task bridge's connection: the guest reads and writes it directly,
/// so the module keeps nothing of it.
fn windows(out: &mut Windows) -> i64 {
    let hello = Request {
        op: wire::OP_WINDOWS,
        id: wire::VERSION,
        ..Default::default()
    };
    let r = open::<Windows>(&hello).and_then(|(stream, info)| {
        let guest = give_to_guest(&stream)?;
        *out = info;
        Ok(guest)
    });
    r.unwrap_or_else(|e| e)
}

fn import(i: &Import) -> i64 {
    // SAFETY: F_GETFD only checks that the guest's fd is open.
    if unsafe { libc::fcntl(i.fd, libc::F_GETFD) } < 0 {
        return neg(errno::EBADF);
    }
    if i.width == 0 || i.height == 0 || i.length == 0 {
        return neg(errno::EINVAL);
    }
    request(
        &Request {
            op: wire::OP_IMPORT,
            id: i.id,
            import: *i,
            ..Default::default()
        },
        &[i.fd],
    )
}

/// Send the present with the present fence's writer (and the acquire
/// fence); the guest gets the present fence.
fn present(p: &mut Present) -> i64 {
    // SAFETY: F_GETFD only checks that the guest's fd is open.
    if p.acquire >= 0 && unsafe { libc::fcntl(p.acquire, libc::F_GETFD) } < 0 {
        return neg(errno::EBADF);
    }
    let Ok((fence, writer)) = aim_sync_file::pair() else {
        return neg(errno::ENOMEM);
    };
    let mut fds = vec![writer.as_raw_fd()];
    let mut flag = 0;
    if p.acquire >= 0 {
        // SAFETY: open, checked above; borrowed for this call.
        let acquire = unsafe { BorrowedFd::borrow_raw(p.acquire) }.try_clone_to_owned();
        let Ok(acquire) = acquire else {
            return neg(errno::ENOMEM);
        };
        fds.push(acquire.as_raw_fd());
        flag |= wire::PRESENT_ACQUIRE;
        if hold_until_shown(acquire, fence.as_fd()).is_err() {
            return neg(errno::ENOMEM);
        }
    }
    let r = request(
        &Request {
            op: wire::OP_PRESENT,
            flag,
            id: p.id,
            ..Default::default()
        },
        &fds,
    );
    if r != 0 {
        // Unsent: dropping the writer fails the fence.
        return r;
    }
    // The server has its own copy of the writer now.
    writer.sent();
    p.present = match aim_sync_file::give_to_guest(fence) {
        Ok(fd) => fd,
        Err(error) => return neg(error),
    };
    0
}

/// Keep an acquire fence sent to the server open until the frame's present
/// fence `shown` signals. A unix socket whose only reference is a message in
/// flight can be taken for garbage by Darwin's unix domain socket collector
/// while the server receives it, which flushes it: the server would read
/// the fence as failed, so signaled, and show the frame before its content
/// (#785). The guest may close its fence right after the call, and a merge
/// is ours alone.
fn hold_until_shown(acquire: OwnedFd, shown: BorrowedFd) -> std::io::Result<()> {
    aim_sync_file::on_signal(shown, move |_| drop(acquire))
}

/// A guest array of `count` `T`s at `at`, or `-EINVAL`.
///
/// # Safety
/// `at` must point to `count` `T`s of guest memory for the call.
unsafe fn guest_array<'a, T>(at: u64, count: u32) -> Result<&'a [T], i64> {
    if count == 0 {
        return Ok(&[]);
    }
    if at == 0 || at % align_of::<T>() as u64 != 0 {
        return Err(neg(errno::EINVAL));
    }
    // SAFETY: checked above; the caller vouches for the memory.
    Ok(unsafe { std::slice::from_raw_parts(at as *const T, count as usize) })
}

/// A frame of layers: the record, then the layers and rectangles, with the
/// present fence's writer and one acquire fence, the merge of the layers'
/// and the client target's; the guest gets the present fence.
fn layers(f: &mut Layers) -> i64 {
    // SAFETY: the guest's arrays of the sizes it gave, for this call.
    let arrays = unsafe {
        guest_array::<Layer>(f.layers, f.count)
            .and_then(|l| Ok((l, guest_array::<[i32; 4]>(f.rects, f.rect_count)?)))
    };
    let (layers, rects) = match arrays {
        Ok(a) => a,
        Err(e) => return e,
    };
    let mut acquire: Option<OwnedFd> = None;
    let fences = layers.iter().map(|l| l.acquire).chain([f.client_acquire]);
    for fd in fences.filter(|&fd| fd >= 0) {
        // SAFETY: F_GETFD only checks that the guest's fd is open.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return neg(errno::EBADF);
        }
        // SAFETY: open, checked above; borrowed for this call.
        let fence = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let merged = match &acquire {
            None => fence.try_clone_to_owned(),
            Some(a) => aim_sync_file::merge(a.as_fd(), fence),
        };
        match merged {
            Ok(m) => acquire = Some(m),
            Err(_) => return neg(errno::ENOMEM),
        }
    }
    let Ok((fence, writer)) = aim_sync_file::pair() else {
        return neg(errno::ENOMEM);
    };
    let mut fds = vec![writer.as_raw_fd()];
    let mut flag = 0;
    if let Some(a) = acquire {
        fds.push(a.as_raw_fd());
        flag |= wire::PRESENT_ACQUIRE;
        if hold_until_shown(a, fence.as_fd()).is_err() {
            return neg(errno::ENOMEM);
        }
    }
    let sent: Vec<Layer> = layers.iter().map(|l| Layer { acquire: -1, ..*l }).collect();
    let r = Request {
        op: wire::OP_LAYERS,
        flag,
        id: f.client_target,
        ..Default::default()
    };
    let guard = CONNECTION.lock().unwrap();
    let Some(conn) = guard.as_ref() else {
        return neg(errno::ENOTCONN);
    };
    if wire::send_fds(conn.as_fd(), wire::bytes(&r), &fds).is_err() {
        // Unsent: dropping the writer fails the fence.
        return neg(errno::ENOTCONN);
    }
    // The server has its own copies of the fences now.
    writer.sent();
    let ok = wire::send(conn.as_fd(), &layers::encode(&sent, rects), None);
    drop(guard);
    if ok.is_err() {
        return neg(errno::ENOTCONN);
    }
    f.present = match aim_sync_file::give_to_guest(fence) {
        Ok(fd) => fd,
        Err(error) => return neg(error),
    };
    0
}

/// The hardware cursor, with its acquire fence.
fn cursor(c: &Cursor) -> i64 {
    // SAFETY: F_GETFD only checks that the guest's fd is open.
    if c.acquire >= 0 && unsafe { libc::fcntl(c.acquire, libc::F_GETFD) } < 0 {
        return neg(errno::EBADF);
    }
    let mut flag = if c.changed != 0 {
        wire::CURSOR_CHANGED
    } else {
        0
    };
    let fds: &[i32] = if c.acquire >= 0 {
        flag |= wire::CURSOR_ACQUIRE;
        &[c.acquire]
    } else {
        &[]
    };
    request(
        &Request {
            op: wire::OP_CURSOR,
            flag,
            id: c.id,
            x: c.x,
            y: c.y,
            ..Default::default()
        },
        fds,
    )
}

fn request(r: &Request, fds: &[i32]) -> i64 {
    let guard = CONNECTION.lock().unwrap();
    let Some(conn) = guard.as_ref() else {
        return neg(errno::ENOTCONN);
    };
    match wire::send_fds(conn.as_fd(), wire::bytes(r), fds) {
        Ok(()) => 0,
        Err(_) => neg(errno::ENOTCONN),
    }
}

/// The guest's `CLOCK_MONOTONIC`, in nanoseconds.
pub use aim_hostcall::clock::monotonic_ns;
