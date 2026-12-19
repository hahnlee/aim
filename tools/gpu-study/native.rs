// Launch from a multithreaded parent with a live GPU context. Each
// child opens an independent daemon session without loading Metal.
mod wire;
use std::{
    ffi::c_void,
    io::Write,
    os::fd::{AsRawFd, OwnedFd},
    os::unix::net::UnixStream,
    process::{Command, Stdio},
    time::Instant,
};
use wire::*;
unsafe extern "C" {
    fn fork() -> i32;
    fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    fn read(fd: i32, p: *mut c_void, n: usize) -> isize;
    fn write(fd: i32, p: *const c_void, n: usize) -> isize;
    fn _exit(s: i32) -> !;
}
fn transfer(fd: i32, mut data: &mut [u8], send: bool) -> bool {
    while !data.is_empty() {
        // SAFETY: the buffer remains valid for the transfer.
        let n = unsafe {
            if send {
                write(fd, data.as_ptr().cast(), data.len())
            } else {
                read(fd, data.as_mut_ptr().cast(), data.len())
            }
        };
        if n <= 0 {
            return false;
        }
        data = &mut data[n as usize..];
    }
    true
}
fn word(fd: i32) -> u32 {
    let mut b = [0; 4];
    if !transfer(fd, &mut b, false) {
        unsafe { _exit(7) }
    }
    u32::from_le_bytes(b)
}
fn setup(fd: i32, src: &mut [u8; 512], width: u32, height: u32) -> bool {
    send(fd, DISPLAY, &[]);
    let d = word(fd);
    send(fd, INITIALIZE, &[d]);
    if word(fd) != 1 {
        return false;
    }
    let _ = (word(fd), word(fd));
    send(
        fd,
        CHOOSE_CONFIG,
        &[
            d, 1, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3040, 0x40, 0x3033, 1, 0x3038,
        ],
    );
    if word(fd) != 1 || word(fd) != 1 {
        return false;
    }
    let c = word(fd);
    send(fd, CREATE_CONTEXT, &[d, c, 0, 0x3098, 3, 0x3038]);
    let ctx = word(fd);
    send(
        fd,
        CREATE_PBUFFER,
        &[d, c, 0x3057, width, 0x3056, height, 0x3038],
    );
    let surface = word(fd);
    send(fd, MAKE_CURRENT, &[d, surface, surface, ctx]);
    if word(fd) != 1 {
        return false;
    }
    send(fd, CREATE_PROGRAM, &[]);
    let p = word(fd);
    for (i, part) in src.chunks_exact_mut(256).enumerate() {
        send(fd, CREATE_SHADER, &[if i == 0 { 0x8b31 } else { 0x8b30 }]);
        let sh = word(fd);
        send(fd, SHADER_SOURCE, &[sh, 256]);
        if !transfer(fd, part, true) {
            return false;
        }
        send(fd, COMPILE, &[sh]);
        send(fd, ATTACH, &[p, sh]);
    }
    send(fd, LINK, &[p]);
    send(fd, PROGRAM_IV, &[p, 0x8b82]);
    if word(fd) != 1 {
        return false;
    }
    send(fd, USE_PROGRAM, &[p]);
    send(fd, VIEWPORT, &[0, 0, width, height]);
    send(fd, ENABLE_ARRAY, &[0]);
    true
}
// Same wire subset for a standalone draw. No allocator or host runtime
// state is required in the post-fork path.
fn send(fd: i32, op: u8, args: &[u32]) {
    let mut b = [0; 81];
    b[0] = op;
    for (dst, a) in b[1..].chunks_exact_mut(4).zip(args) {
        dst.copy_from_slice(&a.to_le_bytes());
    }
    if !transfer(fd, &mut b[..1 + 4 * args.len()], true) {
        unsafe { _exit(8) }
    }
}
fn client_with_input(fd: i32, input: i32) -> bool {
    let mut src = [0; 512];
    if !transfer(input, &mut src, false) {
        return false;
    }
    if !setup(fd, &mut src, 64, 64) {
        return false;
    }
    send(fd, DRAW, &[4, 3]);
    let mut vertices = [-1f32, -1., 3., -1., -1., 3.];
    // SAFETY: a fixed array of six native float words.
    if !transfer(
        fd,
        unsafe { std::slice::from_raw_parts_mut(vertices.as_mut_ptr().cast(), 24) },
        true,
    ) {
        return false;
    }
    send(fd, READ_PIXELS, &[0, 0, 64, 64]);
    let mut pixels = [0; 64 * 64 * 4];
    transfer(fd, &mut pixels, false) && pixels.chunks_exact(4).all(|v| v == [0, 255, 0, 255])
}

