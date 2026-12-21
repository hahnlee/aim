use super::*;

// The probe passes valid GLES inputs. Only the client dereferences guest
// addresses. The daemon receives copied payloads or checked buffer offsets.
macro_rules! commands {
    ($($name:ident($($a:ident: $t:ty),*) $(requires $binding:literal)?;)*) => {$(
        #[unsafe(no_mangle)]
        extern "C" fn $name($($a: $t),*) {
            with_link(|l| l.submit(COMMAND, &[Command::$name as u32, $($a.encode()),*], &[]))
        }
    )*}
}
include!("calls.rs");

#[unsafe(no_mangle)]
extern "C" fn glBindBuffer(target: u32, buffer: u32) {
    with_link(|l| {
        match target {
            0x8893 => l.state().arrays.bind_elements(buffer),
            0x8892 => l.state().array = buffer,
            0x88eb => l.state().pack = buffer,
            0x88ec => l.state().unpack = buffer,
            _ => {}
        }
        l.submit(BIND_BUFFER, &[target, buffer], &[])
    })
}
#[unsafe(no_mangle)]
extern "C" fn glPixelStorei(key: u32, value: u32) {
    with_link(|l| {
        l.state().pixel_store(key, value);
        l.submit(PIXEL_STORE, &[key, value], &[])
    })
}

fn data<'a>(p: *const u8, n: usize) -> &'a [u8] {
    assert!(n <= LIMIT);
    if n == 0 {
        return &[];
    }
    assert!(!p.is_null());
    unsafe { std::slice::from_raw_parts(p.map_addr(buffer_addr), n) }
}
impl Link {
    pub(super) fn copy_to(&mut self, p: *mut u8, n: usize) {
        assert!(n <= LIMIT);
        if n > 0 {
            assert!(!p.is_null());
            unsafe { self.receive(std::slice::from_raw_parts_mut(p.map_addr(buffer_addr), n)) }
        }
    }
    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.context.as_ref().unwrap().lock().unwrap()
    }
}

