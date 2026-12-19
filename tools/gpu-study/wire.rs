// One byte per opcode followed by little-endian 32-bit words and any
// counted payload. Attribute lists include EGL_NONE. Query replies are
// ordered, so a blocking query also drains all earlier batched commands.
#![allow(dead_code)]
pub const DISPLAY: u8 = 1;
pub const INITIALIZE: u8 = 2;
pub const CHOOSE_CONFIG: u8 = 3;
pub const CREATE_CONTEXT: u8 = 4;
pub const CREATE_PBUFFER: u8 = 5;
pub const MAKE_CURRENT: u8 = 6;
pub const QUERY_STRING: u8 = 7;
pub const GL_STRING: u8 = 8;
pub const EGL_ERROR: u8 = 9;
pub const GL_ERROR: u8 = 10;
pub const CREATE_PROGRAM: u8 = 11;
pub const CREATE_SHADER: u8 = 12;
pub const SHADER_SOURCE: u8 = 13;
pub const BIND_ATTRIB: u8 = 14;
pub const SHADER_IV: u8 = 15;
pub const PROGRAM_IV: u8 = 16;
pub const COMPILE: u8 = 17;
pub const ATTACH: u8 = 18;
pub const LINK: u8 = 19;
pub const VIEWPORT: u8 = 20;
pub const USE_PROGRAM: u8 = 21;
pub const CLEAR: u8 = 22;
pub const ENABLE_ARRAY: u8 = 23;
pub const CLEAR_COLOR: u8 = 24;
pub const DRAW: u8 = 25;
pub const READ_PIXELS: u8 = 26;
pub const CONFIG_ATTRIB: u8 = 27;
pub const CURRENT_DISPLAY: u8 = 28;
pub const CURRENT_SURFACE: u8 = 30;
pub const FINISH: u8 = 31;
pub const SHARED: u8 = 32;
pub const DESTROY_SURFACE: u8 = 33;
pub const DESTROY_CONTEXT: u8 = 34;
pub const FLUSH: u8 = 35;
pub const FENCE_SYNC: u8 = 36;
pub const CLIENT_WAIT_SYNC: u8 = 37;
pub const WAIT_SYNC: u8 = 38;
pub const IS_SYNC: u8 = 39;
pub const DELETE_SYNC: u8 = 40;
pub const GET_SYNC: u8 = 41;
pub const IMPORT_BUFFER: u8 = 42;
pub const PRESENT: u8 = 43;
pub const NATIVE_FENCE: u8 = 44;
pub const NATIVE_WAIT: u8 = 45;
pub const DESTROY_IMAGE: u8 = 46;
pub const BIND_FRAMEBUFFER: u8 = 47;
pub const ENABLE: u8 = 48;
pub const DISABLE: u8 = 49;
pub const SCISSOR: u8 = 50;
pub const SESSION: u8 = 51;
pub const RELEASE_THREAD: u8 = 52;
pub const COMMAND: u8 = 53;
pub const CONFIGS: u8 = 54;
pub const QUERY_CONTEXT: u8 = 55;
pub const QUERY_SURFACE: u8 = 56;
pub const SURFACE_ATTRIB: u8 = 57;
pub const IMAGE_TEXTURE: u8 = 58;
pub const OBJECTS: u8 = 59;
pub const DELETE: u8 = 60;
pub const GET_STATE: u8 = 61;
pub const PRECISION: u8 = 62;
pub const INTERNAL_FORMAT: u8 = 63;
pub const ATTACHED: u8 = 64;
pub const PROGRAM_BINARY: u8 = 65;
pub const LOAD_BINARY: u8 = 66;
pub const NAME: u8 = 67;
pub const LABEL: u8 = 68;
pub const UNIFORM: u8 = 69;
pub const BUFFER_DATA: u8 = 70;
pub const BUFFER_SUB: u8 = 71;
pub const MAP: u8 = 72;
pub const UNMAP: u8 = 73;
pub const ATTRIBUTE: u8 = 74;
pub const DRAW_BUFFER: u8 = 75;
pub const TEX_UPLOAD: u8 = 76;
pub const STATUS: u8 = 77;
pub const IS_TEXTURE: u8 = 78;
pub const STRING_I: u8 = 79;
pub const BIND_BUFFER: u8 = 80;
pub const PIXEL_STORE: u8 = 81;
pub const BIND_API: u8 = 82;
pub const QUERY_API: u8 = 83;
// GLsizei is signed, including the byte capacity of robust readbacks.
// The fixed shared pixel mapping is only a fast path for smaller frames.
pub const LIMIT: usize = i32::MAX as usize;