// Native protocol only. The caller owns the stream and can postpone reading
// a creation result. A GLES caller must receive a real handle or null immediately.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Submission {
    Sync,
    Batched,
    Deferred,
}

fn fence_trial(socket: &mut UnixStream, mode: Submission, red: bool) -> (f64, Vec<u8>) {
    const N: usize = 300;
    const DEPTH: usize = 3;
    let fd = socket.as_raw_fd();
    let mut batch = Vec::with_capacity(128);
    let mut ids = [0; N];
    let mut received = 0;
    let start = Instant::now();
    for i in 0..N + DEPTH {
        if i >= DEPTH {
            let oldest = i - DEPTH;
            if received == oldest {
                ids[received] = word(fd);
                assert_ne!(ids[received], 0);
                received += 1;
            }
            const TIMEOUT: u64 = 5_000_000_000;
            send(
                fd,
                CLIENT_WAIT_SYNC,
                &[ids[oldest], 1, TIMEOUT as u32, (TIMEOUT >> 32) as u32],
            );
            // Earlier creation results precede this wait result on the stream.
            while received < i.min(N) {
                ids[received] = word(fd);
                assert_ne!(ids[received], 0);
                received += 1;
            }
            assert!(matches!(word(fd), 0x911a | 0x911c));
            send(fd, DELETE_SYNC, &[ids[oldest]]);
        }
        if i >= N {
            continue;
        }
        batch.clear();
        let mut queue = |op, args: &[u32]| {
            batch.push(op);
            for arg in args {
                batch.extend_from_slice(&arg.to_le_bytes());
            }
        };
        let one = 1f32.to_bits();
        let (r, b) = if red ^ (i % 2 == 0) {
            (one, 0)
        } else {
            (0, one)
        };
        queue(CLEAR_COLOR, &[r, 0, b, one]);
        queue(CLEAR, &[0x4000]);
        let p = 0.5f32.to_bits();
        let m = (-0.5f32).to_bits();
        queue(DRAW, &[4, 3, m, m, p, m, 0, p]);
        queue(FENCE_SYNC, &[0x9117, 0]);
        if mode != Submission::Sync {
            queue(FLUSH, &[]);
        }
        socket.write_all(&batch).unwrap();
        if mode != Submission::Deferred {
            ids[i] = word(fd);
            assert_ne!(ids[i], 0);
            received += 1;
        }
        if mode == Submission::Sync {
            send(fd, FLUSH, &[]);
        }
    }
    let us = start.elapsed().as_secs_f64() * 1e6 / N as f64;
    assert_eq!(received, N);
    send(fd, GL_ERROR, &[]);
    assert_eq!(word(fd), 0);
    send(fd, READ_PIXELS, &[0, 0, 1920, 1080]);
    let mut pixels = vec![0; 1920 * 1080 * 4];
    assert!(transfer(fd, &mut pixels, false));
    let corner = if red {
        [255, 0, 0, 255]
    } else {
        [0, 0, 255, 255]
    };
    assert_eq!(pixels[..4], corner);
    let center = (540 * 1920 + 960) * 4;
    assert_eq!(pixels[center..center + 4], [0, 255, 0, 255]);
    (us, pixels)
}

