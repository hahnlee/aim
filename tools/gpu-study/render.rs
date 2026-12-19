// Decoding for the trusted Skia probe. Never interpret a guest pointer as
// an address here. Only offsets into an active buffer may cross the link.
use super::*;
macro_rules! commands {
    ($($name:ident($($a:ident: $t:ty),*) $(requires $binding:literal)?;)*) => {
        unsafe extern "C" {$(fn $name($($a: $t),*);)*}
        #[allow(non_snake_case)]
        fn command(r: &mut Input) -> io::Result<()> {
            let op = r.word()?;
            $(if op == Command::$name as u32 {
                $(let $a = <$t>::decode(r.word()?);)*
                $(assert_ne!(integer($binding), 0);)?
                unsafe { $name($($a),*) };
                return Ok(());
            })*
            Err(io::Error::other("unknown GLES command"))
        }
    }
}
include!("calls.rs");
unsafe extern "C" {
    fn glPixelStorei(key: u32, value: u32);
    fn glGetFixedv(k: u32, p: *mut u32);
    fn glGetIntegerv(k: u32, p: *mut u32);
    fn glGetShaderPrecisionFormat(s: u32, k: u32, range: *mut u32, precision: *mut u32);
    fn glGetInternalformativ(t: u32, f: u32, k: u32, n: u32, p: *mut u32);
    fn glGetAttachedShaders(program: u32, max: u32, n: *mut u32, p: *mut u32);
    fn glGetProgramBinary(program: u32, max: u32, len: *mut u32, format: *mut u32, p: *mut u8);
    fn glProgramBinary(program: u32, format: u32, p: *const u8, len: u32);
    fn glGetUniformLocation(program: u32, p: *const c_char) -> i32;
    fn glBindUniformLocationCHROMIUM(program: u32, i: u32, p: *const c_char);
    fn glBindFragDataLocationEXT(program: u32, i: u32, p: *const c_char);
    fn glBindFragDataLocationIndexedEXT(program: u32, i: u32, b: u32, p: *const c_char);
    fn glObjectLabelKHR(kind: u32, id: u32, n: u32, p: *const u8);
    fn glEGLImageTargetTexture2DOES(target: u32, image: H);
    fn glCheckFramebufferStatus(target: u32) -> u32;
    fn glIsTexture(id: u32) -> u8;
    fn glBufferSubData(t: u32, offset: usize, size: usize, p: *const u8);
    fn glGetBufferPointerv(target: u32, k: u32, p: *mut *mut u8);
    fn glFlushMappedBufferRange(target: u32, offset: isize, length: isize);
    fn glTexSubImage2D(
        t: u32,
        level: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        f: u32,
        ty: u32,
        p: *const u8,
    );
    fn glGenTextures(n: i32, p: *mut u32);
    fn glDeleteTextures(n: i32, p: *const u32);
    fn glGenFramebuffers(n: i32, p: *mut u32);
    fn glDeleteFramebuffers(n: i32, p: *const u32);
    fn glGenRenderbuffers(n: i32, p: *mut u32);
    fn glDeleteRenderbuffers(n: i32, p: *const u32);
    fn glGenSamplers(n: i32, p: *mut u32);
    fn glDeleteSamplers(n: i32, p: *const u32);
    fn glGenVertexArrays(n: i32, p: *mut u32);
    fn glDeleteVertexArrays(n: i32, p: *const u32);
    fn glUniform1fv(loc: u32, n: u32, p: *const u32);
    fn glUniform2fv(loc: u32, n: u32, p: *const u32);
    fn glUniform3fv(loc: u32, n: u32, p: *const u32);
    fn glUniform4fv(loc: u32, n: u32, p: *const u32);
    fn glUniform1iv(loc: u32, n: u32, p: *const u32);
    fn glUniformMatrix2fv(loc: u32, n: u32, transpose: u8, p: *const u32);
    fn glUniformMatrix3fv(loc: u32, n: u32, transpose: u8, p: *const u32);
    fn glUniformMatrix4fv(loc: u32, n: u32, transpose: u8, p: *const u32);
}
pub(super) fn integer(key: u32) -> u32 {
    let mut value = 0;
    unsafe { glGetIntegerv(key, &mut value) };
    value
}
fn bound(target: u32) -> u32 {
    integer(match target {
        0x8892 => 0x8894,
        0x8893 => 0x8895,
        0x88eb => 0x88ed,
        0x88ec => 0x88ef,
        0x8f36 | 0x8f37 => target,
        0x8a11 => 0x8a28,
        0x8c8e => 0x8c8f,
        0x8f3f => 0x8f43,
        0x90ee => 0x90ef,
        0x90d2 => 0x90d3,
        0x92c0 => 0x92c1,
        0x8c2a => 0x8c2a,
        _ => return 0,
    })
}
fn bytes(words: &[u32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), size_of_val(words)) }
}
fn words(n: u32) -> Vec<u32> {
    assert!(n <= 1 << 20);
    vec![0; n as usize]
}
pub(super) fn execute(
    op: u8,
    r: &mut Input,
    out: &mut UnixStream,
    session: &Mutex<Session>,
    uploads: Option<&shared::Mapping>,
) -> io::Result<()> {
    macro_rules! w {
        () => {
            r.word()?
        };
    }
    unsafe {
        match op {
            COMMAND => command(r)?,
            BIND_BUFFER => glBindBuffer(w!(), w!()),
            PIXEL_STORE => glPixelStorei(w!(), w!()),
            ATTRIBUTE => {
                assert_ne!(integer(0x8894), 0);
                glVertexAttribPointer(
                    w!(),
                    w!() as i32,
                    w!(),
                    w!() as u8,
                    w!() as i32,
                    w!() as usize as *const u8,
                )
            }
            DRAW_BUFFER => glDrawArrays(w!(), w!() as i32, w!()),
            STATUS => out.write_all(bytes(&[glCheckFramebufferStatus(w!())]))?,
            IS_TEXTURE => out.write_all(bytes(&[glIsTexture(w!()) as u32]))?,
            IMAGE_TEXTURE => {
                let (target, id) = (w!(), w!());
                let image = session.lock().unwrap().images.get(id);
                glEGLImageTargetTexture2DOES(target, image)
            }
            OBJECTS | DELETE => {
                let (kind, n) = (w!(), w!());
                let mut ids = words(n);
                let p = ids.as_mut_ptr();
                let n = n as i32;
                if op == DELETE {
                    for id in &mut ids {
                        *id = w!()
                    }
                    match kind {
                        0 => glDeleteBuffers(n, p),
                        1 => glDeleteTextures(n, p),
                        2 => glDeleteFramebuffers(n, p),
                        3 => glDeleteRenderbuffers(n, p),
                        4 => glDeleteSamplers(n, p),
                        5 => glDeleteVertexArrays(n, p),
                        _ => return Err(io::Error::other("unknown object type")),
                    }
                } else {
                    match kind {
                        0 => glGenBuffers(n, p),
                        1 => glGenTextures(n, p),
                        2 => glGenFramebuffers(n, p),
                        3 => glGenRenderbuffers(n, p),
                        4 => glGenSamplers(n, p),
                        5 => glGenVertexArrays(n, p),
                        _ => return Err(io::Error::other("unknown object type")),
                    }
                    out.write_all(bytes(&ids))?;
                }
            }
            GET_STATE => {
                let (key, float) = (w!(), w!());
                let mut v = [0; 512];
                let mut len = 0;
                let get = if float != 0 {
                    decode::glGetFloatvRobustANGLE
                } else {
                    decode::glGetIntegervRobustANGLE
                };
                get(
                    key,
                    v.len() as i32,
                    &raw mut len as usize,
                    v.as_mut_ptr() as usize,
                );
                if float == 2 && len > 0 {
                    glGetFixedv(key, v.as_mut_ptr());
                }
                out.write_all(bytes(&[len as u32]))?;
                out.write_all(bytes(&v[..len as usize]))?;
            }
            PRECISION => {
                let mut range = [0; 2];
                let mut precision = 0;
                glGetShaderPrecisionFormat(w!(), w!(), range.as_mut_ptr(), &mut precision);
                out.write_all(bytes(&[range[0], range[1], precision]))?;
            }
            INTERNAL_FORMAT => {
                let (t, f, k, n) = (w!(), w!(), w!(), w!());
                let mut v = words(n);
                glGetInternalformativ(t, f, k, n, v.as_mut_ptr());
                out.write_all(bytes(&v))?;
            }
            ATTACHED => {
                let (program, max) = (w!(), w!());
                let mut v = words(max);
                let mut n = 0;
                glGetAttachedShaders(program, max, &mut n, v.as_mut_ptr());
                out.write_all(bytes(&[n]))?;
                out.write_all(bytes(&v[..n as usize]))?;
            }
            PROGRAM_BINARY => {
                let (program, max) = (w!(), w!());
                assert!(max as usize <= LIMIT);
                let mut v = vec![0; max as usize];
                let (mut n, mut f) = (0, 0);
                glGetProgramBinary(program, max, &mut n, &mut f, v.as_mut_ptr());
                out.write_all(bytes(&[n, f]))?;
                out.write_all(&v[..n as usize])?;
            }
            LOAD_BINARY => {
                let (program, f, n) = (w!(), w!(), w!());
                let b = r.bytes(n as usize)?;
                glProgramBinary(program, f, b.as_ptr(), n)
            }
            NAME => {
                let (op, program, a, b, n) = (w!(), w!(), w!(), w!(), w!());
                let name = CString::new(r.bytes(n as usize)?).unwrap();
                let p = name.as_ptr();
                match op {
                    0 => out.write_all(bytes(&[glGetUniformLocation(program, p) as u32]))?,
                    1 => glBindUniformLocationCHROMIUM(program, a, p),
                    2 => glBindFragDataLocationEXT(program, a, p),
                    3 => glBindFragDataLocationIndexedEXT(program, a, b, p),
                    _ => return Err(io::Error::other("unknown name query")),
                }
            }
            LABEL => {
                let (kind, id, n) = (w!(), w!(), w!());
                let b = r.bytes(n as usize)?;
                glObjectLabelKHR(kind, id, n, b.as_ptr())
            }
            UNIFORM => {
                let (kind, loc, n, tr) = (w!(), w!(), w!(), w!() as u8);
                let width = [0, 1, 2, 3, 4, 4, 9, 16, 1][kind as usize];
                let mut v = words(n.checked_mul(width).unwrap());
                for x in &mut v {
                    *x = w!()
                }
                let p = v.as_ptr();
                match kind {
                    1 => glUniform1fv(loc, n, p),
                    2 => glUniform2fv(loc, n, p),
                    3 => glUniform3fv(loc, n, p),
                    4 => glUniform4fv(loc, n, p),
                    5 => glUniformMatrix2fv(loc, n, tr, p),
                    6 => glUniformMatrix3fv(loc, n, tr, p),
                    7 => glUniformMatrix4fv(loc, n, tr, p),
                    8 => glUniform1iv(loc, n, p),
                    _ => return Err(io::Error::other("unknown uniform")),
                }
            }
            BUFFER_DATA => {
                let (target, n, usage, has) = (w!(), w!() as usize, w!(), w!());
                assert!(n <= LIMIT);
                let b = if has != 0 { Some(r.bytes(n)?) } else { None };
                glBufferData(
                    target,
                    n as isize,
                    b.as_ref().map_or(std::ptr::null(), |b| b.as_ptr()),
                    usage,
                )
            }
            BUFFER_SUB => {
                let (t, o, n) = (w!(), w!() as usize, w!() as usize);
                let b = r.bytes(n)?;
                glBufferSubData(t, o, n, b.as_ptr())
            }
            MAPPED_ID => {
                let (target, key) = (w!(), w!());
                let mut p = std::ptr::null_mut();
                glGetBufferPointerv(target, key, &mut p);
                out.write_all(bytes(&[if p.is_null() { 0 } else { bound(target) }]))?;
            }
            FLUSH_MAP => {
                let (target, offset, len, n) = (w!(), w!() as usize, w!() as usize, w!() as usize);
                if n > 0 {
                    let mut p = std::ptr::null_mut();
                    let mut size = 0i32;
                    glGetBufferPointerv(target, 0x88bd, &mut p);
                    decode::glGetBufferParameteriv(target, 0x9120, &raw mut size as usize);
                    if p.is_null() || n != len || offset + n > size.max(0) as usize {
                        return Err(io::Error::other("invalid mapped range"));
                    }
                    // A client can die midway through an upload. Commit only
                    // complete ranges to the live mapping shared by contexts.
                    let data = r.bytes(n)?;
                    std::ptr::copy_nonoverlapping(data.as_ptr(), p.add(offset), n);
                }
                glFlushMappedBufferRange(target, offset as isize, len as isize);
            }
            MAP => {
                let (target, offset, n, access) = (w!(), w!(), w!() as usize, w!());
                assert!(n <= LIMIT);
                // A plain write map may be only partially overwritten.
                // Preserve its untouched bytes across the round trip.
                let access = if access == 2 { 3 } else { access };
                let p = glMapBufferRange(target, offset as isize, n as isize, access);
                out.write_all(bytes(&[if p.is_null() { 0 } else { bound(target) }]))?;
                if !p.is_null() && access & 1 != 0 {
                    out.write_all(std::slice::from_raw_parts(p, n))?
                }
            }
            UNMAP => {
                let target = w!();
                let mut p = std::ptr::null_mut();
                glGetBufferPointerv(target, 0x88bd, &mut p);
                out.write_all(bytes(&[if p.is_null() { 0 } else { bound(target) }]))?;
                if !p.is_null() {
                    let (mut n, mut access) = (0i32, 0i32);
                    decode::glGetBufferParameteriv(target, 0x9120, &raw mut n as usize);
                    decode::glGetBufferParameteriv(target, 0x911f, &raw mut access as usize);
                    if access & 0x12 == 2 {
                        let b = r.bytes(n as usize)?;
                        std::ptr::copy_nonoverlapping(b.as_ptr(), p, b.len());
                    }
                }
                out.write_all(bytes(&[glUnmapBuffer(target) as u32]))?;
            }
            TEX_UPLOAD | TEX_SHARED => {
                let (t, level, x, y, w, h, f, ty, n) = (
                    w!(),
                    w!(),
                    w!(),
                    w!(),
                    w!(),
                    w!(),
                    w!(),
                    w!(),
                    w!() as usize,
                );
                if op == TEX_UPLOAD && n == u32::MAX as usize {
                    let offset = w!() as usize | (w!() as usize) << 32;
                    if integer(0x88ef) == 0 {
                        return Err(io::Error::other("pixel unpack buffer not bound"));
                    }
                    glTexSubImage2D(t, level, x, y, w, h, f, ty, offset as *const u8)
                } else {
                    assert_eq!(integer(0x88ef), 0);
                    assert_eq!(
                        n,
                        upload_span(
                            w,
                            h,
                            f,
                            ty,
                            integer(0xcf2) as usize,
                            integer(0xcf5) as usize,
                            [integer(0xcf3), integer(0xcf4)]
                        )
                    );
                    if op == TEX_SHARED {
                        let at = w!() as usize;
                        let region = uploads
                            .filter(|_| at + n <= shared::LIMIT)
                            .ok_or_else(|| io::Error::other("invalid texture upload range"))?;
                        glTexSubImage2D(t, level, x, y, w, h, f, ty, region.ptr().add(at))
                    } else {
                        let b = r.bytes(n)?;
                        glTexSubImage2D(t, level, x, y, w, h, f, ty, b.as_ptr())
                    }
                }
            }
            _ => return Err(io::Error::other("unknown GPU command")),
        }
    }
    Ok(())
}