pub fn index_width(ty: u32) -> usize {
    match ty {
        0x1401 => 1,
        0x1403 => 2,
        0x1405 => 4,
        _ => 0,
    }
}
macro_rules! commands {
    ($($name:ident($($a:ident: $t:ty),*) $(requires $binding:literal)?;)*) => {
        #[allow(non_camel_case_types)]
        #[repr(u32)]
        pub enum Command { $($name,)* }
    }
}
include!("calls.rs");

pub trait Word: Sized {
    fn encode(self) -> u32;
    fn decode(word: u32) -> Self;
}
macro_rules! integer {
    ($($t:ty),*) => {$(impl Word for $t {
        fn encode(self)->u32 { self as u32 }
        fn decode(word:u32)->Self { word as Self }
    })*}
}
integer!(u32, i32, u8);
impl Word for usize {
    fn encode(self) -> u32 {
        self.try_into().unwrap()
    }
    fn decode(word: u32) -> Self {
        word as usize
    }
}
impl Word for f32 {
    fn encode(self) -> u32 {
        self.to_bits()
    }
    fn decode(word: u32) -> Self {
        Self::from_bits(word)
    }
}

pub fn upload_size(w: u32, h: u32, format: u32, ty: u32, row: usize, align: usize) -> usize {
    if w == 0 || h == 0 {
        return 0;
    }
    let bpp = pixel_bytes(format as i64, ty as i64) as usize;
    let row = if row == 0 { w as usize } else { row };
    let align = if align == 0 { 4 } else { align };
    assert!(
        matches!(align, 1 | 2 | 4 | 8) && row <= LIMIT && w <= LIMIT as u32 && h <= LIMIT as u32
    );
    let n = (row * bpp)
        .next_multiple_of(align)
        .saturating_mul(h as usize - 1)
        .saturating_add(w as usize * bpp);
    assert!(n <= LIMIT);
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pixel_local_clear_values_have_four_components() {
        for key in 0x96e7..=0x96eb {
            assert_eq!(components(key), 1);
        }
        for key in 0x96ec..=0x96ee {
            assert_eq!(components(key), 4);
        }
    }

    #[test]
    fn upload_does_not_read_padding_after_the_last_row() {
        assert_eq!(upload_size(3, 2, 0x1907, 0x1401, 0, 4), 12 + 9);
        assert_eq!(upload_size(2, 3, 0x1908, 0x1401, 5, 8), 48 + 8);
        assert_eq!(upload_size(0, 3, 0x1908, 0x1401, 5, 8), 0);
        assert_eq!(upload_size(4, 1, 0x1907, 0x8363, 0, 4), 8);
    }
}

pub const REGISTRY: u8 = 84;

pub fn clear_bytes(buffer: i64) -> i64 {
    if buffer == 0x1800 { 16 } else { 4 }
}

pub fn components(key: i64) -> i64 {
    match key {
        0x1004
        | 0x2201
        | 0x2501
        | 0x2502
        | 0x1200..=0x1203
        | 0x1600
        | 0x1602
        | 0x0b66
        | 0x0b53
        | 0x8626
        | 0x8b9d
        | 0x0ba2
        | 0x0c10
        | 0x96ec..=0x96ee
        | 0x0c23 => 4,
        0x1204 | 0x8129 => 3,
        0x0b70 => 2,
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq)]
#[allow(non_camel_case_types)]
pub enum Payload {
    input,
    output,
    string,
    strings,
    attrs,
}

