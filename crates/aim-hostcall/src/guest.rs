use super::*;

/// A negative Linux errno from a host call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub i32);

/// Raw host call.
///
/// # Safety
/// `args` must point to `len` bytes laid out as `module`'s function
/// `func` expects.
#[inline]
pub unsafe fn call(module: u32, func: u32, args: *mut u8, len: usize) -> i64 {
    let ret: i64;
    // SAFETY: the host-call syscall, with AAPCS64 call clobbers.
    unsafe {
        core::arch::asm!(
            "svc #0",
            in("x8") SYSCALL_NR,
            inlateout("x0") module as u64 => ret,
            in("x1") func as u64,
            in("x2") args,
            in("x3") len,
            clobber_abi("C"),
        );
    }
    ret
}

fn check(ret: i64) -> Result<i64, Errno> {
    if ret < 0 {
        Err(Errno(-ret as i32))
    } else {
        Ok(ret)
    }
}

fn call_with<T>(module: u32, func: u32, args: &mut T) -> Result<i64, Errno> {
    // SAFETY: T is the argument block the function documents.
    check(unsafe {
        call(
            module,
            func,
            (args as *mut T).cast(),
            core::mem::size_of::<T>(),
        )
    })
}

/// Version of `module`; `Err(Errno(ENOSYS))` when the module (or the
/// host-call layer) is absent.
pub fn version(module: u32) -> Result<u32, Errno> {
    // SAFETY: FN_VERSION takes no argument block.
    check(unsafe { call(module, FN_VERSION, core::ptr::null_mut(), 0) }).map(|v| v as u32)
}

/// The host's battery.
pub fn battery() -> Result<health::Battery, Errno> {
    let mut b = health::Battery::default();
    call_with(module::HEALTH, health::FN_BATTERY, &mut b)?;
    Ok(b)
}

/// The attached power adapter's charging limits (health version 2).
pub fn charging_limits() -> Result<health::ChargingLimits, Errno> {
    let mut limits = health::ChargingLimits::default();
    call_with(module::HEALTH, health::FN_CHARGING_LIMITS, &mut limits)?;
    Ok(limits)
}

/// Open the Bluetooth controller; returns its wake fd.
pub fn bluetooth_open() -> Result<i32, Errno> {
    // SAFETY: FN_OPEN takes no argument block.
    check(unsafe {
        call(
            module::BLUETOOTH,
            bluetooth::FN_OPEN,
            core::ptr::null_mut(),
            0,
        )
    })
    .map(|fd| fd as i32)
}

/// Send a host-to-controller packet of `kind`.
pub fn bluetooth_send(kind: u32, data: &[u8]) -> Result<(), Errno> {
    let mut p = bluetooth::Packet {
        kind,
        len: data.len() as u32,
        data: data.as_ptr() as u64,
        capacity: data.len() as u64,
    };
    call_with(module::BLUETOOTH, bluetooth::FN_SEND, &mut p).map(drop)
}

/// Take the next controller-to-host packet into `buf`: its kind and
/// length, or `Err(Errno(EAGAIN))` when none is queued.
pub fn bluetooth_recv(buf: &mut [u8]) -> Result<(u32, usize), Errno> {
    let mut p = bluetooth::Packet {
        data: buf.as_mut_ptr() as u64,
        capacity: buf.len() as u64,
        ..Default::default()
    };
    call_with(module::BLUETOOTH, bluetooth::FN_RECV, &mut p)?;
    Ok((p.kind, p.len as usize))
}

/// Close the Bluetooth controller.
pub fn bluetooth_close() -> Result<(), Errno> {
    // SAFETY: FN_CLOSE takes no argument block.
    check(unsafe {
        call(
            module::BLUETOOTH,
            bluetooth::FN_CLOSE,
            core::ptr::null_mut(),
            0,
        )
    })
    .map(drop)
}

/// Load the host GPU libraries and resolve the forwarded entry points.
pub fn gpu_init(args: &mut gpu::Init) -> Result<(), Errno> {
    call_with(module::GPU, gpu::FN_INIT, args).map(drop)
}

/// Import a mapped graphics buffer into ANGLE as an `EGLImage`.
pub fn gpu_import_buffer(args: &mut gpu::ImportBuffer) -> Result<(), Errno> {
    call_with(module::GPU, gpu::FN_IMPORT_BUFFER, args).map(drop)
}

/// Import the same memory in a renderer process.
pub fn gpu_import_fd(args: &mut gpu::ImportFd) -> Result<(), Errno> {
    call_with(module::GPU, gpu::FN_IMPORT_FD, args).map(drop)
}

