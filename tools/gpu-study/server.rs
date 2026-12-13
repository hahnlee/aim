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
                renderer::image_destroyed(image);
            }
            for ctx in self.contexts.live() {
                renderer::context_destroyed(ctx);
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
                    renderer::context_destroyed(objects.get(id));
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
fn serve(mut out: UnixStream, op: &mut [u8; 1], session: &Mutex<Session>) -> io::Result<()> {
    let mut r = Input(BufReader::new(out.try_clone()?));
    let mut worker = Worker {
        session,
        pack: PackBuffer::default(),
        pool: unsafe { objc_autoreleasePoolPush() },
    };
    macro_rules! w {
        () => {
            r.word()?
        };
    }
    macro_rules! reply {
        ($($a:expr),*) => {{
            let mut b=[0;12];
            let mut rest=&mut b[..];
            $(rest.write_all(&($a as u32).to_le_bytes())?;)*
            let n=12-rest.len();
            out.write_all(&b[..n])?;
        }}
    }
    macro_rules! d {
        () => {{
            let id = w!();
            assert!(id <= 1);
            if id == 0 {
                0
            } else {
                session.lock().unwrap().d
            }
        }};
    }

    let mut pixels = Vec::new();
    let mut shared = None::<shared::Mapping>;
    let mut uploads = None::<shared::Mapping>;
    let mut vertices = Vec::new();
    let mut validation = true;
    let no_validation = session.lock().unwrap().no_validation.clone();
    loop {
        let mut in_flight = None;
        // SAFETY: sizes are bounded before allocating output storage. Every
        // pointer passed to ANGLE belongs to this request or the active session.
        unsafe {
            let enabled = !no_validation.load(std::sync::atomic::Ordering::Relaxed);
            if enabled != validation {
                eglSetValidationEnabledANGLE(enabled as u32);
                validation = enabled;
            }
            match op[0] {
                VALIDATION => {
                    let enabled = w!() != 0;
                    eglSetValidationEnabledANGLE(enabled as u32);
                    no_validation.store(!enabled, std::sync::atomic::Ordering::Relaxed);
                    validation = enabled;
                    reply!(VALIDATION)
                }
                LABEL_OBJECT => {
                    let (display, kind, id, label) =
                        (d!(), w!(), w!(), w!() as usize | (w!() as usize) << 32);
                    let s = session.lock().unwrap();
                    let object = match kind {
                        0x33b1 => display,
                        0x33b2 => s.contexts.get(id),
                        0x33b3 => s.surfaces.get(id),
                        0x33b4 => s.images.get(id),
                        0x33b5 => s.syncs.get(id),
                        0x33b6 => s.streams.get(id),
                        _ => 0,
                    };
                    reply!(eglLabelObjectKHR(display, kind, object, label))
                }
                COPY_EVENT => {
                    let (display, id) = (d!(), w!());
                    let mut s = session.lock().unwrap();
                    let event = eglCopyMetalSharedEventANGLE(display, s.syncs.get(id));
                    if event != 0 && s.events.live().any(|e| e == event) {
                        objc_release(event);
                    }
                    reply!(s.events.id(event))
                }
                DISPLAY => {
                    let mut s = session.lock().unwrap();
                    let key = s.key() as isize;
                    // ANGLE implements multi-draw on Metal in its GL frontend.
                    // The display retains this EGL attribute across initialization.
                    static FEATURES: std::sync::OnceLock<[usize; 2]> = std::sync::OnceLock::new();
                    let features = FEATURES.get_or_init(|| {
                        [
                            c"alwaysEnableEmulatedMultidrawExtensions".as_ptr() as usize,
                            0,
                        ]
                    });
                    s.d = eglGetPlatformDisplay(
                        0x3202,
                        0,
                        [
                            0x3203,
                            0x3489,
                            0x34dc,
                            key,
                            0x3466,
                            features.as_ptr() as isize,
                            0x3038,
                        ]
                        .as_ptr(),
                    );
                    reply!(s.d != 0)
                }
                EGL_ATTRIBUTE => {
                    let (kind, id, surface, key) = (w!(), w!(), w!(), w!());
                    let mut s = session.lock().unwrap();
                    let d = if id == 1 { s.d } else { 0 };
                    let mut value = 0;
                    let ok = match kind {
                        0 => eglQueryDisplayAttribEXT(d, key, &mut value),
                        1 => eglQueryDisplayAttribANGLE(d, key, &mut value),
                        2 => eglQueryDeviceAttribEXT(s.devices.get(id), key, &mut value),
                        3 => {
                            eglQuerySurfacePointerANGLE(d, s.surfaces.get(surface), key, &mut value)
                        }
                        4 => eglQueryDebugKHR(key, &mut value),
                        _ => return Err(io::Error::other("unknown attribute query")),
                    };
                    if ok != 0 {
                        value = match (kind, key) {
                            (0 | 1, 0x322c) => s.devices.id(value) as H,
                            (2 | 3, _) | (4, 0x33b8) => s.native_objects.id(value) as H,
                            _ => value,
                        };
                    }
                    reply!(ok);
                    out.write_all(&value.to_le_bytes())?;
                }
                TERMINATE => {
                    let display = d!();
                    worker.pack.reset();
                    reply!(session.lock().unwrap().terminate(display))
                }
                PROGRAM_CACHE => {
                    let (display, index, a, b) = (d!(), w!(), w!() as usize, w!() as usize);
                    assert!(a <= LIMIT && b <= LIMIT);
                    let (mut k, mut n) = (a as i32, b as i32);
                    let mut key = vec![0; a];
                    let mut binary = vec![0; b];
                    let ptr = |v: &mut Vec<u8>| {
                        if v.is_empty() {
                            std::ptr::null_mut()
                        } else {
                            v.as_mut_ptr()
                        }
                    };
                    eglProgramCacheQueryANGLE(
                        display,
                        index,
                        ptr(&mut key),
                        &mut k,
                        ptr(&mut binary),
                        &mut n,
                    );
                    reply!(k, n);
                    if k as usize <= a && n as usize <= b {
                        out.write_all(&key[..k as usize])?;
                        out.write_all(&binary[..n as usize])?;
                    }
                }
                INITIALIZE => {
                    let (mut a, mut b) = (0, 0);
                    let ok = eglInitialize(d!(), &mut a, &mut b);
                    reply!(ok, a, b)
                }
                CHOOSE_CONFIG | CONFIGS => {
                    let d = d!();
                    let size = w!();
                    assert!(size <= 4096);
                    let a = if op[0] == CONFIGS { vec![] } else { r.attrs()? };
                    let mut c = vec![0; size as usize];
                    let mut n = 0;
                    let p = if size == 0 {
                        std::ptr::null_mut()
                    } else {
                        c.as_mut_ptr()
                    };
                    let ok = if op[0] == CONFIGS {
                        eglGetConfigs(d, p, size, &mut n)
                    } else {
                        eglChooseConfig(d, a.as_ptr(), p, size, &mut n)
                    };
                    let mut v = vec![ok, n];
                    if ok != 0 {
                        let mut s = session.lock().unwrap();
                        v.extend(c.into_iter().take(n as usize).map(|c| s.configs.id(c)))
                    }
                    out.write_all(&v.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>())?;
                }
                CREATE_CONTEXT => {
                    let (d, config, share, attrs) = (d!(), w!(), w!(), r.attrs()?);
                    let mut s = session.lock().unwrap();
                    let c = eglCreateContext(
                        d,
                        s.configs.get(config),
                        s.contexts.get(share),
                        attrs.as_ptr(),
                    );
                    reply!(s.contexts.id(c))
                }
                CREATE_PBUFFER => {
                    let (d, config, attrs) = (d!(), w!(), r.attrs()?);
                    let mut s = session.lock().unwrap();
                    let q = eglCreatePbufferSurface(d, s.configs.get(config), attrs.as_ptr());
                    reply!(s.surfaces.id(q))
                }
                DESTROY_SURFACE | DESTROY_CONTEXT => {
                    let (d, id) = (d!(), w!());
                    let mut s = session.lock().unwrap();
                    let ok = if op[0] == DESTROY_SURFACE {
                        eglDestroySurface(d, s.surfaces.get(id))
                    } else {
                        eglDestroyContext(d, s.contexts.get(id))
                    };
                    if ok != 0 {
                        s.retired.push((op[0], id));
                        s.collect();
                    }
                    reply!(ok)
                }
                BIND_API => reply!(eglBindAPI(w!())),
                QUERY_API => reply!(eglQueryAPI()),
                RELEASE_THREAD => reply!(worker.release()),
                MAKE_CURRENT => {
                    let (d, draw, read, ctx) = (d!(), w!(), w!(), w!());
                    worker.pack.reset();
                    let mut s = session.lock().unwrap();
                    let ok = eglMakeCurrent(
                        d,
                        s.surfaces.get(draw),
                        s.surfaces.get(read),
                        s.contexts.get(ctx),
                    );
                    if ok != 0 {
                        s.bind([draw, read, ctx]);
                    }
                    reply!(ok)
                }
                QUERY_SURFACE | QUERY_CONTEXT | SURFACE_ATTRIB => {
                    let (d, id, k) = (d!(), w!(), w!());
                    let mut value = 0;
                    let arg = if op[0] == SURFACE_ATTRIB { w!() } else { 0 };
                    let s = session.lock().unwrap();
                    match op[0] {
                        QUERY_SURFACE => {
                            let ok = eglQuerySurface(d, s.surfaces.get(id), k, &mut value);
                            reply!(ok, value)
                        }
                        QUERY_CONTEXT => {
                            let ok = eglQueryContext(d, s.contexts.get(id), k, &mut value);
                            reply!(ok, value)
                        }
                        _ => reply!(eglSurfaceAttrib(d, s.surfaces.get(id), k, arg)),
                    }
                }
                QUERY_STRING | GL_STRING | STRING_I | EGL_STRING_I | DEVICE_STRING => {
                    let p = if op[0] == QUERY_STRING {
                        eglQueryString(d!(), w!())
                    } else if op[0] == DEVICE_STRING {
                        let id = w!();
                        let device = session.lock().unwrap().devices.get(id);
                        eglQueryDeviceStringEXT(device, w!())
                    } else if op[0] == EGL_STRING_I {
                        eglQueryStringiANGLE(d!(), w!(), w!())
                    } else if op[0] == STRING_I {
                        glGetStringi(w!(), w!())
                    } else {
                        glGetString(w!())
                    };
                    if p.is_null() {
                        reply!(0)
                    } else {
                        let b = CStr::from_ptr(p).to_bytes_with_nul();
                        reply!(b.len());
                        out.write_all(b)?
                    }
                }
                EGL_ERROR => reply!(eglGetError()),
                GL_ERROR => {
                    let mut s = session.lock().unwrap();
                    let ctx = s.bindings.get(&thread::current().id()).map_or(0, |v| v[2]);
                    let error = s
                        .errors
                        .get_mut(&ctx)
                        .and_then(|q| q.pop_front())
                        .unwrap_or_else(|| glGetError());
                    reply!(error)
                }
                IMPORT_FD => {
                    let (memory, object, size, ty) =
                        (w!() != 0, w!(), w!() as u64 | (w!() as u64) << 32, w!());
                    reply!(IMPORT_FD);
                    let file = descriptor::recv(&out)?;
                    let fd = file.as_ref().map_or(-1, AsRawFd::as_raw_fd);
                    let mut s = session.lock().unwrap();
                    let ctx = s.bindings.get(&thread::current().id()).map_or(0, |v| v[2]);
                    let pending = s.errors.entry(ctx).or_default();
                    for _ in 0..16 {
                        let error = glGetError();
                        if error == 0 {
                            break;
                        }
                        if !pending.contains(&error) {
                            pending.push_back(error);
                        }
                    }
                    if memory {
                        glImportMemoryFdEXT(object, size, ty, fd);
                    } else {
                        glImportSemaphoreFdEXT(object, ty, fd);
                    }
                    let error = glGetError();
                    if error == 0 {
                        if let Some(file) = file {
                            std::mem::forget(file);
                        }
                    } else if !pending.contains(&error) {
                        pending.push_back(error);
                    }
                    reply!(error == 0)
                }
                CREATE_PROGRAM => reply!(glCreateProgram()),
                CREATE_SHADER => reply!(glCreateShader(w!())),
                SHADER_SOURCE => {
                    let shader = w!();
                    let n = w!();
                    let b = r.bytes(n as usize)?;
                    glShaderSource(shader, 1, &b.as_ptr(), &(n as i32));
                }
                BIND_ATTRIB => {
                    let p = w!();
                    let i = w!();
                    let n = w!();
                    let name = CString::new(r.bytes(n as usize)?).unwrap();
                    glBindAttribLocation(p, i, name.as_ptr())
                }
                SHADER_IV | PROGRAM_IV => {
                    let mut x = [0; 3];
                    if op[0] == SHADER_IV {
                        glGetShaderiv(w!(), w!(), x.as_mut_ptr())
                    } else {
                        glGetProgramiv(w!(), w!(), x.as_mut_ptr())
                    }
                    reply!(x[0])
                }
                COMPILE => glCompileShader(w!()),
                ATTACH => glAttachShader(w!(), w!()),
                LINK => glLinkProgram(w!()),
                VIEWPORT => glViewport(w!(), w!(), w!(), w!()),
                USE_PROGRAM => glUseProgram(w!()),
                CLEAR => glClear(w!()),
                ENABLE_ARRAY => {
                    let i = w!();

                    glEnableVertexAttribArray(i)
                }
                CLEAR_COLOR => glClearColor(
                    f32::from_bits(w!()),
                    f32::from_bits(w!()),
                    f32::from_bits(w!()),
                    f32::from_bits(w!()),
                ),
                VAO => glBindVertexArray(w!()),
                ARRAY_STATE => {
                    let (i, on) = (w!(), w!() != 0);
                    match (i >= 0x8000, on) {
                        (true, true) => glEnableClientState(i),
                        (true, false) => glDisableClientState(i),
                        (false, true) => glEnableVertexAttribArray(i),
                        (false, false) => glDisableVertexAttribArray(i),
                    }
                }
                ARRAY_SOURCE => {
                    let (i, n, ty, norm, stride, buffer) = (w!(), w!(), w!(), w!(), w!(), w!());
                    let bound = render::integer(0x8894);
                    let p = if buffer != 0 {
                        if bound != buffer {
                            return Err(io::Error::other("vertex buffer binding changed"));
                        }
                        (w!() as usize | (w!() as usize) << 32) as *const u8
                    } else {
                        let (offset, length) = (w!() as usize, w!() as usize);
                        assert!(offset + length <= LIMIT);
                        let data = r.bytes(length)?;
                        let mut s = session.lock().unwrap();
                        let ctx = s.bindings[&thread::current().id()][2];
                        let v = s.arrays.entry((ctx, i)).or_default();
                        // Later ranges in the same multi-draw may start lower.
                        if v.len() < offset + length {
                            v.resize(offset + length, 0);
                        }
                        v[offset..offset + length].copy_from_slice(&data);
                        if bound != 0 {
                            glBindBuffer(0x8892, 0);
                        }
                        v.as_ptr()
                    };
                    match i {
                        0x8074 => glVertexPointer(n, ty, stride, p),
                        0x8075 => glNormalPointer(ty, stride, p),
                        0x8076 => glColorPointer(n, ty, stride, p),
                        0x8078 => glTexCoordPointer(n, ty, stride, p),
                        0x8844 => glMatrixIndexPointerOES(n, ty, stride, p),
                        0x86ad => glWeightPointerOES(n, ty, stride, p),
                        0x8b9c => glPointSizePointerOES(ty, stride, p),
                        _ => glVertexAttribPointer(i, n as i32, ty, norm as u8, stride as i32, p),
                    }
                    if buffer == 0 && bound != 0 {
                        glBindBuffer(0x8892, bound);
                    }
                }
                DRAW => {
                    let mode = w!();
                    let n = w!();
                    assert!(n <= 65536);
                    vertices.resize(n as usize * 8, 0);
                    r.0.read_exact(&mut vertices)?;
                    glVertexAttribPointer(0, 2, 0x1406, 0, 0, vertices.as_ptr());
                    glDrawArrays(mode, 0, n)
                }
                READ_PIXELS => {
                    let (x, y, w, h) = (w!(), w!(), w!(), w!());
                    assert!(w <= 4096 && h <= 4096);
                    if let Some(m) = &shared {
                        worker.pack.read(x, y, w, h, m.ptr())?;
                        reply!(READ_PIXELS)
                    } else {
                        pixels.resize((w * h * 4) as usize, 0);
                        glReadPixels(x, y, w, h, 0x1908, 0x1401, pixels.as_mut_ptr());
                        out.write_all(&pixels)?;
                    }
                }
                CONFIG_ATTRIB => {
                    let mut v = 0;
                    let (d, config, attr) = (d!(), w!(), w!());
                    let config = session.lock().unwrap().configs.get(config);
                    let ok = eglGetConfigAttrib(d, config, attr, &mut v);
                    reply!(ok, v)
                }
                CURRENT_DISPLAY => reply!(eglGetCurrentDisplay() != 0),
                CURRENT_SURFACE => {
                    let surface = eglGetCurrentSurface(w!());
                    reply!(session.lock().unwrap().surfaces.id(surface))
                }
                BIND_FRAMEBUFFER => glBindFramebuffer(w!(), w!()),
                SCISSOR => glScissor(w!(), w!(), w!(), w!()),
                ENABLE => glEnable(w!()),
                DISABLE => glDisable(w!()),
                IMPORT_BUFFER | NATIVE_WAIT => {
                    let display = d!();
                    let mut b = ImportBuffer {
                        display: display as u64,
                        ..Default::default()
                    };
                    if op[0] == IMPORT_BUFFER {
                        b.length = w!() as u64;
                        b.width = w!();
                        b.height = w!();
                        b.stride_bytes = w!();
                        b.format = w!() as i32;
                    }
                    // No following command can enter the BufReader until
                    // we reply to the descriptor transfer.
                    reply!(op[0]);
                    let fd =
                        descriptor::recv(&out)?.ok_or_else(|| io::Error::other("missing fd"))?;
                    if op[0] == IMPORT_BUFFER {
                        let id = if renderer::import_fd(&mut b, fd.as_fd()) == 0 {
                            session.lock().unwrap().images.id(b.image as H)
                        } else {
                            0
                        };
                        reply!(id)
                    } else {
                        reply!(renderer::wait(display, fd.as_fd()).is_ok())
                    }
                }
                DESTROY_IMAGE => {
                    let (display, id) = (d!(), w!());
                    let mut s = session.lock().unwrap();
                    let image = s.images.get(id);
                    let ok = eglDestroyImageKHR(display, image);
                    if ok != 0 {
                        renderer::image_destroyed(image);
                        s.images.0[id as usize - 1] = 0;
                    }
                    reply!(ok)
                }
                PRESENT | NATIVE_FENCE => {
                    let file = if op[0] == NATIVE_FENCE {
                        renderer::fence(d!()).ok()
                    } else {
                        let id = w!();
                        let image = session.lock().unwrap().images.get(id);
                        let mut p = Present {
                            image: image as u64,
                            src_width: w!(),
                            src_height: w!(),
                            dst_width: w!(),
                            dst_height: w!(),
                            fence: -1,
                            _reserved: 0,
                        };
                        // The daemon has no syscall hooks. A successful
                        // present transfers ownership of the raw sync_file.
                        let status = (aim_host_gpu::MODULE.call)(
                            FN_PRESENT,
                            (&raw mut p) as u64,
                            size_of::<Present>() as u64,
                        );
                        if status == 0 {
                            session.lock().unwrap().presents += 1;
                        }
                        (status == 0).then(|| OwnedFd::from_raw_fd(p.fence))
                    };
                    descriptor::send(&out, file.as_ref().map(AsRawFd::as_raw_fd))?;
                    // Darwin can discard a datagram queued while SCM_RIGHTS
                    // is the only reference to the receiving socket (#3122).
                    // The client receives this fd before sending its next op.
                    in_flight = file;
                }
                FLUSH => glFlush(),
                FENCE_SYNC => {
                    let sync = glFenceSync(w!(), w!());
                    reply!(
                        u32::try_from(sync)
                            .map_err(|_| io::Error::other("ANGLE SyncID overflow"))?
                    )
                }
                IS_SYNC => reply!(glIsSync(w!() as H)),
                DELETE_SYNC => glDeleteSync(w!() as H),
                CLIENT_WAIT_SYNC | WAIT_SYNC => {
                    let (sync, flags) = (w!() as H, w!());
                    let timeout = u64::from(w!()) | (u64::from(w!()) << 32);
                    if op[0] == WAIT_SYNC {
                        glWaitSync(sync, flags, timeout);
                    } else {
                        reply!(glClientWaitSync(sync, flags, timeout))
                    }
                }
                GET_SYNC => {
                    // All GLES sync properties are scalar.
                    let (mut n, mut value) = (-1, 0);
                    glGetSynciv(w!() as H, w!(), (w!() as i32).min(1), &mut n, &mut value);
                    reply!(n, value)
                }
                FINISH => {
                    glFinish();
                    reply!(FINISH)
                }
                UPLOAD_DRAIN => reply!(UPLOAD_DRAIN),
                SHARED | UPLOAD_REGION => {
                    let mut random = [0u8; 12];
                    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
                    let mut name = [0u8; 28];
                    let mut remaining = &mut name[..];
                    remaining.write_all(b"/ag")?;
                    for b in random {
                        write!(remaining, "{b:02x}")?;
                    }
                    let upload = op[0] == UPLOAD_REGION;
                    let slot = if upload { &mut uploads } else { &mut shared };
                    *slot = Some(shared::Mapping::open(&name, true, upload)?);
                    let name = Name(name);
                    out.write_all(&name.0)?;
                    let mut ack = [0];
                    r.0.read_exact(&mut ack)?;
                    if ack != *op {
                        return Err(io::Error::other("mapping acknowledgement"));
                    }
                }
                REGISTRY => decode::execute(&mut r, &mut out, session)?,
                _ => render::execute(op[0], &mut r, &mut out, session, uploads.as_ref())?,
            }
        }
        if r.0.read(op)? == 0 {
            break;
        }
        drop(in_flight);
    }
    Ok(())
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
