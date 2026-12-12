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