fn fences(mut socket: UnixStream) {
    let vs =
        b"#version 300 es\nlayout(location=0) in vec2 p;void main(){gl_Position=vec4(p,0.,1.);}";
    let fs = b"#version 300 es\nprecision highp float;out vec4 c;void main(){c=vec4(0.,1.,0.,1.);}";
    let mut src = [b' '; 512];
    src[..vs.len()].copy_from_slice(vs);
    src[256..256 + fs.len()].copy_from_slice(fs);
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    assert!(setup(socket.as_raw_fd(), &mut src, 1920, 1080));
    use Submission::*;
    let mut modes = [Sync, Batched, Deferred];
    for round in 0..13 {
        let mut reference = None;
        for mode in modes {
            let (us, pixels) = fence_trial(&mut socket, mode, round % 2 == 0);
            if let Some(first) = &reference {
                assert!(*first == pixels, "fence pixels differ in round {round}");
            } else {
                reference = Some(pixels);
            }
            println!("fence {round} {mode:?} {us:.3}");
        }
        modes.rotate_left(1);
        if round % 3 == 0 {
            modes.reverse();
        }
    }
}

// Build the address before fork. The child must not touch the parent's
// allocator, thread-local EGL state or control socket, even on failure.
fn address(path: &std::ffi::OsStr) -> libc::sockaddr_un {
    use std::os::unix::ffi::OsStrExt;
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as _;
    addr.sun_len = size_of_val(&addr) as _;
    assert!(path.len() < addr.sun_path.len());
    for (dst, &src) in addr.sun_path.iter_mut().zip(path.as_bytes()) {
        *dst = src as _;
    }
    addr
}

// Use the same SESSION handshake and SCM_RIGHTS worker stream as the
// guest proxy. Only socket operations and stack storage until _exit.
fn session(addr: &libc::sockaddr_un) -> (i32, i32) {
    // SAFETY: the address and ancillary data are fully initialized local
    // storage. The caller owns both returned fds. Failure exits the probe.
    unsafe {
        let ctl = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        if ctl < 0 || libc::connect(ctl, std::ptr::from_ref(addr).cast(), addr.sun_len as _) != 0 {
            _exit(10);
        }
        let mut ack = [0];
        send(ctl, SESSION, &[]);
        if !transfer(ctl, &mut ack, false) || ack != [SESSION] {
            _exit(11);
        }
        let mut pair = [-1; 2];
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, pair.as_mut_ptr()) != 0 {
            _exit(12);
        }
        let mut tag = 1u8;
        let mut iov = libc::iovec {
            iov_base: (&raw mut tag).cast(),
            iov_len: 1,
        };
        const SPACE: usize = unsafe { libc::CMSG_SPACE(size_of::<i32>() as _) } as usize;
        let mut control = [0u64; SPACE.div_ceil(8)];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        let len = size_of::<i32>() as u32;
        msg.msg_controllen = libc::CMSG_SPACE(len);
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(len);
        libc::CMSG_DATA(c).cast::<i32>().write_unaligned(pair[1]);
        if libc::sendmsg(ctl, &msg, 0) != 1
            || !transfer(ctl, &mut ack, false)
            || ack != [WORKER_READY]
        {
            _exit(13);
        }
        libc::close(pair[1]);
        (ctl, pair[0])
    }
}

fn child_draw(addr: &libc::sockaddr_un, input: i32) -> ! {
    // Bound a stalled handshake or renderer without a timer thread.
    unsafe { libc::alarm(10) };
    let (_, fd) = session(addr);
    send(fd, CURRENT_DISPLAY, &[]);
    let ok = word(fd) == 0 && client_with_input(fd, input);
    // Terminate this display while the parent continues reading its own surface.
    send(fd, TERMINATE, &[1]);
    let ok = ok && word(fd) == 1;
    unsafe { _exit(if ok { 0 } else { 1 }) }
}

