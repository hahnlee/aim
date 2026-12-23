pub const VERSION: u32 = 3;

/// Load ANGLE and resolve the forwarded entry points ([`Init`]).
/// Returns 0, `-ENODEV` when the host has no GPU libraries, or
/// `-EINVAL` when the guest's table is not the host's.
pub const FN_INIT: u32 = 1;
/// Wrap guest memory as a linear Metal texture and import it into ANGLE
/// as an `EGLImage` ([`ImportBuffer`]). Returns 0 or `-EINVAL`.
pub const FN_IMPORT_BUFFER: u32 = 2;
/// Copy the current context's draw surface into an `EGLImage`, top row
/// first ([`Present`]), with a fence for the copy. Returns 0 or
/// `-EINVAL`.
pub const FN_PRESENT: u32 = 3;
/// A native fence (`EGL_ANDROID_native_fence_sync`) for the commands
/// the current context has issued so far, which are flushed ([`Fence`]).
/// Returns the new sync_file's guest fd, or `-EINVAL` without a current
/// context.
pub const FN_FENCE: u32 = 4;
/// Order the current context's subsequent commands after a sync_file
/// without blocking the CPU ([`Wait`]). Returns 0 or `-EINVAL`.
pub const FN_WAIT: u32 = 5;
/// Import a buffer with its borrowed backing fd for a separate renderer.
pub const FN_IMPORT_FD: u32 = 6;
/// Forwarded entry point `i` of the generated table
/// (`tools/gen-gpu-thunks.py`) is function `FN_TABLE_BASE + i`. Its
/// argument block is the callee's register image, 8 bytes per value:
/// the x registers, then the d registers, then the stack words in the
/// Apple arm64 layout. The call returns the callee's x0 unchanged (0 for
/// an entry point the host could not resolve).
pub const FN_TABLE_BASE: u32 = 0x1000;

/// Argument block of [`FN_INIT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Init {
    /// `TABLE_HASH` of the generated table.
    pub table_hash: u64,
    pub table_len: u64,
    /// Guest bitmap of `table_len` bits, one u64 per 64 entries: the
    /// host sets bit `i` when it resolved entry `i`.
    pub resolved: u64,
    pub resolved_words: u64,
}

/// Argument block of [`FN_IMPORT_BUFFER`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ImportBuffer {
    /// The `EGLDisplay`, as the guest's EGL calls pass it.
    pub display: u64,
    /// Page-aligned guest mapping of the whole buffer, pixels at 0.
    pub address: u64,
    /// Length of the mapping, a multiple of the page size.
    pub length: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    /// `PixelFormat` of the buffer.
    pub format: i32,
    /// Out: the `EGLImage`.
    pub image: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ImportFd {
    pub buffer: ImportBuffer,
    pub fd: i32,
    pub reserved: u32,
}

/// Argument block of [`FN_PRESENT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Present {
    /// Destination `EGLImage` (from [`FN_IMPORT_BUFFER`]).
    pub image: u64,
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
    /// Out: a sync_file fd that signals when the copy is done.
    pub fence: i32,
    pub _reserved: u32,
}

/// Argument block of [`FN_FENCE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Fence {
    /// The `EGLDisplay`, as the guest's EGL calls pass it.
    pub display: u64,
}

/// Argument block of [`FN_WAIT`]. The fd is borrowed for this call.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Wait {
    pub display: u64,
    pub fd: i32,
    pub _reserved: u32,
}

const _: () = assert!(core::mem::size_of::<Wait>() == 16);
const _: () = assert!(core::mem::size_of::<Init>() == 32);
const _: () = assert!(core::mem::size_of::<ImportBuffer>() == 48);
const _: () = assert!(core::mem::size_of::<Present>() == 32);
const _: () = assert!(core::mem::size_of::<Fence>() == 8);
