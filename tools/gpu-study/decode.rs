// Decode only the argument layout declared for this table index. Session
// locks must be released before entering ANGLE, especially for fence waits.
#![allow(unused_parens)]
use super::*;

#[derive(Default)]
struct Request {
    buffers: Vec<Vec<u64>>,
    outputs: Vec<(usize, usize)>,
}

impl Request {
    fn allocate(&mut self, n: usize) -> &mut [u8] {
        assert!(n <= LIMIT);
        self.buffers.push(vec![0; n.div_ceil(8).max(1)]);
        let words = self.buffers.last_mut().unwrap();
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast(), n) }
    }
    fn indices(
        &mut self,
        r: &mut Input,
        counts: usize,
        ty: u32,
        draws: usize,
        bound: bool,
    ) -> io::Result<usize> {
        // The table and its backing data stay live through the ANGLE call.
        let offsets = self.allocate(draws * 8);
        if bound {
            r.0.read_exact(offsets)?;
            return Ok(offsets.as_ptr() as usize);
        }
        let table = offsets.as_mut_ptr().cast::<usize>();
        // The registry decodes exactly one GLsizei per draw before this field.
        let counts = unsafe { std::slice::from_raw_parts(counts as *const i32, draws) };
        let bytes = |n: &i32| (*n).max(0) as usize * index_width(ty);
        let len = counts.iter().map(bytes).sum::<usize>();
        if len > LIMIT {
            return Err(io::Error::other(
                "multi-draw index data exceeds transfer size",
            ));
        }
        let mut data = self.allocate(len);
        r.0.read_exact(data)?;
        for (i, n) in counts.iter().enumerate() {
            unsafe { table.add(i).write(data.as_ptr() as usize) };
            data = &mut data[bytes(n)..];
        }
        Ok(table as usize)
    }
    fn string(&mut self, r: &mut Input, size: i64) -> io::Result<usize> {
        let n = r.word()? as usize;
        if size >= 0 && size as usize != n {
            return Err(io::Error::other("invalid string length"));
        }
        let data = self.allocate(n + 1);
        r.0.read_exact(&mut data[..n])?;
        Ok(data.as_ptr() as usize)
    }

    fn buffer(
        &mut self,
        session: &Mutex<Session>,
        r: &mut Input,
        present: usize,
        kind: Payload,
        size: i64,
    ) -> io::Result<usize> {
        if present == 0 {
            return Ok(0);
        }
        let n = size.max(0) as usize;
        match kind {
            Payload::input => {
                let data = self.allocate(n);
                r.0.read_exact(data)?;
                Ok(data.as_ptr() as usize)
            }
            Payload::output => {
                self.outputs.push((self.buffers.len(), n));
                Ok(self.allocate(n).as_mut_ptr() as usize)
            }
            Payload::string => self.string(r, size),
            Payload::strings => {
                let array = self.allocate(n * 8).as_mut_ptr().cast::<usize>();
                for i in 0..n {
                    unsafe { array.add(i).write(self.string(r, -1)?) };
                }
                Ok(array as usize)
            }
            Payload::attrs => {
                let values = self.allocate(4096 * n);
                let mut event = false;
                for (i, item) in values.chunks_mut(n).enumerate() {
                    r.0.read_exact(item)?;
                    if event {
                        let id = u32::from_le_bytes(item[..4].try_into().unwrap());
                        let handle = session.lock().unwrap().events.get(id);
                        if n != 8 {
                            return Err(io::Error::other("Metal events require EGLAttrib"));
                        }
                        item.copy_from_slice(&handle.to_le_bytes());
                    }
                    event = i % 2 == 0 && item[..4] == 0x34d9u32.to_le_bytes();
                    if i % 2 == 0 && item[..4] == 0x3038i32.to_le_bytes() {
                        return Ok(values.as_mut_ptr() as usize);
                    }
                }
                Err(io::Error::other("unterminated attribute list"))
            }
        }
    }
    fn reply(self, out: &mut UnixStream, value: u64, result: bool) -> io::Result<()> {
        if result || !self.outputs.is_empty() {
            out.write_all(&value.to_le_bytes())?;
            for (index, n) in self.outputs {
                out.write_all(unsafe {
                    std::slice::from_raw_parts(self.buffers[index].as_ptr().cast(), n)
                })?;
            }
        }
        Ok(())
    }
}

