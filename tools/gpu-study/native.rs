// Process-start control. A native child never calls a framework. Its
// only interaction with the renderer is a preconnected socket. Prepare
// the shader sources before fork, and use read/write/_exit in the child.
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
    send(fd, CREATE_PBUFFER, &[d, c, 0x3057, 64, 0x3056, 64, 0x3038]);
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
    send(fd, VIEWPORT, &[0, 0, 64, 64]);
    send(fd, ENABLE_ARRAY, &[0]);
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
fn main() {
    let path = std::env::args_os().nth(1).unwrap();
    if path == "child" {
        std::process::exit(if client_with_input(1, 0) { 0 } else { 1 })
    }
    let exe = std::env::current_exe().unwrap();
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for pair in 0..11 {
        for j in 0..2 {
            let native = (pair + j) % 2 == 0;
            let id = seed + pair * 2 + j;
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
            let socket = UnixStream::connect(&path).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let t = Instant::now();
            if native {
                // SAFETY: single-threaded parent, no driver loaded. The child uses
                // only bounded local buffers and async-signal-safe descriptor calls.
                let fd = socket.as_raw_fd();
                let input = child.as_raw_fd();
                let pid = unsafe { fork() };
                assert!(pid >= 0);
                if pid == 0 {
                    unsafe { _exit(if client_with_input(fd, input) { 0 } else { 1 }) }
                }
                let mut status = 0;
                assert_eq!(unsafe { waitpid(pid, &mut status, 0) }, pid);
                assert_eq!(status, 0);
            } else {
                assert!(
                    Command::new(&exe)
                        .arg("child")
                        .stdin(Stdio::from(OwnedFd::from(child)))
                        .stdout(Stdio::from(OwnedFd::from(socket)))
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
        }
    }
}
