// One worker per calling thread of a client process. Only typed session-local
// indices and copied data cross the socket. ANGLE pointers stay here.
mod descriptor;
use std::{
    collections::HashMap,
    sync::Mutex,
    thread::{self, ThreadId},
};
mod decode;
mod render;
mod wire;
use aim_host_gpu::renderer;
use aim_hostcall::gpu::{FN_PRESENT, ImportBuffer, Present};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::{
    ffi::{CStr, CString, c_char},
    io::{self, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
};
use wire::*;
mod shared;

#[path = "server/serve.rs"]
mod serve;

use serve::serve;

struct Name([u8; 28]);
impl Drop for Name {
    fn drop(&mut self) {
        // SAFETY: this session created the name exclusively.
        unsafe {
            shared::shm_unlink(self.0.as_ptr().cast());
        }
    }
}
type H = usize;
unsafe extern "C" {
    fn eglGetPlatformDisplay(platform: u32, native: H, attrs: *const isize) -> H;
    fn eglQueryDisplayAttribEXT(d: H, k: u32, v: *mut H) -> u32;
    fn eglQueryDisplayAttribANGLE(d: H, k: u32, v: *mut H) -> u32;
    fn eglQueryDeviceAttribEXT(d: H, k: u32, v: *mut H) -> u32;
    fn eglQueryDeviceStringEXT(d: H, k: u32) -> *const c_char;
    fn eglQuerySurfacePointerANGLE(d: H, s: H, k: u32, v: *mut H) -> u32;
    fn eglQueryDebugKHR(k: u32, v: *mut H) -> u32;
    fn eglSetValidationEnabledANGLE(enabled: u32);
    fn eglLabelObjectKHR(d: H, kind: u32, object: H, label: H) -> i32;
    fn eglCopyMetalSharedEventANGLE(d: H, sync: H) -> H;
    fn objc_release(object: H);
    fn eglTerminate(d: H) -> u32;
    fn eglQueryStringiANGLE(d: H, name: u32, index: u32) -> *const c_char;
    fn eglProgramCacheQueryANGLE(
        d: H,
        index: u32,
        key: *mut u8,
        key_size: *mut i32,
        binary: *mut u8,
        size: *mut i32,
    );
    fn eglInitialize(d: H, major: *mut u32, minor: *mut u32) -> u32;
    fn eglChooseConfig(d: H, a: *const u32, c: *mut H, n: u32, count: *mut u32) -> u32;
    fn eglGetConfigs(d: H, configs: *mut H, size: u32, n: *mut u32) -> u32;
    fn eglQuerySurface(d: H, s: H, k: u32, p: *mut u32) -> u32;
    fn eglQueryContext(d: H, c: H, k: u32, p: *mut u32) -> u32;
    fn eglSurfaceAttrib(d: H, s: H, k: u32, v: u32) -> u32;
    fn glGetStringi(k: u32, i: u32) -> *const c_char;
    fn eglGetConfigAttrib(d: H, c: H, k: u32, v: *mut u32) -> u32;
    fn eglCreateContext(d: H, c: H, share: H, a: *const u32) -> H;
    fn eglCreatePbufferSurface(d: H, c: H, a: *const u32) -> H;
    fn eglMakeCurrent(d: H, a: H, b: H, c: H) -> u32;
    fn eglDestroySurface(d: H, s: H) -> u32;
    fn eglDestroyContext(d: H, c: H) -> u32;
    fn eglBindAPI(api: u32) -> u32;
    fn eglQueryAPI() -> u32;
    fn eglReleaseThread() -> u32;
    fn eglGetCurrentDisplay() -> H;
    fn eglGetCurrentSurface(k: u32) -> H;
    fn eglQueryString(d: H, k: u32) -> *const c_char;
    fn glGetString(k: u32) -> *const c_char;
    fn eglGetError() -> u32;
    fn glGetError() -> u32;
    fn glImportMemoryFdEXT(object: u32, size: u64, ty: u32, fd: i32);
    fn glImportSemaphoreFdEXT(object: u32, ty: u32, fd: i32);
    fn glCreateProgram() -> u32;
    fn glCreateShader(k: u32) -> u32;
    fn glShaderSource(s: u32, n: u32, src: *const *const u8, len: *const i32);
    fn glBindAttribLocation(p: u32, i: u32, name: *const c_char);
    fn glGetShaderiv(s: u32, k: u32, v: *mut u32);
    fn glGetProgramiv(s: u32, k: u32, v: *mut u32);
    fn glCompileShader(s: u32);
    fn glAttachShader(p: u32, s: u32);
    fn glLinkProgram(p: u32);
    fn glViewport(x: u32, y: u32, w: u32, h: u32);
    fn glUseProgram(p: u32);
    fn glFinish();
    fn glBindFramebuffer(target: u32, id: u32);
    fn glScissor(x: u32, y: u32, w: u32, h: u32);
    fn glEnable(cap: u32);
    fn glDisable(cap: u32);
    fn eglDestroyImageKHR(d: H, image: H) -> u32;
    fn glFlush();
    fn glFenceSync(condition: u32, flags: u32) -> H;
    fn glClientWaitSync(sync: H, flags: u32, timeout: u64) -> u32;
    fn glWaitSync(sync: H, flags: u32, timeout: u64);
    fn glDeleteSync(sync: H);
    fn glIsSync(sync: H) -> u8;
    fn glGetSynciv(sync: H, key: u32, count: i32, length: *mut i32, value: *mut i32);
    fn glClear(mask: u32);
    fn glClearColor(r: f32, g: f32, b: f32, a: f32);
    fn glEnableVertexAttribArray(i: u32);
    fn glDisableVertexAttribArray(i: u32);
    fn glEnableClientState(i: u32);
    fn glDisableClientState(i: u32);
    fn glVertexPointer(n: u32, t: u32, s: u32, p: *const u8);
    fn glNormalPointer(t: u32, s: u32, p: *const u8);
    fn glColorPointer(n: u32, t: u32, s: u32, p: *const u8);
    fn glTexCoordPointer(n: u32, t: u32, s: u32, p: *const u8);
    fn glPointSizePointerOES(t: u32, s: u32, p: *const u8);
    fn glWeightPointerOES(n: u32, t: u32, s: u32, p: *const u8);
    fn glMatrixIndexPointerOES(n: u32, t: u32, s: u32, p: *const u8);
    fn glBindVertexArray(id: u32);
    fn glVertexAttribPointer(i: u32, n: i32, k: u32, norm: u8, stride: i32, p: *const u8);
    fn glDrawArrays(mode: u32, first: i32, n: u32);
    fn glGenBuffers(n: i32, ids: *mut u32);
    fn glBindBuffer(target: u32, id: u32);
    fn glBufferData(target: u32, size: isize, data: *const u8, usage: u32);
    fn glMapBufferRange(target: u32, offset: isize, length: isize, access: u32) -> *const u8;
    fn glUnmapBuffer(target: u32) -> u8;
    fn glDeleteBuffers(n: i32, ids: *const u32);
    fn glReadPixels(x: u32, y: u32, w: u32, h: u32, f: u32, t: u32, p: *mut u8);
    fn objc_autoreleasePoolPush() -> H;
    fn objc_autoreleasePoolPop(p: H);
}
// ANGLE Metal copies client-memory reads one row at a time. A pack
// buffer lets the backend transfer a rectangle without CPU row packing.
// Its name belongs to the current context, not the connection.
#[derive(Default)]
struct PackBuffer {
    name: u32,
    capacity: isize,
}
impl PackBuffer {
    fn reset(&mut self) {
        if self.name != 0 {
            // SAFETY: the owning context is still current.
            unsafe { glDeleteBuffers(1, &self.name) }
            *self = Self::default();
        }
    }

    unsafe fn read(&mut self, x: u32, y: u32, w: u32, h: u32, dst: *mut u8) -> io::Result<()> {
        const PIXEL_PACK_BUFFER: u32 = 0x88eb;
        const STREAM_READ: u32 = 0x88e1;
        const MAP_READ_BIT: u32 = 1;
        let len = (w * h * 4) as isize;
        // SAFETY: the probe exposes no other pack buffer bindings. With
        // default packing RGBA8 uses exactly len bytes. A synchronous map
        // waits for the GPU before we copy into the checked shared range.
        unsafe {
            if len == 0 {
                glReadPixels(x, y, w, h, 0x1908, 0x1401, dst);
                return Ok(());
            }
            if self.name == 0 {
                glGenBuffers(1, &mut self.name);
                if self.name == 0 {
                    return Err(io::Error::other("create pixel pack buffer"));
                }
            }
            glBindBuffer(PIXEL_PACK_BUFFER, self.name);
            if self.capacity < len {
                glBufferData(PIXEL_PACK_BUFFER, len, std::ptr::null(), STREAM_READ);
                self.capacity = len;
            }
            glReadPixels(x, y, w, h, 0x1908, 0x1401, std::ptr::null_mut());
            let ptr = glMapBufferRange(PIXEL_PACK_BUFFER, 0, len, MAP_READ_BIT);
            let ok = !ptr.is_null() && {
                std::ptr::copy_nonoverlapping(ptr, dst, len as usize);
                glUnmapBuffer(PIXEL_PACK_BUFFER) != 0
            };
            glBindBuffer(PIXEL_PACK_BUFFER, 0);
            if !ok {
                return Err(io::Error::other("map or unmap pixel pack buffer"));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Objects(Vec<H>);
impl Objects {
    fn id(&mut self, h: H) -> u32 {
        if h == 0 {
            return 0;
        }
        if let Some(i) = self.0.iter().position(|x| *x == h) {
            return i as u32 + 1;
        }
        if let Some(i) = self.0.iter().position(|x| *x == 0) {
            self.0[i] = h;
            return i as u32 + 1;
        }
        self.0.push(h);
        self.0.len() as u32
    }
    fn live(&self) -> impl Iterator<Item = H> + '_ {
        self.0.iter().copied().filter(|&h| h != 0)
    }
    fn get(&self, i: u32) -> H {
        self.0
            .get((i as usize).wrapping_sub(1))
            .copied()
            .unwrap_or(0)
    }
}
#[derive(Default)]
struct Session {
    display_key: usize,
    arrays: HashMap<(u32, u32), Vec<u8>>,
    presents: u64,
    d: H,
    images: Objects,
    devices: Objects,
    events: Objects,
    pixmaps: Objects,
    buffers: Objects,
    no_validation: std::sync::Arc<std::sync::atomic::AtomicBool>,
    errors: HashMap<u32, std::collections::VecDeque<u32>>,
    native_objects: Objects,
    syncs: Objects,
    streams: Objects,
    contexts: Objects,
    surfaces: Objects,
    configs: Objects,
    bindings: HashMap<ThreadId, [u32; 3]>,
    retired: Vec<(u8, u32)>,
}
// Reuse a key only after every worker has released the display. With a
// shared EGLDisplay one process could terminate another process's contexts.
static DISPLAY_KEYS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
impl Session {
    fn key(&mut self) -> usize {
        if self.display_key == 0 {
            let mut keys = DISPLAY_KEYS.lock().unwrap();
            let index = keys.iter().position(|v| !*v).unwrap_or(keys.len());
            if index == keys.len() {
                keys.push(true);
            } else {
                keys[index] = true;
            }
            self.display_key = index + 1;
        }
        self.display_key
    }
    fn terminate(&mut self, display: H) -> u32 {
        let ok = unsafe { eglTerminate(display) };
        if ok != 0 {
            for image in self.images.live() {
                renderer::image_destroyed(display, image);
            }
            for ctx in self.contexts.live() {
                renderer::context_destroyed(display, ctx);
            }
            for objects in [
                &mut self.images,
                &mut self.contexts,
                &mut self.configs,
                &mut self.surfaces,
                &mut self.syncs,
                &mut self.streams,
            ] {
                objects.0.clear();
            }
            self.retired.clear();
            self.errors.clear();
        }
        ok
    }

    fn bind(&mut self, current: [u32; 3]) {
        let tid = thread::current().id();
        if current == [0; 3] {
            self.bindings.remove(&tid);
        } else {
            self.bindings.insert(tid, current);
        }
        self.collect();
    }

    // A destroyed object stays current until the last thread unbinds it.
    fn collect(&mut self) {
        self.retired.retain(|&(kind, id)| {
            let (objects, bound) = if kind == DESTROY_SURFACE {
                (
                    &mut self.surfaces,
                    self.bindings.values().any(|v| v[..2].contains(&id)),
                )
            } else {
                (
                    &mut self.contexts,
                    self.bindings.values().any(|v| v[2] == id),
                )
            };
            if !bound {
                if kind == DESTROY_CONTEXT {
                    renderer::context_destroyed(self.d, objects.get(id));
                    self.errors.remove(&id);
                    self.arrays.retain(|&(ctx, _), _| ctx != id);
                }
                objects.0[id as usize - 1] = 0;
            }
            bound
        });
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            if self.d != 0 {
                let pool = objc_autoreleasePoolPush();
                assert!(self.bindings.is_empty());
                if self.terminate(self.d) == 0 {
                    eprintln!(
                        "GPU session failed: eglTerminate error {:#x}",
                        eglGetError()
                    );
                }
                eglReleaseThread();
                objc_autoreleasePoolPop(pool);
            }
        }
        for event in self.events.0.drain(..) {
            if event != 0 {
                unsafe { objc_release(event) }
            }
        }
        if self.display_key != 0 {
            DISPLAY_KEYS.lock().unwrap()[self.display_key - 1] = false;
        }
    }
}

struct Worker<'a> {
    session: &'a Mutex<Session>,
    pack: PackBuffer,
    pool: H,
}

impl Worker<'_> {
    fn release(&mut self) -> u32 {
        self.pack.reset();
        let mut s = self.session.lock().unwrap();
        // SAFETY: release only this worker's ANGLE thread state.
        let ok = unsafe { eglReleaseThread() };
        if ok != 0 {
            s.bind([0; 3]);
        }
        ok
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        self.release();
        // SAFETY: the pool was pushed by this thread.
        unsafe { objc_autoreleasePoolPop(self.pool) };
    }
}

struct Input(BufReader<UnixStream>);
impl Input {
    fn word(&mut self) -> io::Result<u32> {
        let mut b = [0; 4];
        self.0.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    fn attrs(&mut self) -> io::Result<Vec<u32>> {
        let mut a = vec![];
        loop {
            let k = self.word()?;
            a.push(k);
            if k == 0x3038 {
                return Ok(a);
            }
            assert!(a.len() <= 128);
            a.push(self.word()?)
        }
    }
    fn bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        assert!(n <= LIMIT);
        let mut b = vec![0; n];
        self.0.read_exact(&mut b)?;
        Ok(b)
    }
}
// Arm before acknowledging SESSION, while the client is waiting. The
// watch follows this process across PID reuse. EOF alone proves nothing.
struct ClientExit {
    queue: OwnedFd,
    killed: Mutex<bool>,
}

impl ClientExit {
    fn watch(pid: libc::pid_t) -> io::Result<Self> {
        // SAFETY: the new queue is private and the change lives through kevent.
        unsafe {
            let fd = libc::kqueue();
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let queue = OwnedFd::from_raw_fd(fd);
            let event = libc::kevent {
                ident: pid as usize,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ONESHOT,
                fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            if libc::kevent(fd, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                queue,
                killed: Mutex::new(false),
            })
        }
    }

    fn cancelled(&self, kind: io::ErrorKind) -> io::Result<bool> {
        if !matches!(
            kind,
            io::ErrorKind::UnexpectedEof
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::ConnectionReset
        ) {
            return Ok(false);
        }
        let mut killed = self.killed.lock().unwrap();
        if !*killed {
            // Socket teardown can precede NOTE_EXIT. Only wait on a broken link.
            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            };
            // SAFETY: one initialized output slot on the session's live queue.
            unsafe {
                let mut event: libc::kevent = std::mem::zeroed();
                let n = libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    &mut event,
                    1,
                    &timeout,
                );
                if n < 0 {
                    return Err(io::Error::last_os_error());
                }
                *killed = n == 1
                    && event.flags & libc::EV_ERROR == 0
                    && event.fflags & libc::NOTE_EXITSTATUS != 0
                    && libc::WTERMSIG(event.data as i32) == libc::SIGKILL;
            }
        }
        Ok(*killed)
    }
}

