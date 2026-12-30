//! A connection's commands.

use super::*;

pub(super) fn serve(
    mut out: UnixStream,
    op: &mut [u8; 1],
    session: &Mutex<Session>,
) -> io::Result<()> {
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
                        .or_else(renderer::pending_error)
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
                        renderer::image_destroyed(display, image);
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