fn argument<T: Scalar>(r: &mut Input) -> io::Result<T> {
    let mut bytes = [0; 8];
    r.0.read_exact(&mut bytes)?;
    Ok(T::from_bits64(u64::from_le_bytes(bytes)))
}
macro_rules! lookup {
    ($s:ident, glsync, $id:ident) => {
        $id as u32 as usize
    };
    ($s:ident, texture, $id:ident, $target:ident) => {
        // Only GL texture and renderbuffer names are integers. Native
        // client buffers belong to the renderer session.
        match $target {
            0x30b1..=0x30b9 => $id as u32 as usize,
            _ => $s.lock().unwrap().buffers.get($id as u32),
        }
    };
    ($s:ident, display, $id:ident) => {
        if $id == 1 { $s.lock().unwrap().d } else { 0 }
    };
    ($s:ident, $kind:ident, $id:ident) => {
        $s.lock().unwrap().$kind.get($id as u32)
    };
}
macro_rules! result {
    ($s:ident, surfaces, $v:ident) => {
        $s.lock().unwrap().surfaces.id($v) as u64
    };
    ($s:ident, devices, $v:ident) => {
        $s.lock().unwrap().devices.id($v) as u64
    };
    ($s:ident, buffers, $v:ident) => {
        $s.lock().unwrap().buffers.id($v) as u64
    };
    ($s:ident, images, $v:ident) => {
        $s.lock().unwrap().images.id($v) as u64
    };
    ($s:ident, syncs, $v:ident) => {
        $s.lock().unwrap().syncs.id($v) as u64
    };
    ($s:ident, streams, $v:ident) => {
        $s.lock().unwrap().streams.id($v) as u64
    };
    ($s:ident, $ty:ident, $v:ident) => {
        $v.bits()
    };
}
macro_rules! payload {
    ($msg:ident, $s:ident, $r:ident, $out:ident, $p:ident, multi, $args:expr) => {{
        let (counts, ty, draws) = $args;
        if $p == 0 || counts == 0 {
            0
        } else {
            let bound = integer(0x8895) != 0;
            $out.write_all(&(bound as u32).to_le_bytes())?;
            $msg.indices($r, counts as usize, ty as u32, draws.max(0) as usize, bound)?
        }
    }};
    ($msg:ident, $s:ident, $r:ident, $out:ident, $p:ident, transfer, $len:expr) => {{
        if $p == 0 {
            0
        } else {
            let n: i64 = $len;
            $out.write_all(&n.to_le_bytes())?;
            if n == i64::MIN {
                argument::<usize>($r)?
            } else {
                let kind = if n < 0 {
                    Payload::output
                } else {
                    Payload::input
                };
                $msg.buffer($s, $r, 1, kind, n.abs())?
            }
        }
    }};
    ($msg:ident, $s:ident, $r:ident, $out:ident, $p:ident, $kind:ident, $len:expr) => {
        $msg.buffer($s, $r, $p, Payload::$kind, $len)?
    };
}
macro_rules! registry {
    ($($id:literal $name:ident($($a:ident:$ty:ident),*) -> $ret:ident
       [$($h:ident:$table:ident $(($target:ident))?),*] [$($p:ident:$kind:ident($len:expr)),*] $($prepare:ident($($arg:expr),*))?;)*) => {
        unsafe extern "C" { $(pub(super) fn $name($($a:$ty),*) -> $ret;)* }
        #[allow(unused_mut)]
        pub(super) fn execute(r: &mut Input, out: &mut UnixStream, session: &Mutex<Session>) -> io::Result<()> {
            let mut msg = Request::default();
            match r.word()? {
                $($id => {
                    $(let $a = argument::<$ty>(r)?;)*
                    $(let $h = lookup!(session, $table, $h $(, $target)?);)*
                    $(let $p = payload!(msg,session,r,out,$p,$kind,$len);)*
                    let value = unsafe { $name($($a),*) };
                    msg.reply(out, result!(session, $ret, value), size_of::<$ret>() != 0)
                },)*
                _ => Err(io::Error::other("unknown renderer table index")),
            }
        }
    }
}
include!("registry.rs");

use render::integer;

fn indirect_offset() -> i64 {
    if integer(0x8f43) != 0 { i64::MIN } else { 0 }
}

fn index_span(count: i64, ty: i64) -> i64 {
    if integer(0x8895) != 0 {
        return i64::MIN;
    }
    count.max(0) * index_width(ty as u32) as i64
}

fn compressed(size: i64) -> i64 {
    if integer(0x88ef) != 0 {
        i64::MIN
    } else {
        size.max(0)
    }
}

