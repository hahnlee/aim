//! Graphics buffers as ANGLE `EGLImage`s (`docs/graphics-buffers.md`).
//!
//! The guest maps the buffer's memfd; the mapping starts on a page, so
//! Metal wraps it without copying (`newBufferWithBytesNoCopy`). A linear
//! texture over that `MTLBuffer` is imported with
//! `EGL_ANGLE_metal_texture_client_buffer`. ANGLE keeps the texture, and the
//! texture keeps the buffer, until the image is destroyed.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_void};
use std::os::fd::BorrowedFd;
use std::sync::Mutex;

use aim_hostcall::gpu::ImportBuffer;

use crate::{EINVAL, resolved};

pub type Id = *mut c_void;
pub type Sel = *const c_void;

aim_hostcall::dylib! {
    static METAL = c"/System/Library/Frameworks/Metal.framework/Metal" {
        pub fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        pub static objc_msgSend: c_void;
        pub fn objc_release(obj: Id);
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }
}

pub fn pool_push() -> *mut c_void {
    // SAFETY: no preconditions.
    unsafe { objc_autoreleasePoolPush() }
}

pub fn pool_pop(pool: *mut c_void) {
    // SAFETY: `pool` came from `pool_push` on this thread.
    unsafe { objc_autoreleasePoolPop(pool) }
}

pub fn sel(name: &CStr) -> Sel {
    // SAFETY: a NUL-terminated selector name.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// `objc_msgSend` cast to the method's C signature.
macro_rules! send {
    ($obj:expr, $sel:expr => $ret:ty $(, $t:ty = $a:expr)*) => {{
        // SAFETY: the selector's method has exactly this signature.
        let f: unsafe extern "C" fn($crate::metal::Id, $crate::metal::Sel $(, $t)*) -> $ret =
            unsafe { std::mem::transmute($crate::metal::objc_msgSend()) };
        unsafe { f($obj, $crate::metal::sel($sel) $(, $a)*) }
    }};
}
pub(crate) use send;

// Metal and EGL constants.
const MTL_STORAGE_MODE_SHARED: usize = 0;
const MTL_TEXTURE_USAGE: usize = 0x01 | 0x04 | 0x10; // shader read, render target, format view
const EGL_NO_CONTEXT: usize = 0;
const EGL_NONE: i32 = 0x3038;
const EGL_DEVICE_EXT: i32 = 0x322c;
const EGL_METAL_DEVICE_ANGLE: i32 = 0x34a6;
const EGL_METAL_TEXTURE_ANGLE: u32 = 0x34a7;
const EGL_TEXTURE_INTERNAL_FORMAT_ANGLE: i32 = 0x345d;
const GL_RGB: i32 = 0x1907;
const GL_SRGB8: i32 = 0x8c41;
const MTL_RGBA8_UNORM_SRGB: usize = 71;

/// `PixelFormat` → (`MTLPixelFormat`, bytes per pixel, GL internal format
/// override).
fn metal_format(format: i32) -> Option<(usize, u32, Option<i32>)> {
    Some(match format {
        0x1 => (70, 4, None),         // RGBA_8888: RGBA8Unorm
        0x2 => (70, 4, Some(GL_RGB)), // RGBX_8888: alpha reads as 1
        0x4 => (40, 2, None),         // RGB_565: B5G6R5Unorm
        0x5 => (80, 4, None),         // BGRA_8888: BGRA8Unorm
        0x16 => (115, 8, None),       // RGBA_FP16: RGBA16Float
        0x2b => (90, 4, None),        // RGBA_1010102: RGB10A2Unorm
        0x38 => (10, 1, None),        // R_8: R8Unorm
        _ => return None,
    })
}

/// The `MTLDevice` behind an ANGLE display.
pub fn device(display: usize) -> Option<Id> {
    let query_display = resolved(c"eglQueryDisplayAttribEXT");
    let query_device = resolved(c"eglQueryDeviceAttribEXT");
    if query_display == 0 || query_device == 0 {
        return None;
    }
    // SAFETY: ANGLE's entry points with their EGL signatures.
    unsafe {
        let query_display: unsafe extern "C" fn(usize, i32, *mut isize) -> u32 =
            std::mem::transmute(query_display);
        let query_device: unsafe extern "C" fn(isize, i32, *mut isize) -> u32 =
            std::mem::transmute(query_device);
        let (mut dev, mut mtl) = (0isize, 0isize);
        if query_display(display, EGL_DEVICE_EXT, &mut dev) == 0
            || query_device(dev, EGL_METAL_DEVICE_ANGLE, &mut mtl) == 0
        {
            return None;
        }
        Some(mtl as Id)
    }
}

// Capture-free Objective-C block, as in aim_sync_file::metal. Metal
// retains the mapping even after the session closes if a blit is pending.
#[repr(C)]
struct Deallocator {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*const Deallocator, Id, usize),
    descriptor: &'static [usize; 2],
}
// SAFETY: immutable global block with no captures.
unsafe impl Sync for Deallocator {}
unsafe extern "C" {
    static _NSConcreteGlobalBlock: [*const c_void; 32];
}
unsafe extern "C" fn unmap(_: *const Deallocator, address: Id, length: usize) {
    // SAFETY: the exact range mapped for this MTLBuffer.
    unsafe { libc::munmap(address, length) };
}
static UNMAP: Deallocator = Deallocator {
    isa: (&raw const _NSConcreteGlobalBlock).cast(),
    flags: 1 << 28,
    reserved: 0,
    invoke: unmap,
    descriptor: &[0, size_of::<Deallocator>()],
};