/// Copy the current draw surface into an imported buffer.
pub fn gpu_present(args: &mut gpu::Present) -> Result<(), Errno> {
    call_with(module::GPU, gpu::FN_PRESENT, args).map(drop)
}

/// A native fence for the current context's commands; returns its fd.
pub fn gpu_fence(args: &mut gpu::Fence) -> Result<i32, Errno> {
    call_with(module::GPU, gpu::FN_FENCE, args).map(|fd| fd as i32)
}

/// Order subsequent GPU commands after a borrowed sync_file.
pub fn gpu_wait(args: &mut gpu::Wait) -> Result<(), Errno> {
    call_with(module::GPU, gpu::FN_WAIT, args).map(drop)
}

/// Connect to the display server; returns the event fd.
pub fn display_connect(args: &mut display::Connect) -> Result<i32, Errno> {
    call_with(module::DISPLAY, display::FN_CONNECT, args).map(|fd| fd as i32)
}

/// Give the display server a graphics buffer.
pub fn display_import(args: &mut display::Import) -> Result<(), Errno> {
    call_with(module::DISPLAY, display::FN_IMPORT, args).map(drop)
}

/// Show an imported buffer.
pub fn display_present(args: &mut display::Present) -> Result<(), Errno> {
    call_with(module::DISPLAY, display::FN_PRESENT, args).map(drop)
}

/// Forget an imported buffer.
pub fn display_release(id: u64) -> Result<(), Errno> {
    call_with(
        module::DISPLAY,
        display::FN_RELEASE,
        &mut display::Buffer { id },
    )
    .map(drop)
}

/// Set the display's hardware cursor.
pub fn display_cursor(args: &mut display::Cursor) -> Result<(), Errno> {
    call_with(module::DISPLAY, display::FN_CURSOR, args).map(drop)
}

/// Show a frame of layers.
pub fn display_layers(args: &mut display::Layers) -> Result<(), Errno> {
    call_with(module::DISPLAY, display::FN_LAYERS, args).map(drop)
}

/// Start or stop vsync events.
pub fn display_set_vsync(enabled: bool) -> Result<(), Errno> {
    let mut args = display::SetVsync {
        enabled: enabled as u32,
    };
    call_with(module::DISPLAY, display::FN_SET_VSYNC, &mut args).map(drop)
}

/// Connect to the display server as the task bridge; returns the
/// record fd.
pub fn display_windows(args: &mut display::Windows) -> Result<i32, Errno> {
    call_with(module::DISPLAY, display::FN_WINDOWS, args).map(|fd| fd as i32)
}

/// The host's ambient light and lid angle.
pub fn sensors() -> Result<sensors::Readings, Errno> {
    let mut r = sensors::Readings::default();
    call_with(module::SENSORS, sensors::FN_READ, &mut r)?;
    Ok(r)
}

/// Start (`true`) or stop host location updates.
pub fn location_updates(on: bool) -> Result<(), Errno> {
    let func = if on {
        location::FN_START
    } else {
        location::FN_STOP
    };
    // SAFETY: FN_START and FN_STOP take no argument block.
    check(unsafe { call(module::LOCATION, func, core::ptr::null_mut(), 0) }).map(drop)
}

/// The latest host location.
pub fn location() -> Result<location::Fix, Errno> {
    let mut f = location::Fix::default();
    call_with(module::LOCATION, location::FN_READ, &mut f)?;
    Ok(f)
}

/// The host's default audio devices.
pub fn audio_devices() -> Result<audio::Devices, Errno> {
    let mut d = audio::Devices::default();
    call_with(module::AUDIO, audio::FN_DEVICES, &mut d)?;
    Ok(d)
}

/// Open an audio stream on a ring; returns its handle.
pub fn audio_open(args: &mut audio::Open) -> Result<u64, Errno> {
    call_with(module::AUDIO, audio::FN_OPEN, args)?;
    Ok(args.stream)
}

/// [`audio::FN_START`], [`audio::FN_STOP`] or [`audio::FN_CLOSE`] on a
/// stream.
pub fn audio_stream(func: u32, stream: u64) -> Result<(), Errno> {
    call_with(module::AUDIO, func, &mut audio::Stream { stream }).map(drop)
}

/// The host's cameras and the camera permission.
pub fn camera_devices() -> Result<camera::Devices, Errno> {
    let mut d = camera::Devices::default();
    call_with(module::CAMERA, camera::FN_DEVICES, &mut d)?;
    Ok(d)
}

