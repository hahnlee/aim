use super::*;

// The robust ANGLE variants report the exact number of elements written.
// Never copy the entire staging buffer to an unbounded GLES output.
macro_rules! query {
    ($name:ident, $robust:ident, $ty:ty, $capacity:literal, $($arg:ident:$type:ty),*) => {
        #[unsafe(no_mangle)]
        extern "C" fn $name($($arg:$type,)* dst: *mut $ty) {
            let mut values = [0 as $ty; $capacity];
            let mut count = 0i32;
            encode::$robust($($arg,)* $capacity, &raw mut count as usize, values.as_mut_ptr() as usize);
            if count > 0 {
                assert!(count as usize <= values.len());
                unsafe { std::ptr::copy_nonoverlapping(values.as_ptr(), dst, count as usize) };
            }
        }
    }
}
query!(glGetBooleanv, glGetBooleanvRobustANGLE, u8, 512, key:u32);
query!(glGetInteger64v, glGetInteger64vRobustANGLE, i64, 512, key:u32);
query!(glGetInteger64vEXT, glGetInteger64vRobustANGLE, i64, 512, key:u32);
query!(glGetUniformfv, glGetUniformfvRobustANGLE, f32, 16, program:u32, loc:i32);
query!(glGetUniformiv, glGetUniformivRobustANGLE, i32, 16, program:u32, loc:i32);
query!(glGetUniformuiv, glGetUniformuivRobustANGLE, u32, 16, program:u32, loc:i32);

#[unsafe(no_mangle)]
extern "C" fn glGetActiveUniformBlockiv(program: u32, block: u32, key: u32, dst: *mut i32) {
    let mut count = 1;
    if key == 0x8a43 {
        glGetActiveUniformBlockiv(program, block, 0x8a42, &mut count);
    }
    encode::glGetActiveUniformBlockivRobustANGLE(program, block, key, count, 0, dst as usize)
}

#[unsafe(no_mangle)]
extern "C" fn glMapBufferRangeEXT(target: u32, offset: usize, size: usize, access: u32) -> *mut u8 {
    proxy::glMapBufferRange(target, offset, size, access)
}
#[unsafe(no_mangle)]
extern "C" fn glMapBufferOES(target: u32, access: u32) -> *mut u8 {
    let mut size = 0i32;
    encode::glGetBufferParameteriv(target, 0x8764, &raw mut size as usize);
    proxy::glMapBufferRange(
        target,
        0,
        size.max(0) as usize,
        if access == 0x88b9 { 2 } else { 0 },
    )
}
#[unsafe(no_mangle)]
extern "C" fn glUnmapBufferOES(target: u32) -> u8 {
    proxy::glUnmapBuffer(target)
}