#[derive(Default)]
pub(super) struct State {
    pub arrays: arrays::Arrays,
    pub array: u32,
    pub pack: u32,
    pub unpack: u32,
    pub pack_layout: [u32; 4],
    pub skips: [u32; 2],
    align: usize,
    row: usize,
    pub(super) maps: HashMap<u32, (Vec<u8>, u32)>,
}
impl State {
    fn pixel_store(&mut self, key: u32, v: u32) {
        match key {
            0xcf5 if matches!(v, 1 | 2 | 4 | 8) => self.align = v as usize,
            0xcf2 if (v as i32) >= 0 => self.row = v as usize,
            0xd02..=0xd05 if (v as i32) >= 0 => self.pack_layout[(key - 0xd02) as usize] = v,
            0xcf3 | 0xcf4 if (v as i32) >= 0 => self.skips[(key - 0xcf3) as usize] = v,
            _ => {}
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn glBufferData(target: u32, size: usize, p: *const u8, usage: u32) {
    assert!(size <= LIMIT);
    with_link(|l| {
        l.submit(
            BUFFER_DATA,
            &[target, size as u32, usage, (!p.is_null()) as u32],
            if p.is_null() { &[] } else { data(p, size) },
        )
    })
}
#[unsafe(no_mangle)]
extern "C" fn glBufferSubData(target: u32, offset: usize, size: usize, p: *const u8) {
    with_link(|l| {
        l.submit(
            BUFFER_SUB,
            &[target, offset.encode(), size.encode()],
            data(p, size),
        )
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn glMapBufferRange(
    target: u32,
    offset: usize,
    size: usize,
    access: u32,
) -> *mut u8 {
    assert!(size <= LIMIT);
    with_link(|l| {
        l.submit(MAP, &[target, offset.encode(), size.encode(), access], &[]);
        let id = l.word();
        if id == 0 {
            return std::ptr::null_mut();
        }
        // Keep one stable allocation per mapped name until unmap, including
        // when another buffer is bound to the same target in between.
        let mut bytes = vec![0; size];
        if access & 1 != 0 || access == 2 {
            l.receive(&mut bytes)
        }
        let p = bytes.as_mut_ptr();
        assert!(l.state().maps.insert(id, (bytes, access)).is_none());
        p
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn glUnmapBuffer(target: u32) -> u8 {
    with_link(|l| {
        l.submit(UNMAP, &[target], &[]);
        let id = l.word();
        if id != 0 {
            let (bytes, access) = l.state().maps.remove(&id).unwrap();
            if access & 0x12 == 2 {
                l.socket.write_all(&bytes).unwrap()
            }
        }
        l.word() as u8
    })
}
#[unsafe(no_mangle)]
extern "C" fn glTexSubImage2D(
    target: u32,
    level: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    format: u32,
    ty: u32,
    p: *const u8,
) {
    with_link(|l| {
        let n = {
            let s = l.state();
            if s.unpack != 0 {
                None
            } else {
                Some(upload_span(w, h, format, ty, s.row, s.align, s.skips))
            }
        };
        let args = [
            target,
            level,
            x,
            y,
            w,
            h,
            format,
            ty,
            n.map_or(u32::MAX, Word::encode),
        ];
        if let Some(n @ 8192..=shared::LIMIT) = n {
            // Publish the command only after copying the entire texture.
            // Drain earlier reads before reusing any part of the mapping.
            if l.uploads.is_none() {
                l.uploads = Some(l.region(UPLOAD_REGION));
            }
            if l.upload_end + n > (4 << 20).max(n) {
                l.submit(UPLOAD_DRAIN, &[], &[]);
                assert_eq!(l.word(), UPLOAD_DRAIN as u32);
                l.upload_end = 0;
            }
            let at = l.upload_end;
            let src = data(p, n);
            // SAFETY: a disjoint range of this worker's writable region.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr(),
                    l.uploads.as_ref().unwrap().ptr().add(at),
                    n,
                );
            }
            l.upload_end = (at + n).next_multiple_of(16);
            l.submit(TEX_SHARED, &args, &(at as u32).to_le_bytes())
        } else if let Some(n) = n {
            l.submit(TEX_UPLOAD, &args, data(p, n))
        } else {
            l.submit(TEX_UPLOAD, &args, &(p as usize).to_le_bytes())
        }
    })
}
macro_rules! objects {
    ($($i:literal,$gen:ident,$del:ident;)*) => {$(
        #[unsafe(no_mangle)]
        extern "C" fn $gen(n:u32,ids:*mut u32) {
            with_link(|l|{l.submit(OBJECTS,&[$i,n],&[]);l.copy_to(ids.cast(),n as usize*4)})
        }
        #[unsafe(no_mangle)]
        extern "C" fn $del(n: u32, ids: *const u32) {
            with_link(|l| {
                let bytes = data(ids.cast(), n as usize * 4);
                if $i == 0 {
                    let mut s = l.state();
                    for id in bytes.chunks_exact(4) {
                        let id = u32::from_le_bytes(id.try_into().unwrap());
                        if s.array == id { s.array = 0; }
                        if s.pack==id {s.pack=0;}
                        if s.unpack==id {s.unpack=0;}
                        s.arrays.delete(id);
                        s.maps.remove(&id);
                    }
                }
                if $i == 5 {
                    for id in bytes.chunks_exact(4) {
                        l.state().arrays.delete_vao(u32::from_le_bytes(id.try_into().unwrap()));
                    }
                }
                l.submit(DELETE, &[$i, n], bytes)
            })
        }
    )*}
}
objects! {
    0,glGenBuffers,glDeleteBuffers;
    1,glGenTextures,glDeleteTextures;
    2,glGenFramebuffers,glDeleteFramebuffers;
    3,glGenRenderbuffers,glDeleteRenderbuffers;
    4,glGenSamplers,glDeleteSamplers;
    5,glGenVertexArrays,glDeleteVertexArrays;
}
#[unsafe(no_mangle)]
extern "C" fn glEGLImageTargetTexture2DOES(target: u32, image: H) {
    with_link(|l| l.submit(IMAGE_TEXTURE, &[target, image.encode()], &[]))
}
#[unsafe(no_mangle)]
extern "C" fn glCheckFramebufferStatus(target: u32) -> u32 {
    ask(STATUS, &[target])
}
#[unsafe(no_mangle)]
extern "C" fn glIsTexture(id: u32) -> u8 {
    ask(IS_TEXTURE, &[id]) as u8
}
#[unsafe(no_mangle)]
extern "C" fn glGetStringi(name: u32, i: u32) -> *const c_char {
    with_link(|l| {
        l.submit(STRING_I, &[name, i], &[]);
        l.string()
    })
}
fn state_query(key: u32, p: *mut u8, float: bool) {
    with_link(|l| {
        l.submit(GET_STATE, &[key, float as u32], &[]);
        let n = l.word();
        l.copy_to(p, n as usize * 4)
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetIntegerv(k: u32, p: *mut u32) {
    state_query(k, p.cast(), false)
}
#[unsafe(no_mangle)]
extern "C" fn glGetFloatv(k: u32, p: *mut f32) {
    state_query(k, p.cast(), true)
}
#[unsafe(no_mangle)]
extern "C" fn glGetShaderPrecisionFormat(
    shader: u32,
    ty: u32,
    range: *mut u32,
    precision: *mut u32,
) {
    with_link(|l| {
        l.submit(PRECISION, &[shader, ty], &[]);
        l.copy_to(range.cast(), 8);
        l.copy_to(precision.cast(), 4)
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetInternalformativ(t: u32, f: u32, k: u32, n: u32, p: *mut u32) {
    with_link(|l| {
        l.submit(INTERNAL_FORMAT, &[t, f, k, n], &[]);
        l.copy_to(p.cast(), n as usize * 4)
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetAttachedShaders(program: u32, max: u32, count: *mut u32, p: *mut u32) {
    with_link(|l| {
        l.submit(ATTACHED, &[program, max], &[]);
        let n = l.word();
        assert!(n <= max);
        if !count.is_null() {
            unsafe { *count = n }
        }
        l.copy_to(p.cast(), n as usize * 4)
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetProgramBinary(
    program: u32,
    max: u32,
    len: *mut u32,
    format: *mut u32,
    p: *mut u8,
) {
    with_link(|l| {
        l.submit(PROGRAM_BINARY, &[program, max], &[]);
        let n = l.word();
        assert!(n <= max);
        unsafe {
            if !len.is_null() {
                *len = n
            }
            *format = l.word()
        };
        l.copy_to(p, n as usize)
    })
}
#[unsafe(no_mangle)]
extern "C" fn glProgramBinary(program: u32, format: u32, p: *const u8, n: u32) {
    with_link(|l| l.submit(LOAD_BINARY, &[program, format, n], data(p, n as usize)))
}
fn name(op: u32, program: u32, a: u32, b: u32, p: *const c_char) -> i32 {
    let s = unsafe { CStr::from_ptr(p) }.to_bytes();
    with_link(|l| {
        l.submit(NAME, &[op, program, a, b, s.len().encode()], s);
        if op == 0 { l.word() as i32 } else { 0 }
    })
}
#[unsafe(no_mangle)]
extern "C" fn glGetUniformLocation(program: u32, p: *const c_char) -> i32 {
    name(0, program, 0, 0, p)
}
#[unsafe(no_mangle)]
extern "C" fn glBindUniformLocationCHROMIUM(program: u32, i: u32, p: *const c_char) {
    name(1, program, i, 0, p);
}
#[unsafe(no_mangle)]
extern "C" fn glBindFragDataLocationEXT(program: u32, i: u32, p: *const c_char) {
    name(2, program, i, 0, p);
}
#[unsafe(no_mangle)]
extern "C" fn glBindFragDataLocationIndexedEXT(program: u32, i: u32, b: u32, p: *const c_char) {
    name(3, program, i, b, p);
}
#[unsafe(no_mangle)]
extern "C" fn glObjectLabelKHR(kind: u32, id: u32, len: i32, p: *const c_char) {
    let s = if p.is_null() {
        &[][..]
    } else if len < 0 {
        unsafe { CStr::from_ptr(p) }.to_bytes()
    } else {
        data(p.cast(), len as usize)
    };
    with_link(|l| l.submit(LABEL, &[kind, id, s.len().encode()], s))
}
macro_rules! uniforms {
    ($($name:ident,$n:literal,$kind:literal $(,$transpose:ident)?;)*)=>{$(
        #[unsafe(no_mangle)]
        extern "C" fn $name(loc:u32,count:u32,$($transpose:u8,)?p:*const u8){
            #[allow(unused_mut)] let mut args=[$kind,loc,count,0];
            $(args[3]=$transpose as u32;)?
            with_link(|l|l.submit(UNIFORM,&args,data(p,count as usize*$n*4)))
        }
    )*}
}
uniforms! {
    glUniform1fv,1,1;
    glUniform2fv,2,2;
    glUniform3fv,3,3;
    glUniform4fv,4,4;
    glUniformMatrix2fv,4,5,transpose;
    glUniformMatrix3fv,9,6,transpose;
    glUniformMatrix4fv,16,7,transpose;
    glUniform1iv,1,8;
}

#[unsafe(no_mangle)]
extern "C" fn eglGetConfigs(d: H, out: *mut H, size: u32, count: *mut u32) -> u32 {
    with_link(|l| {
        l.submit(
            CONFIGS,
            &[d as u32, if out.is_null() { 0 } else { size }],
            &[],
        );
        let ok = l.word();
        let n = l.word();
        if ok != 0 {
            unsafe { *count = n };
            if !out.is_null() {
                assert!(n <= size);
                for i in 0..n {
                    unsafe { *out.add(i as usize) = l.word() as H }
                }
            }
        }
        ok
    })
}
fn query(op: u8, d: H, id: H, k: u32, p: *mut u32) -> u32 {
    with_link(|l| {
        l.submit(op, &[d as u32, id as u32, k], &[]);
        let ok = l.word();
        let value = l.word();
        if ok != 0 {
            unsafe { *p = value }
        }
        ok
    })
}
#[unsafe(no_mangle)]
extern "C" fn eglQuerySurface(d: H, id: H, k: u32, p: *mut u32) -> u32 {
    query(QUERY_SURFACE, d, id, k, p)
}
#[unsafe(no_mangle)]
extern "C" fn eglQueryContext(d: H, id: H, k: u32, p: *mut u32) -> u32 {
    query(QUERY_CONTEXT, d, id, k, p)
}
#[unsafe(no_mangle)]
extern "C" fn eglSurfaceAttrib(d: H, id: H, k: u32, v: u32) -> u32 {
    ask(SURFACE_ATTRIB, &[d as u32, id as u32, k, v])
}