/// Import a shared gralloc file into the renderer's own address space.
///
/// # Safety
/// The display must be initialized and the backing file must stay sized
/// for the image until Metal releases it.
#[cfg(feature = "gpu-study")]
pub unsafe fn import_fd(a: &mut ImportBuffer, fd: BorrowedFd<'_>) -> i64 {
    a.address = 0;
    import(a, Some(fd))
}

pub fn import_buffer(a: &mut ImportBuffer) -> i64 {
    import(a, None)
}

fn import(a: &mut ImportBuffer, fd: Option<BorrowedFd<'_>>) -> i64 {
    let page = 16384;
    let Some((pixel_format, bpp, internal)) = metal_format(a.format) else {
        return EINVAL;
    };
    let min_len = a.stride_bytes as u64 * a.height as u64;
    if a.address % page != 0
        || a.length % page != 0
        || a.length < min_len
        || a.width == 0
        || a.height == 0
        || (a.stride_bytes as u64) < a.width as u64 * bpp as u64
        || a.stride_bytes % 16 != 0
    {
        return EINVAL;
    }
    let pool = pool_push();
    let display = crate::display::host(a.display as usize);
    let image = (|| {
        let device = device(display)?;
        let length = a.length as usize;
        let (address, deallocator) = if let Some(fd) = fd {
            // SAFETY: a new shared view of the validated file range.
            let addr = aim_binder_host::memfd::map_shared(fd, length, true).ok()?;
            (addr, &raw const UNMAP)
        } else {
            (a.address as Id, std::ptr::null())
        };
        let buffer = send!(device, c"newBufferWithBytesNoCopy:length:options:deallocator:" => Id,
            Id = address, usize = length, usize = MTL_STORAGE_MODE_SHARED,
            *const Deallocator = deallocator);
        if buffer.is_null() {
            if fd.is_some() {
                // SAFETY: no buffer took ownership.
                unsafe { libc::munmap(address, length) };
            }
            return None;
        }
        // SAFETY: a class name.
        let class = unsafe { objc_getClass(c"MTLTextureDescriptor".as_ptr()) };
        let desc = send!(class, c"texture2DDescriptorWithPixelFormat:width:height:mipmapped:" => Id,
            usize = pixel_format, usize = a.width as usize, usize = a.height as usize,
            bool = false);
        send!(desc, c"setStorageMode:" => (), usize = MTL_STORAGE_MODE_SHARED);
        send!(desc, c"setUsage:" => (), usize = MTL_TEXTURE_USAGE);
        let texture = send!(buffer, c"newTextureWithDescriptor:offset:bytesPerRow:" => Id,
            Id = desc, usize = 0, usize = a.stride_bytes as usize);
        // SAFETY: we own `buffer` (a `new...` result); the texture keeps it.
        unsafe { objc_release(buffer) };
        if texture.is_null() {
            return None;
        }
        let image = create(display, texture, internal);
        if matches!(a.format, 1 | 2)
            && let Some(id) = image
        {
            // Keep the newTexture reference until the image is destroyed.
            IMPORTS
                .lock()
                .unwrap()
                .insert((display, id), Texture(texture as usize, a.format));
        } else {
            // SAFETY: release our reference. A successful import retains its own.
            unsafe { objc_release(texture) };
        }
        image
    })();
    pool_pop(pool);
    match image {
        Some(image) => {
            a.image = image as u64;
            0
        }
        None => EINVAL,
    }
}

// A window buffer's format describes its bytes, not its encoding. Only
// presentation to an sRGB surface needs an sRGB view of those same bytes.
struct Texture(usize, i32);

impl Drop for Texture {
    fn drop(&mut self) {
        // SAFETY: the retained newTexture reference.
        unsafe { objc_release(self.0 as Id) };
    }
}

static IMPORTS: Mutex<BTreeMap<(usize, usize), Texture>> = Mutex::new(BTreeMap::new());

pub fn image_destroyed(display: usize, image: usize) {
    IMPORTS.lock().unwrap().remove(&(display, image));
}

pub fn display_terminated(display: usize) {
    IMPORTS.lock().unwrap().retain(|&(d, _), _| d != display);
}

fn create(display: usize, texture: Id, internal: Option<i32>) -> Option<usize> {
    let attribs = match internal {
        Some(f) => [EGL_TEXTURE_INTERNAL_FORMAT_ANGLE, f, EGL_NONE],
        None => [EGL_NONE; 3],
    };
    // SAFETY: ANGLE's eglCreateImageKHR with a live Metal texture.
    unsafe {
        let f: unsafe extern "C" fn(usize, usize, u32, Id, *const i32) -> usize =
            crate::present::entry(c"eglCreateImageKHR")?;
        let image = f(
            display,
            EGL_NO_CONTEXT,
            EGL_METAL_TEXTURE_ANGLE,
            texture,
            attribs.as_ptr(),
        );
        (image != 0).then_some(image)
    }
}

pub fn srgb_view(display: usize, image: usize) -> Option<usize> {
    let _pool = crate::egl_pool();
    let imports = IMPORTS.lock().unwrap();
    let &Texture(texture, format) = imports.get(&(display, image))?;
    let view =
        send!(texture as Id, c"newTextureViewWithPixelFormat:" => Id, usize = MTL_RGBA8_UNORM_SRGB);
    drop(imports);
    if view.is_null() {
        return None;
    }
    let id = create(display, view, (format == 2).then_some(GL_SRGB8));
    // SAFETY: the new view has its own reference once imported.
    unsafe { objc_release(view) };
    id
}