fn unpack(w: i64, h: i64, depth: i64, f: i64, ty: i64, cap: i64) -> i64 {
    if integer(0x88ef) != 0 {
        return i64::MIN;
    }
    let n = span(w, h, depth, f, ty, false);
    if cap < 0 { n } else { n.min(cap) }
}

fn pack(w: i64, h: i64, f: i64, ty: i64, cap: i64) -> i64 {
    if integer(0x88ed) != 0 {
        return i64::MIN;
    }
    -span(w, h, -1, f, ty, true).min(cap.max(0))
}

fn span(w: i64, h: i64, depth: i64, f: i64, ty: i64, pack: bool) -> i64 {
    if w <= 0 || h <= 0 || depth == 0 {
        return 0;
    }
    let bpp = pixel_bytes(f, ty);
    let base = if pack { 0x0d00 } else { 0x0cf0 };
    let state = |k| integer(k) as i64;
    let row = state(base + 2);
    let row = if row == 0 { w } else { row };
    let align = state(base + 5).max(1);
    let stride = ((row * bpp + align - 1) / align) * align;
    let mut rows = state(base + 3) + h - 1;
    if depth > 0 {
        let height = state(0x806e);
        let height = if height == 0 { h } else { height };
        rows = rows.saturating_add((state(0x806d) + depth - 1).saturating_mul(height));
    }
    rows.saturating_mul(stride)
        .saturating_add((state(base + 4) + w) * bpp)
}

fn tex_param(target: i64, level: i64, key: u32) -> i64 {
    let mut value = 0i32;
    unsafe { glGetTexLevelParameterivANGLE(target as _, level as _, key, &raw mut value as usize) };
    value.max(0) as i64
}
fn texture_span(target: i64, level: i64, f: i64, ty: i64) -> i64 {
    if integer(0x88ed) != 0 {
        return i64::MIN;
    }
    let (w, h, d) = (
        tex_param(target, level, 0x1000),
        tex_param(target, level, 0x1001),
        tex_param(target, level, 0x8071),
    );
    let height = if matches!(target, 0x806f | 0x8c1a) {
        h * d
    } else {
        h
    };
    -span(w, height, -1, f, ty, true)
}
fn compressed_span(target: i64, level: i64) -> io::Result<i64> {
    if integer(0x88ed) != 0 {
        return Ok(i64::MIN);
    }
    let (w, h, d) = (
        tex_param(target, level, 0x1000),
        tex_param(target, level, 0x1001),
        tex_param(target, level, 0x8071),
    );
    let format = tex_param(target, level, 0x1003);
    let (bw, bh, bytes) = match format {
        0x93b0..=0x93bd | 0x93d0..=0x93dd => {
            let (x, y) = [
                (4, 4),
                (5, 4),
                (5, 5),
                (6, 5),
                (6, 6),
                (8, 5),
                (8, 6),
                (8, 8),
                (10, 5),
                (10, 6),
                (10, 8),
                (10, 10),
                (12, 10),
                (12, 12),
            ][(format & 15) as usize];
            (x, y, 16)
        }
        0x8d64
        | 0x83f0
        | 0x83f1
        | 0x8c4c
        | 0x8c4d
        | 0x8dbb
        | 0x8dbc
        | 0x9270
        | 0x9271
        | 0x9274..=0x9277 => (4, 4, 8),
        0x83f2
        | 0x83f3
        | 0x8c4e
        | 0x8c4f
        | 0x8dbd
        | 0x8dbe
        | 0x8e8c..=0x8e8f
        | 0x9272
        | 0x9273
        | 0x9278
        | 0x9279 => (4, 4, 16),
        _ if tex_param(target, level, 0x86a1) == 0 => return Ok(0),
        _ => {
            return Err(io::Error::other(format!(
                "unknown compressed format {format:#x}"
            )));
        }
    };
    Ok(-((w + bw - 1) / bw) * ((h + bh - 1) / bh) * d.max(1) * bytes)
}
fn renderbuffer_span(target: i64, f: i64, ty: i64) -> i64 {
    if integer(0x88ed) != 0 {
        return i64::MIN;
    }
    let param = |key| {
        let mut v = 0i32;
        unsafe { glGetRenderbufferParameteriv(target as _, key, &raw mut v as usize) };
        v as i64
    };
    -span(param(0x8d42), param(0x8d43), -1, f, ty, true)
}