/// Start a camera session.
pub fn camera_open(args: &mut camera::Open) -> Result<u64, Errno> {
    call_with(module::CAMERA, camera::FN_OPEN, args)?;
    Ok(args.session)
}

/// Wait for the next frame and write it into `args.outputs`.
pub fn camera_frame(args: &mut camera::Frame) -> Result<(), Errno> {
    call_with(module::CAMERA, camera::FN_FRAME, args).map(drop)
}

/// Stop a camera session.
pub fn camera_close(session: u64) -> Result<(), Errno> {
    call_with(
        module::CAMERA,
        camera::FN_CLOSE,
        &mut camera::Session { session },
    )
    .map(drop)
}

/// The Mac's memory pressure and free memory.
pub fn memory_read() -> Result<memory::Memory, Errno> {
    let mut m = memory::Memory::default();
    call_with(module::MEMORY, memory::FN_READ, &mut m)?;
    Ok(m)
}

/// A pipe that gets a byte each time the Mac's pressure level changes.
pub fn memory_watch() -> Result<i32, Errno> {
    // SAFETY: FN_WATCH takes no argument block.
    check(unsafe { call(module::MEMORY, memory::FN_WATCH, core::ptr::null_mut(), 0) })
        .map(|fd| fd as i32)
}

/// Call forwarded entry point `id` with its register image.
///
/// # Safety
/// `regs` must hold `words` values laid out as that entry point's
/// register image, and any pointers in it must be valid for the callee.
#[inline(always)]
pub unsafe fn gpu_forward(id: u32, regs: *mut u64, words: usize) -> i64 {
    // SAFETY: caller contract.
    unsafe { call_fn(module::GPU, gpu::FN_TABLE_BASE + id, regs.cast(), words * 8) }
}

/// Load MoltenVK and resolve the forwarded Vulkan entry points.
pub fn vulkan_init(args: &mut vulkan::Init) -> Result<(), Errno> {
    call_with(module::VULKAN, vulkan::FN_INIT, args).map(drop)
}

/// Make a mapped graphics buffer the storage of a `VkImage`.
pub fn vulkan_attach(args: &mut vulkan::Attach) -> Result<(), Errno> {
    call_with(module::VULKAN, vulkan::FN_ATTACH, args).map(drop)
}

/// A sync_file for a timeline semaphore's value; returns its fd.
pub fn vulkan_fence(args: &mut vulkan::Timeline) -> Result<i32, Errno> {
    call_with(module::VULKAN, vulkan::FN_FENCE, args).map(|fd| fd as i32)
}

/// Set a timeline semaphore's value once a sync_file has signaled.
pub fn vulkan_signal(args: &mut vulkan::Timeline) -> Result<(), Errno> {
    call_with(module::VULKAN, vulkan::FN_SIGNAL, args).map(drop)
}

/// Call forwarded Vulkan entry point `id` with its register image.
///
/// # Safety
/// As for [`gpu_forward`].
#[inline(always)]
pub unsafe fn vulkan_forward(id: u32, regs: *mut u64, words: usize) -> i64 {
    // SAFETY: caller contract.
    unsafe {
        call_fn(
            module::VULKAN,
            vulkan::FN_TABLE_BASE + id,
            regs.cast(),
            words * 8,
        )
    }
}

/// [`call`] as an out-of-line C function. A caller then saves only the
/// registers AAPCS64 makes it save, whereas inline assembly must also
/// treat v8-v15 as clobbered (it cannot name their upper halves alone),
/// which costs a small caller eight extra register saves.
///
/// # Safety
/// As for [`call`].
#[inline(always)]
pub unsafe fn call_fn(module: u32, func: u32, args: *mut u8, len: usize) -> i64 {
    unsafe extern "C" {
        fn aim_hostcall(module: u32, func: u32, args: *mut u8, len: usize) -> i64;
    }
    // SAFETY: caller contract; the function is the host-call syscall.
    unsafe { aim_hostcall(module, func, args, len) }
}

core::arch::global_asm!(
    ".pushsection .text.aim_hostcall,\"ax\",@progbits",
    ".globl aim_hostcall",
    ".hidden aim_hostcall",
    ".type aim_hostcall,@function",
    ".p2align 2",
    "aim_hostcall:",
    "movz x8, #0x4843, lsl #16",
    "svc #0",
    "ret",
    ".size aim_hostcall, . - aim_hostcall",
    ".popsection",
);
const _: () = assert!(SYSCALL_NR == 0x4843 << 16);