#[unsafe(no_mangle)]
extern "C" fn glGetBufferPointerv(target: u32, pname: u32, dst: *mut usize) {
    with_link(|l| {
        l.submit(MAPPED_ID, &[target, pname], &[]);
        let id = l.word();
        let state = l.state();
        let address = state.maps.get(&id).map_or(0, |m| m.0.as_ptr() as usize);
        unsafe { dst.write(address) }
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetBufferPointervOES(target: u32, pname: u32, dst: *mut usize) {
    glGetBufferPointerv(target, pname, dst)
}
#[unsafe(no_mangle)]
extern "C" fn glGetBufferPointervRobustANGLE(
    target: u32,
    pname: u32,
    count: i32,
    len: *mut i32,
    dst: *mut usize,
) {
    if count > 0 {
        glGetBufferPointerv(target, pname, dst);
    }
    if !len.is_null() {
        unsafe { len.write((count > 0) as i32) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn glFlushMappedBufferRange(target: u32, offset: usize, length: usize) {
    with_link(|l| {
        l.submit(MAPPED_ID, &[target, 0x88bd], &[]);
        let id = l.word();
        let bytes = l
            .state()
            .maps
            .get(&id)
            .and_then(|(data, access)| {
                if access & 0x10 == 0 {
                    return None;
                }
                data.get(offset..offset.checked_add(length)?)
                    .map(<[u8]>::to_vec)
            })
            .unwrap_or_default();
        l.submit(
            FLUSH_MAP,
            &[
                target,
                offset.encode(),
                length.encode(),
                bytes.len().encode(),
            ],
            &bytes,
        )
    })
}
#[unsafe(no_mangle)]
extern "C" fn glFlushMappedBufferRangeEXT(target: u32, offset: usize, length: usize) {
    glFlushMappedBufferRange(target, offset, length)
}

#[unsafe(no_mangle)]
extern "C" fn eglDestroyImage(d: H, image: H) -> u32 {
    eglDestroyImageKHR(d, image)
}
#[unsafe(no_mangle)]
extern "C" fn eglTerminate(d: H) -> u32 {
    let ok = ask(TERMINATE, &[d as u32]);
    if ok != 0 {
        contexts().lock().unwrap().clear();
    }
    ok
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryStringiANGLE(d: H, name: u32, index: u32) -> *const c_char {
    with_link(|l| {
        l.submit(EGL_STRING_I, &[d as u32, name, index], &[]);
        l.string()
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglProgramCacheQueryANGLE(
    d: H,
    index: u32,
    key: *mut u8,
    key_size: *mut i32,
    binary: *mut u8,
    size: *mut i32,
) {
    with_link(|l| {
        let capacity = |p: *mut u8, n: *mut i32| {
            if p.is_null() || n.is_null() {
                0
            } else {
                unsafe { (*n).max(0) as u32 }
            }
        };
        let a = capacity(key, key_size);
        let b = capacity(binary, size);
        l.submit(PROGRAM_CACHE, &[d as u32, index, a, b], &[]);
        let k = l.word();
        let n = l.word();
        unsafe {
            if !key_size.is_null() {
                key_size.write(k as i32);
            }
            if !size.is_null() {
                size.write(n as i32);
            }
        }
        if k <= a && n <= b {
            l.copy_to(key, k as usize);
            l.copy_to(binary, n as usize);
        }
    })
}

#[unsafe(no_mangle)]
extern "C" fn glGetFixedv(key: u32, dst: *mut u8) {
    with_link(|l| {
        l.submit(GET_STATE, &[key, 2], &[]);
        let n = l.word();
        l.copy_to(dst, n as usize * 4);
    })
}

fn attribute(kind: u32, object: H, surface: H, key: u32, value: *mut usize) -> u32 {
    with_link(|l| {
        l.submit(
            EGL_ATTRIBUTE,
            &[kind, object as u32, surface as u32, key],
            &[],
        );
        let ok = l.word();
        let mut data = [0; 8];
        l.receive(&mut data);
        if ok != 0 && !value.is_null() {
            unsafe { value.write(usize::from_le_bytes(data)) }
        }
        ok
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryDisplayAttribEXT(d: H, k: u32, v: *mut usize) -> u32 {
    attribute(0, d, 0, k, v)
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryDisplayAttribANGLE(d: H, k: u32, v: *mut usize) -> u32 {
    attribute(1, d, 0, k, v)
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryDeviceAttribEXT(id: H, k: u32, v: *mut usize) -> u32 {
    attribute(2, id, 0, k, v)
}
#[unsafe(no_mangle)]
extern "C" fn eglQuerySurfacePointerANGLE(d: H, s: H, k: u32, v: *mut usize) -> u32 {
    attribute(3, d, s, k, v)
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryDebugKHR(k: u32, v: *mut usize) -> u32 {
    attribute(4, 0, 0, k, v)
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryDeviceStringEXT(id: H, k: u32) -> *const c_char {
    with_link(|l| {
        l.submit(DEVICE_STRING, &[id as u32, k], &[]);
        l.string()
    })
}

#[unsafe(no_mangle)]
extern "C" fn eglSetValidationEnabledANGLE(enabled: u32) {
    let _ = ask(VALIDATION, &[enabled]);
}
#[unsafe(no_mangle)]
extern "C" fn eglLabelObjectKHR(d: H, kind: u32, object: H, label: H) -> i32 {
    ask(
        LABEL_OBJECT,
        &[
            d as u32,
            kind,
            object as u32,
            label as u32,
            (label >> 32) as u32,
        ],
    ) as i32
}
#[unsafe(no_mangle)]
extern "C" fn eglCopyMetalSharedEventANGLE(d: H, sync: H) -> H {
    ask(COPY_EVENT, &[d as u32, sync as u32]) as H
}

// ANGLE assumes ownership only on a successful import. The descriptor in the
// renderer is a duplicate, never the client's descriptor number.
fn import_fd(memory: bool, object: u32, size: u64, ty: u32, fd: i32) {
    with_link(|l| {
        l.submit(
            IMPORT_FD,
            &[memory as u32, object, size as u32, (size >> 32) as u32, ty],
            &[],
        );
        assert_eq!(l.word(), IMPORT_FD as u32);
        let valid = fd >= 0 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0;
        descriptor::send(&l.socket, valid.then_some(fd)).unwrap();
        if l.word() != 0 && valid {
            unsafe {
                libc::close(fd);
            }
        }
    })
}
#[unsafe(no_mangle)]
extern "C" fn glImportMemoryFdEXT(object: u32, size: u64, ty: u32, fd: i32) {
    import_fd(true, object, size, ty, fd)
}
#[unsafe(no_mangle)]
extern "C" fn glImportSemaphoreFdEXT(object: u32, ty: u32, fd: i32) {
    import_fd(false, object, 0, ty, fd)
}