pub trait Scalar {
    fn bits(self) -> u64;
    fn from_bits64(v: u64) -> Self;
}
macro_rules! scalar {
    ($($ty:ty),*) => {$(impl Scalar for $ty {
        fn bits(self) -> u64 { self as u64 }
        fn from_bits64(v: u64) -> Self { v as Self }
    })*}
}
scalar!(u8, i8, i16, u16, i32, u32, i64, u64, isize, usize);
impl Scalar for f32 {
    fn bits(self) -> u64 {
        self.to_bits() as u64
    }
    fn from_bits64(v: u64) -> Self {
        Self::from_bits(v as u32)
    }
}
impl Scalar for () {
    fn bits(self) -> u64 {
        0
    }
    fn from_bits64(_: u64) -> Self {}
}
#[allow(non_camel_case_types)]
pub type unit = ();
#[allow(non_camel_case_types)]
pub type syncs = usize;
#[allow(non_camel_case_types)]
pub type streams = usize;
pub const MAPPED_ID: u8 = 85;
pub const FLUSH_MAP: u8 = 86;

pub fn pixel_bytes(format: i64, ty: i64) -> i64 {
    let channels = match format {
        0x1901..=0x1906 | 0x1909 | 0x8d94..=0x8d96 => 1,
        0x8227 | 0x8228 | 0x190a | 0x84f9 => 2,
        0x1907 | 0x80e0 | 0x8d98 | 0x8c40 => 3,
        0x1908 | 0x80e1 | 0x8d99 | 0x8c42 => 4,
        _ => 0,
    };
    match ty {
        0x1400 | 0x1401 => channels,
        0x1402 | 0x1403 | 0x140b | 0x8d61 => 2 * channels,
        0x1404..=0x1406 | 0x140c => 4 * channels,
        0x8363..=0x8366 | 0x8033 | 0x8034 => 2,
        0x8367 | 0x8368 | 0x8035 | 0x8036 | 0x84fa | 0x8c3b | 0x8c3e => 4,
        0x8dad => 8,
        _ => 0,
    }
}

pub fn perf_bytes(key: i64) -> i64 {
    if key == 0x8bc1 { 16 } else { 4 }
}
#[allow(non_camel_case_types)]
pub type images = usize;

pub fn upload_span(
    w: u32,
    h: u32,
    f: u32,
    ty: u32,
    row: usize,
    align: usize,
    skips: [u32; 2],
) -> usize {
    if w == 0 || h == 0 {
        return 0;
    }
    let stride = if row == 0 { w as usize } else { row };
    let len = upload_size(w, h.checked_add(skips[0]).unwrap(), f, ty, stride, align)
        + skips[1] as usize * pixel_bytes(f as i64, ty as i64) as usize;
    assert!(len <= LIMIT);
    len
}
pub const TERMINATE: u8 = 87;
pub const EGL_STRING_I: u8 = 88;
pub const PROGRAM_CACHE: u8 = 89;
pub const VAO: u8 = 90;
pub const ARRAY_STATE: u8 = 91;
pub const ARRAY_SOURCE: u8 = 92;
pub const EGL_ATTRIBUTE: u8 = 93;
pub const DEVICE_STRING: u8 = 94;
pub const IMPORT_FD: u8 = 95;
pub const VALIDATION: u8 = 96;
pub const LABEL_OBJECT: u8 = 97;
pub const COPY_EVENT: u8 = 98;
pub const WORKER_READY: u8 = 99;
pub const UPLOAD_REGION: u8 = 100;
pub const TEX_SHARED: u8 = 101;
pub const UPLOAD_DRAIN: u8 = 102;
#[allow(non_camel_case_types)]
pub type devices = usize;
#[allow(non_camel_case_types)]
pub type surfaces = usize;
#[allow(non_camel_case_types)]
pub type buffers = usize;