// The control socket is a process capability. Each attached socket has its
// own ordered stream, so a blocking GL wait never stalls a sibling thread.
fn process(mut control: UnixStream, first: [u8; 1]) -> io::Result<()> {
    let session = Mutex::new(Session::default());
    if first != [SESSION] {
        // The native process-start control uses a single preconnected stream.
        return serve(control, &mut [first[0]], &session);
    }
    let mut pid: libc::pid_t = 0;
    let mut size = size_of_val(&pid) as libc::socklen_t;
    // SAFETY: LOCAL_PEERPID fills one pid_t on a connected control socket.
    if unsafe {
        libc::getsockopt(
            control.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut size,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let exit = ClientExit::watch(pid);
    control.set_read_timeout(None)?;
    control.write_all(&[SESSION])?;
    thread::scope(|scope| {
        let mut workers = Vec::new();
        while let Some(fd) = descriptor::receive(&control, true)? {
            let mut socket = UnixStream::from(fd);
            control.write_all(&[WORKER_READY])?;
            let session = &session;
            let exit = &exit;
            workers.push(scope.spawn(move || {
                let mut op = [0];
                let result = match socket.read(&mut op) {
                    Ok(0) => return,
                    Ok(_) => serve(socket, &mut op, session),
                    Err(e) => Err(e),
                };
                // A damaged worker must not take down the control channel
                // or discard presentation counts from healthy siblings.
                if let Err(e) = result {
                    let status = match exit {
                        Ok(watch) => watch.cancelled(e.kind()),
                        Err(err) => Err(io::Error::other(err.to_string())),
                    };
                    match status {
                        Ok(true) => eprintln!(
                            "GPU worker cancelled: pid={pid} SIGKILL op={} error={e}",
                            op[0]
                        ),
                        Ok(false) => {
                            eprintln!("GPU session failed: pid={pid} op={} error={e}", op[0])
                        }
                        Err(err) => eprintln!(
                            "GPU session failed: pid={pid} op={} error={e} exit watch={err}",
                            op[0]
                        ),
                    }
                }
            }));
            let mut i = 0;
            while i < workers.len() {
                if workers[i].is_finished() {
                    workers.swap_remove(i).join().unwrap();
                } else {
                    i += 1;
                }
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let presents = session.lock().unwrap().presents;
        if presents != 0 {
            // Other processes share this log. Emit the whole record in one write.
            let line = format!("GPU session pid={pid} presents={presents}\n");
            io::stderr().write_all(line.as_bytes())?;
        }
        Ok(())
    })
}

fn main() -> io::Result<()> {
    let path = std::env::args_os().nth(1).unwrap();
    let angle = std::env::current_exe()?.with_file_name("angle");
    let angle = if angle.is_dir() {
        angle
    } else {
        aim_paths::out().join("gpu-study/angle")
    };
    aim_host_gpu::set_library_dir(&angle);
    renderer::initialize().map_err(|e| io::Error::other(format!("ANGLE load failed {e}")))?;
    let socket = UnixListener::bind(&path)?;
    println!("ready");
    // Only the controller owns shutdown. A disconnected client must not
    // stall accept or end other processes' rendering sessions.
    let mut fds = [0, socket.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut workers = Vec::new();
    loop {
        // SAFETY: both descriptors remain open throughout the loop.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[0].revents != 0 {
            break;
        }
        let (mut stream, _) = socket.accept()?;
        workers.push(thread::spawn(move || {
            let timeout = Some(std::time::Duration::from_secs(15));
            stream.set_read_timeout(timeout)?;
            stream.set_write_timeout(timeout)?;
            let mut first = [0];
            stream.read_exact(&mut first)?;
            process(stream, first)
        }));
        let mut i = 0;
        while i < workers.len() {
            if workers[i].is_finished() {
                finish(workers.swap_remove(i));
            } else {
                i += 1;
            }
        }
    }
    for worker in workers {
        finish(worker);
    }
    Ok(())
}

fn finish(worker: thread::JoinHandle<io::Result<()>>) {
    match worker.join() {
        Ok(Ok(())) => (),
        Ok(Err(e)) => eprintln!("GPU session failed: {e}"),
        Err(_) => eprintln!("GPU session panicked"),
    }
}
