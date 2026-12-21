// Multi-thread GLES transport. Guest-init loads
// this library under both ANGLE sonames from a private directory.
#![allow(non_snake_case)]
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
mod arrays;
mod encode;
mod proxy;
mod queries;
mod wire;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{Mutex, OnceLock},
};
use wire::*;
mod shared;
type H = usize;
#[repr(C)]
struct DlInfo {
    file: *const c_char,
    base: *const c_void,
    symbol: *const c_char,
    address: *const c_void,
}
unsafe extern "C" {
    fn dladdr(p: *const c_void, info: *mut DlInfo) -> i32;
}
type Context = Arc<Mutex<proxy::State>>;
struct Link {
    socket: UnixStream,
    queued: Vec<u8>,
    egl_error_consumed: bool,
    gl_error_empty: bool,
    context: Option<Context>,
    pixels: Option<shared::Mapping>,
    uploads: Option<shared::Mapping>,
    upload_end: usize,
}

// Client-side arrays are context state, even when a different thread
// makes the context current. Never send a client pointer to the renderer.
fn contexts() -> &'static Mutex<HashMap<H, Context>> {
    static CONTEXTS: OnceLock<Mutex<HashMap<H, Context>>> = OnceLock::new();
    CONTEXTS.get_or_init(Default::default)
}

type Channel = Mutex<Option<Link>>;
thread_local! {
    static THREAD_LINK: Arc<Channel> = Arc::default();
}
static LINKS: Mutex<Vec<std::sync::Weak<Channel>>> = Mutex::new(Vec::new());
static CONTROL: Mutex<Option<UnixStream>> = Mutex::new(None);

fn connect() -> Link {
    let mut session = CONTROL.lock().unwrap();
    let control = session.get_or_insert_with(|| {
        let mut i: DlInfo = unsafe { std::mem::zeroed() };
        assert_ne!(unsafe { dladdr(connect as *const c_void, &mut i) }, 0);
        let path = Path::new(std::ffi::OsStr::from_bytes(
            unsafe { CStr::from_ptr(i.file) }.to_bytes(),
        ));
        let mut socket = UnixStream::connect(path.with_file_name("gpu.sock")).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        socket.write_all(&[SESSION]).unwrap();
        let mut ack = [0];
        socket.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [SESSION]);
        socket
    });
    attach(control).unwrap()
}

fn attach(control: &mut UnixStream) -> std::io::Result<Link> {
    let (socket, worker) = UnixStream::pair()?;
    socket.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    // Keep the peer open until the daemon owns it. Sending SCM_RIGHTS
    // alone does not tell us when the daemon has received the socket.
    descriptor::send(control, Some(worker.as_raw_fd()))?;
    let mut ack = [0];
    control.read_exact(&mut ack)?;
    if ack != [WORKER_READY] {
        return Err(std::io::Error::other("GPU worker acknowledgement"));
    }
    Ok(Link {
        socket,
        queued: vec![],
        egl_error_consumed: false,
        gl_error_empty: false,
        context: None,
        pixels: None,
        uploads: None,
        upload_end: 0,
    })
}

fn with_link<T>(f: impl FnOnce(&mut Link) -> T) -> T {
    THREAD_LINK.with(|channel| {
        let mut slot = channel.lock().unwrap();
        f(slot.get_or_insert_with(|| {
            let mut links = LINKS.lock().unwrap();
            links.retain(|link| link.strong_count() > 0);
            links.push(Arc::downgrade(channel));
            connect()
        }))
    })
}

// Called only in a fork child, with all producers stopped. Close even
// vanished threads' endpoints. Only the parent may submit queued draws.
#[unsafe(no_mangle)]
extern "C" fn aim_gpu_child_v1() {
    for weak in LINKS.lock().unwrap().drain(..) {
        if let Some(channel) = weak.upgrade()
            && let Some(mut link) = channel.lock().unwrap().take()
        {
            link.queued.clear();
        }
    }
    CONTROL.lock().unwrap().take();
    contexts().lock().unwrap().clear();
    CURRENT.set(0);
}