fn main() {
    let path = std::env::args_os().nth(1).unwrap();
    if path == "child" {
        child_draw(&address(&std::env::args_os().nth(2).unwrap()), 0)
    }
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("fences")) {
        return fences(UnixStream::connect(path).unwrap());
    }
    let addr = address(&path);
    const PAIRS: usize = 11;
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let (done, finish) = std::sync::mpsc::sync_channel(0);
    let renderer = std::thread::spawn(move || {
        let (ctl, fd) = session(&addr);
        // SAFETY: session returned two new descriptors owned by this thread.
        use std::os::fd::FromRawFd;
        let (_control, stream) =
            unsafe { (OwnedFd::from_raw_fd(ctl), UnixStream::from_raw_fd(fd)) };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        for socket in [ctl, fd] {
            // SAFETY: keep the parent's session out of the exec control.
            assert_eq!(
                unsafe { libc::fcntl(socket, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let mut src = [b' '; 512];
        let vs = b"#version 300 es\nlayout(location=0) in vec2 p;void main(){gl_Position=vec4(p,0.,1.);}";
        let fs =
            b"#version 300 es\nprecision highp float;out vec4 c;void main(){c=vec4(1.,0.,0.,1.);}";
        src[..vs.len()].copy_from_slice(vs);
        src[256..256 + fs.len()].copy_from_slice(fs);
        assert!(setup(fd, &mut src, 64, 64));
        send(fd, CLEAR_COLOR, &[1f32.to_bits(), 0, 0, 1f32.to_bits()]);
        send(fd, CLEAR, &[0x4000]);
        for _ in 0..2 * PAIRS {
            send(fd, READ_PIXELS, &[0, 0, 1, 1]);
            assert_eq!(word(fd), 0xff0000ff);
            ready.send((ctl, fd)).unwrap();
            finish.recv().unwrap();
        }
        send(fd, READ_PIXELS, &[0, 0, 1, 1]);
        assert_eq!(word(fd), 0xff0000ff);
    });
    let exe = std::env::current_exe().unwrap();
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for pair in 0..PAIRS {
        for j in 0..2 {
            let native = (pair + j) % 2 == 0;
            let id = seed + (pair * 2 + j) as u128;
            let vs = "#version 300 es\nlayout(location=0) in vec2 pos; void main(){gl_Position=vec4(pos,0.,1.);}";
            let fs = format!(
                "#version 300 es\nprecision highp float; uniform float u{id};out vec4 color;void main(){{color=vec4(0.,1.,0.,1.)+u{id}*{}.0;}}",
                id % 1000000
            );
            let (mut parent, child) = UnixStream::pair().unwrap();
            for src in [vs, &fs] {
                let mut buf = [b' '; 256];
                buf[..src.len()].copy_from_slice(src.as_bytes());
                parent.write_all(&buf).unwrap();
            }
            let (control, worker) = started.recv().unwrap();
            let input = child.as_raw_fd();
            let unused = parent.as_raw_fd();
            let t = Instant::now();
            if native {
                // SAFETY: the second thread owns the parent's live session.
                // No locks, destructors, allocation or framework calls in the child.
                let pid = unsafe { fork() };
                if pid == 0 {
                    unsafe {
                        libc::close(control);
                        libc::close(worker);
                        libc::close(unused);
                    }
                    child_draw(&addr, input);
                }
                assert!(pid > 0);
                let mut status = 0;
                assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
                assert_eq!(status, 0);
            } else {
                assert!(
                    Command::new(&exe)
                        .arg("child")
                        .arg(&path)
                        .stdin(Stdio::from(OwnedFd::from(child)))
                        .status()
                        .unwrap()
                        .success()
                );
            }
            println!(
                "native {pair} {} {}",
                if native { "fork" } else { "spawn" },
                t.elapsed().as_micros()
            );
            done.send(()).unwrap();
        }
    }
    renderer.join().unwrap();
    println!("ok independent GPU sessions after multithreaded fork");
}