impl Drop for Link {
    fn drop(&mut self) {
        // Submit pending commands before EOF releases the worker's context.
        self.flush();
    }
}

// Android heap pointers can carry a top-byte tag. Darwin socket I/O
// requires the underlying address. Never adjust GL handles or offsets.
fn buffer_addr(addr: usize) -> usize {
    if addr & (1 << 55) == 0 {
        addr & ((1 << 56) - 1)
    } else {
        addr
    }
}

impl Link {
    fn region(&mut self, op: u8) -> shared::Mapping {
        self.submit(op, &[], &[]);
        let mut name = [0; 28];
        self.receive(&mut name);
        let mapping = shared::Mapping::open(&name, false, op == UPLOAD_REGION).unwrap();
        self.socket.write_all(&[op]).unwrap();
        mapping
    }

    fn submit(&mut self, op: u8, words: &[u32], data: &[u8]) {
        self.egl_error_consumed = false;
        if op != EGL_ERROR {
            self.gl_error_empty = false;
        }
        let q = &mut self.queued;
        q.push(op);
        for w in words {
            q.extend(w.to_le_bytes());
        }
        // Keep the per-thread queue small even after a large upload.
        if data.len() >= 8192 {
            self.flush();
            self.socket.write_all(data).unwrap();
        } else {
            q.extend_from_slice(data);
            if q.len() >= 8192 {
                self.flush();
            }
        }
    }
    fn flush(&mut self) {
        self.socket.write_all(&self.queued).unwrap();
        self.queued.clear();
    }
    fn receive(&mut self, out: &mut [u8]) {
        self.flush();
        self.socket.read_exact(out).unwrap();
    }
    fn word(&mut self) -> u32 {
        let mut b = [0; 4];
        self.receive(&mut b);
        u32::from_le_bytes(b)
    }
    fn string(&mut self) -> *const c_char {
        let len = self.word() as usize;
        if len == 0 {
            return std::ptr::null();
        }
        assert!(len <= 65536);
        let mut b = vec![0; len];
        self.receive(&mut b);
        let s = CString::from_vec_with_nul(b).unwrap();
        // Display strings may outlive the thread which queried them.
        static STRINGS: Mutex<Vec<CString>> = Mutex::new(Vec::new());
        let mut strings = STRINGS.lock().unwrap();
        if let Some(old) = strings.iter().find(|old| **old == s) {
            return old.as_ptr();
        }
        strings.push(s);
        strings.last().unwrap().as_ptr()
    }
}
fn ask(op: u8, w: &[u32]) -> u32 {
    with_link(|l| {
        l.submit(op, w, &[]);
        l.word()
    })
}
unsafe fn attrs(mut p: *const i32) -> Vec<u32> {
    let mut v = vec![];
    if !p.is_null() {
        unsafe {
            while *p != 0x3038 {
                assert!(v.len() < 128);
                v.extend([*p as u32, *p.add(1) as u32]);
                p = p.add(2);
            }
        }
    }
    v.push(0x3038);
    v
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglGetPlatformDisplay(platform: u32, native: H, a: *const isize) -> H {
    if platform != 0x3202
        || native != 0
        || a.is_null()
        || unsafe { *a != 0x3203 || *a.add(1) != 0x3489 || *a.add(2) != 0x3038 }
    {
        return 0;
    }
    ask(DISPLAY, &[]) as H
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglInitialize(d: H, major: *mut u32, minor: *mut u32) -> u32 {
    with_link(|l| {
        l.submit(INITIALIZE, &[d as u32], &[]);
        let r = l.word();
        let a = l.word();
        let b = l.word();
        if r != 0 {
            unsafe {
                if !major.is_null() {
                    *major = a
                }
                if !minor.is_null() {
                    *minor = b
                }
            }
        }
        r
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglChooseConfig(
    d: H,
    a: *const i32,
    out: *mut H,
    size: i32,
    n: *mut u32,
) -> u32 {
    with_link(|l| {
        let a = unsafe { attrs(a) };
        l.submit(
            CHOOSE_CONFIG,
            &[d as u32, if out.is_null() { 0 } else { size as u32 }],
            &[],
        );
        l.submit_words(&a);
        let ok = l.word();
        let count = l.word();
        if ok != 0 {
            unsafe {
                *n = count;
                if !out.is_null() {
                    assert!(count <= size as u32);
                    for i in 0..count {
                        *out.add(i as usize) = l.word() as H;
                    }
                }
            }
        }
        ok
    })
}
impl Link {
    fn submit_words(&mut self, w: &[u32]) {
        for x in w {
            self.queued.extend(x.to_le_bytes())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglCreateContext(d: H, c: H, share: H, a: *const i32) -> H {
    with_link(|l| {
        l.submit(CREATE_CONTEXT, &[d as u32, c as u32, share as u32], &[]);
        l.submit_words(&unsafe { attrs(a) });
        let ctx = l.word() as H;
        if ctx != 0 {
            contexts().lock().unwrap().insert(ctx, Arc::default());
        }
        ctx
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglCreatePbufferSurface(d: H, c: H, a: *const i32) -> H {
    with_link(|l| {
        l.submit(CREATE_PBUFFER, &[d as u32, c as u32], &[]);
        l.submit_words(&unsafe { attrs(a) });
        l.word() as H
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglDestroySurface(d: H, surface: H) -> u32 {
    ask(DESTROY_SURFACE, &[d as u32, surface as u32])
}
#[unsafe(no_mangle)]
extern "C" fn eglDestroyContext(d: H, context: H) -> u32 {
    let ok = ask(DESTROY_CONTEXT, &[d as u32, context as u32]);
    if ok != 0 {
        contexts().lock().unwrap().remove(&context);
    }
    ok
}
#[unsafe(no_mangle)]
extern "C" fn eglMakeCurrent(d: H, a: H, b: H, c: H) -> u32 {
    let ok = ask(MAKE_CURRENT, &[d as u32, a as u32, b as u32, c as u32]);
    if ok != 0 {
        with_link(|l| l.context = contexts().lock().unwrap().get(&c).cloned());
        CURRENT.set(c);
    }
    ok
}
#[unsafe(no_mangle)]
extern "C" fn eglBindAPI(api: u32) -> u32 {
    ask(BIND_API, &[api])
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryAPI() -> u32 {
    ask(QUERY_API, &[])
}
#[unsafe(no_mangle)]
extern "C" fn eglReleaseThread() -> u32 {
    let ok = ask(RELEASE_THREAD, &[]);
    if ok != 0 {
        CURRENT.set(0);
        with_link(|l| l.context = None);
    }
    ok
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryString(d: H, k: u32) -> *const c_char {
    with_link(|l| {
        l.submit(QUERY_STRING, &[d as u32, k], &[]);
        l.string()
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetString(k: u32) -> *const c_char {
    with_link(|l| {
        l.submit(GL_STRING, &[k], &[]);
        l.string()
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglGetError() -> u32 {
    // eglGetError clears the worker thread's single error slot. Any
    // intervening command invalidates this knowledge, even after a flush.
    const EGL_SUCCESS: u32 = 0x3000;
    THREAD_LINK.with(|channel| {
        let mut slot = channel.lock().unwrap();
        // No command has run on this thread since startup or child reset.
        let Some(l) = slot.as_mut() else {
            return EGL_SUCCESS;
        };
        if l.egl_error_consumed {
            return EGL_SUCCESS;
        }
        l.submit(EGL_ERROR, &[], &[]);
        let error = l.word();
        l.egl_error_consumed = true;
        error
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetError() -> u32 {
    // ANGLE can queue multiple distinct errors. Only a zero reply proves
    // the current context is drained. eglGetError reads a separate TLS slot.
    const GL_NO_ERROR: u32 = 0;
    with_link(|l| {
        if l.gl_error_empty {
            return GL_NO_ERROR;
        }
        l.submit(GL_ERROR, &[], &[]);
        let error = l.word();
        l.gl_error_empty = error == GL_NO_ERROR && l.context.is_some();
        error
    })
}
#[unsafe(no_mangle)]
extern "C" fn glCreateProgram() -> u32 {
    ask(CREATE_PROGRAM, &[])
}
#[unsafe(no_mangle)]
extern "C" fn glCreateShader(k: u32) -> u32 {
    ask(CREATE_SHADER, &[k])
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glShaderSource(
    shader: u32,
    n: i32,
    p: *const *const c_char,
    lens: *const i32,
) {
    let mut src = vec![];
    for i in 0..n as usize {
        unsafe {
            let ptr = *p.add(i);
            let len = if lens.is_null() { -1 } else { *lens.add(i) };
            src.extend_from_slice(if len < 0 {
                CStr::from_ptr(ptr).to_bytes()
            } else {
                std::slice::from_raw_parts(ptr.cast(), len as usize)
            });
        }
    }
    with_link(|l| l.submit(SHADER_SOURCE, &[shader, src.len() as u32], &src))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glBindAttribLocation(p: u32, i: u32, name: *const c_char) {
    let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
    with_link(|l| l.submit(BIND_ATTRIB, &[p, i, bytes.len() as u32], bytes))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glGetShaderiv(s: u32, k: u32, v: *mut u32) {
    unsafe { *v = ask(SHADER_IV, &[s, k]) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glGetProgramiv(s: u32, k: u32, v: *mut u32) {
    unsafe { *v = ask(PROGRAM_IV, &[s, k]) }
}
macro_rules! queued {
    ($id:ident, $name:ident, $($a:ident),*) => {
        #[unsafe(no_mangle)]
        extern "C" fn $name($($a:u32),*) {
            with_link(|l| l.submit($id, &[$($a),*], &[]))
        }
    }
}
queued!(COMPILE, glCompileShader, s);
queued!(ATTACH, glAttachShader, p, s);
queued!(LINK, glLinkProgram, p);
queued!(VIEWPORT, glViewport, x, y, w, h);
queued!(USE_PROGRAM, glUseProgram, p);
queued!(CLEAR, glClear, b);

#[unsafe(no_mangle)]
extern "C" fn glClearColor(r: f32, g: f32, b: f32, a: f32) {
    with_link(|l| l.submit(CLEAR_COLOR, &[r, g, b, a].map(f32::to_bits), &[]))
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glReadPixels(x: u32, y: u32, w: u32, h: u32, f: u32, t: u32, p: *mut u8) {
    let (pack, layout) = with_link(|l| {
        let state = l.state();
        (state.pack, state.pack_layout)
    });
    if (f, t) != (0x1908, 0x1401)
        || w > 4096
        || h > 4096
        || pack != 0
        || !matches!(layout, [0, 0, 0, 0 | 1 | 2 | 4])
    {
        let read = |dst, cap| {
            encode::glReadPixelsRobustANGLE(
                x as i32, y as i32, w as i32, h as i32, f, t, cap, 0, 0, 0, dst,
            )
        };
        if pack != 0 || p.is_null() || (w as i32) <= 0 || (h as i32) <= 0 {
            return read(p as usize, LIMIT as i32);
        }
        // The renderer's staging buffer starts zeroed. Leave skipped
        // pixels and alignment gaps in the caller's memory untouched.
        let [row, rows, pixels, align] = layout;
        let n = upload_span(w, h, f, t, row as usize, align as usize, [rows, pixels]);
        let width = w as usize * pixel_bytes(f as i64, t as i64) as usize;
        if n == width * h as usize && rows == 0 && pixels == 0 {
            return read(p as usize, n as i32);
        }
        let mut data = vec![0u8; n];
        read(data.as_mut_ptr() as usize, n as i32);
        let stride = upload_size(w, 2, f, t, row as usize, align as usize) - width;
        for i in 0..h as usize {
            let offset = n - width - stride * (h as usize - 1 - i);
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr().add(offset), p.add(offset), width)
            };
        }
        return;
    }
    if w == 0 || h == 0 {
        return;
    }
    with_link(|l| {
        if l.pixels.is_none() {
            l.pixels = Some(l.region(SHARED));
        }
        l.submit(READ_PIXELS, &[x, y, w, h], &[]);
        assert_eq!(l.word(), READ_PIXELS as u32);
        // SAFETY: readback completed before the response. The lock prevents
        // another request until this guest buffer has been populated.
        unsafe {
            std::ptr::copy_nonoverlapping(l.pixels.as_ref().unwrap().ptr(), p, (w * h * 4) as usize)
        }
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn eglGetConfigAttrib(d: H, c: H, k: u32, v: *mut u32) -> u32 {
    with_link(|l| {
        l.submit(CONFIG_ATTRIB, &[d as u32, c as u32, k], &[]);
        let ok = l.word();
        let val = l.word();
        if ok != 0 {
            unsafe { *v = val }
        }
        ok
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglGetCurrentDisplay() -> H {
    ask(CURRENT_DISPLAY, &[]) as H
}
// Track successful eglMakeCurrent and eglReleaseThread locally.
// glUseProgram queries it for external samplers, even in a draw batch.
thread_local! {
    static CURRENT: std::cell::Cell<H> = const { std::cell::Cell::new(0) };
}
#[unsafe(no_mangle)]
extern "C" fn eglGetCurrentContext() -> H {
    CURRENT.get()
}
#[unsafe(no_mangle)]
extern "C" fn eglGetCurrentSurface(k: u32) -> H {
    ask(CURRENT_SURFACE, &[k]) as H
}

#[unsafe(no_mangle)]
extern "C" fn glFinish() {
    assert_eq!(ask(FINISH, &[]), FINISH as u32);
}

#[unsafe(no_mangle)]
extern "C" fn glFlush() {
    with_link(|l| {
        l.submit(FLUSH, &[], &[]);
        l.flush();
    })
}

// At the ANGLE pin a GLsync encodes a share-group SyncID (Context::fenceSync).
#[unsafe(no_mangle)]
extern "C" fn glFenceSync(condition: u32, flags: u32) -> H {
    ask(FENCE_SYNC, &[condition, flags]) as H
}
#[unsafe(no_mangle)]
extern "C" fn glIsSync(sync: H) -> u8 {
    ask(IS_SYNC, &[sync as u32]) as u8
}
#[unsafe(no_mangle)]
extern "C" fn glDeleteSync(sync: H) {
    with_link(|l| l.submit(DELETE_SYNC, &[sync as u32], &[]));
}
fn wait_args(sync: H, flags: u32, timeout: u64) -> [u32; 4] {
    [sync as u32, flags, timeout as u32, (timeout >> 32) as u32]
}
#[unsafe(no_mangle)]
extern "C" fn glClientWaitSync(sync: H, flags: u32, timeout: u64) -> u32 {
    ask(CLIENT_WAIT_SYNC, &wait_args(sync, flags, timeout))
}
#[unsafe(no_mangle)]
extern "C" fn glWaitSync(sync: H, flags: u32, timeout: u64) {
    with_link(|l| l.submit(WAIT_SYNC, &wait_args(sync, flags, timeout), &[]));
}
#[unsafe(no_mangle)]
unsafe extern "C" fn glGetSynciv(
    sync: H,
    key: u32,
    count: i32,
    length: *mut i32,
    values: *mut i32,
) {
    with_link(|l| {
        l.submit(GET_SYNC, &[sync as u32, key, count as u32], &[]);
        let n = l.word() as i32;
        let value = l.word() as i32;
        // SAFETY: GLES provides space for count outputs and an optional length.
        // ANGLE leaves length at -1 on validation errors.
        unsafe {
            if n == 1 && count > 0 {
                *values = value;
            }
            if n >= 0 && !length.is_null() {
                *length = n;
            }
        }
    })
}

mod descriptor;
queued!(BIND_FRAMEBUFFER, glBindFramebuffer, target, framebuffer);
queued!(ENABLE, glEnable, cap);
queued!(DISABLE, glDisable, cap);
queued!(SCISSOR, glScissor, x, y, width, height);

#[unsafe(no_mangle)]
extern "C" fn eglDestroyImageKHR(d: H, image: H) -> u32 {
    ask(DESTROY_IMAGE, &[d as u32, image as u32])
}

impl Link {
    fn send_fd(&mut self, op: u8, args: &[u32], fd: i32) -> std::io::Result<u32> {
        self.submit(op, args, &[]);
        if self.word() != op as u32 {
            return Err(std::io::Error::other("GPU fd handshake"));
        }
        descriptor::send(&self.socket, Some(fd))?;
        Ok(self.word())
    }
}

// Host-side platform extension. Only values and descriptors cross processes.
#[unsafe(no_mangle)]
unsafe extern "C" fn aim_gpu_platform_v1(func: u32, args: *mut c_void) -> i64 {
    use aim_hostcall::gpu::*;
    use std::os::fd::IntoRawFd;
    with_link(|l| {
        // SAFETY: the host module validates the typed argument block.
        unsafe {
            match func {
                FN_IMPORT_FD => {
                    let a = &mut *args.cast::<ImportFd>();
                    let b = &mut a.buffer;
                    if b.length > u32::MAX as u64 {
                        return -22;
                    }
                    let r = l.send_fd(
                        IMPORT_BUFFER,
                        &[
                            b.display as u32,
                            b.length as u32,
                            b.width,
                            b.height,
                            b.stride_bytes,
                            b.format as u32,
                        ],
                        a.fd,
                    );
                    return match r {
                        Ok(id) if id != 0 => {
                            b.image = id as u64;
                            0
                        }
                        _ => -22,
                    };
                }
                FN_WAIT => {
                    let w = &*args.cast::<Wait>();
                    return if matches!(l.send_fd(NATIVE_WAIT, &[w.display as u32], w.fd), Ok(1)) {
                        0
                    } else {
                        -22
                    };
                }
                FN_FENCE => l.submit(NATIVE_FENCE, &[(*args.cast::<Fence>()).display as u32], &[]),
                FN_PRESENT => {
                    let p = &*args.cast::<Present>();
                    l.submit(
                        PRESENT,
                        &[
                            p.image as u32,
                            p.src_width,
                            p.src_height,
                            p.dst_width,
                            p.dst_height,
                        ],
                        &[],
                    );
                }
                _ => return -22,
            }
        }
        l.flush();
        match descriptor::recv(&l.socket) {
            Ok(Some(fd)) => fd.into_raw_fd() as i64,
            _ => -22,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_readback_reaches_the_guest_buffer() {
        let (mut control, mut daemon) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = UnixStream::from(descriptor::recv(&daemon).unwrap().unwrap());
            daemon.write_all(&[WORKER_READY]).unwrap();
            peer.write_all(&[42]).unwrap();
        });
        let mut byte = 0u8;
        let tagged = (&raw mut byte).map_addr(|addr| addr | (0xb4 << 56));
        attach(&mut control).unwrap().copy_to(tagged, 1);
        server.join().unwrap();
        assert_eq!(byte, 42);
    }

    #[test]
    fn worker_must_be_acknowledged_before_use() {
        let (mut control, mut daemon) = UnixStream::pair().unwrap();
        daemon.write_all(&[SESSION]).unwrap();
        assert!(attach(&mut control).is_err());
        let mut peer = UnixStream::from(descriptor::recv(&daemon).unwrap().unwrap());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn initial_error_query_needs_no_worker_and_consumes_real_errors_once() {
        assert_eq!(eglGetError(), 0x3000);
        THREAD_LINK.with(|c| assert!(c.lock().unwrap().is_none()));
        let (mut control, mut daemon) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut peer = UnixStream::from(descriptor::recv(&daemon).unwrap().unwrap());
            daemon.write_all(&[WORKER_READY]).unwrap();
            let mut op = [0];
            peer.read_exact(&mut op).unwrap();
            assert_eq!(op, [EGL_ERROR]);
            peer.write_all(&0x3008u32.to_le_bytes()).unwrap();
        });
        THREAD_LINK.with(|c| *c.lock().unwrap() = Some(attach(&mut control).unwrap()));
        assert_eq!(eglGetError(), 0x3008);
        assert_eq!(eglGetError(), 0x3000);
        THREAD_LINK.with(|c| drop(c.lock().unwrap().take()));
        server.join().unwrap();
    }
}
