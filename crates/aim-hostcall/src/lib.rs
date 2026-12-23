//! Host-call ABI: how guest code reaches host implementations (ADR 0012,
//! boundary 2; `docs/host-call.md`).
//!
//! A guest component (a vendor HAL service built for `aarch64-linux-android`,
//! running on the Linux syscall layer) calls a host module the way a Wine
//! `.drv` calls its Unix side:
//!
//! ```text
//! x8 = SYSCALL_NR, x0 = module, x1 = function, x2 = args, x3 = args length
//! svc #0                                  -> x0 = result (>= 0) or -errno
//! ```
//!
//! - `args` points to the function's `#[repr(C)]` argument block in guest
//!   memory, which is host memory too: guest and host share one address
//!   space, so nothing is copied. The host checks that `len` is exactly the
//!   block's size before touching it.
//! - Register semantics are those of an AAPCS64 function call, not of a
//!   Linux syscall: x0 carries the result; x1-x17, v0-v7, v16-v31, the upper
//!   halves of v8-v15 and NZCV may be clobbered; everything else is kept.
//!   [`guest::call`] declares exactly that.
//! - Function 0 of every module ([`FN_VERSION`]) returns the module's
//!   version; module [`module::CORE`] reports [`ABI_VERSION`]. An unknown
//!   module or function returns `-ENOSYS`, which is also what a real Linux
//!   kernel answers for [`SYSCALL_NR`], so a guest can probe for the host.
//!
//! This crate is `no_std` and holds only the contract: numbers, argument
//! layouts, the guest-side call ([`guest`], aarch64 Linux/Android only) and
//! the shape of a host module ([`HostModule`]), plus how host modules reach
//! system libraries ([`dylib`]) and the guest's clocks ([`clock`]), macOS
//! only.

#![no_std]

#[cfg(target_os = "macos")]
pub mod clock;
#[cfg(target_os = "macos")]
pub mod dylib;

/// Version of the calling convention itself (register use, [`FN_VERSION`],
/// error convention). Bumped only for incompatible changes.
pub const ABI_VERSION: u32 = 1;

/// The Linux syscall number that carries a host call: `"HC" << 16`, far
/// above any Linux arm64 syscall.
pub const SYSCALL_NR: u64 = 0x4843_0000;

/// Function 0 of every module: returns the module's version.
pub const FN_VERSION: u32 = 0;

/// Linux errno values used by the host-call layer and its modules.
pub mod errno {
    pub const EBADF: i32 = 9;
    pub const EAGAIN: i32 = 11;
    pub const ENOMEM: i32 = 12;
    pub const EBUSY: i32 = 16;
    pub const ENODEV: i32 = 19;
    pub const EINVAL: i32 = 22;
    pub const ENOSYS: i32 = 38;
    pub const EMSGSIZE: i32 = 90;
    pub const ENOTCONN: i32 = 107;
    pub const ECONNREFUSED: i32 = 111;
}

/// Module ids. They are fixed like syscall numbers: never reused, never
/// renumbered. A module evolves by bumping its version and adding
/// functions; an argument block never changes layout once shipped.
pub mod module {
    /// The host-call layer itself; its version is [`crate::ABI_VERSION`].
    pub const CORE: u32 = 0;
    /// Battery and power supply (the health HAL's host side).
    pub const HEALTH: u32 = 1;
    /// EGL and OpenGL ES over the host's ANGLE (the GLES driver's host side).
    pub const GPU: u32 = 2;
    /// The display server's window (the composer HAL's host side).
    pub const DISPLAY: u32 = 3;
    /// Retired (#641): the thermal HAL's host side, which `thermalservice`
    /// replaced. A call to it is answered as to an unknown module.
    pub const THERMAL: u32 = 4;
    /// Ambient light and lid angle (the sensors HAL's host side).
    pub const SENSORS: u32 = 5;
    /// CoreLocation fixes (the GNSS HAL's host side).
    pub const LOCATION: u32 = 6;
    /// Audio streams over CoreAudio (the audio HAL's host side).
    pub const AUDIO: u32 = 7;
    /// A virtual HCI controller over CoreBluetooth (the Bluetooth HAL's
    /// host side).
    pub const BLUETOOTH: u32 = 8;
    /// The Mac's cameras over AVFoundation (the camera provider HAL's host
    /// side).
    pub const CAMERA: u32 = 9;
    /// The Mac's memory pressure and free memory (lmkd's host side).
    pub const MEMORY: u32 = 10;
    /// Vulkan over the host's MoltenVK (the Vulkan driver's host side).
    pub const VULKAN: u32 = 11;
    /// Read-only system image queries.
    pub const IMAGE: u32 = 12;
    /// Guest CPU topology as exposed by sysfs.
    pub const CPU: u32 = 13;
}

/// Module [`module::CPU`]. No arguments or retained state.
pub mod cpu {
    pub const VERSION: u32 = 2;
    /// Number of possible CPUs, independent of the caller's affinity.
    pub const FN_POSSIBLE: u32 = 1;
    /// Online CPUs, independent of the caller's affinity (version 2).
    pub const FN_ONLINE: u32 = 2;
}

/// Module [`module::IMAGE`]. No state is retained across calls.
pub mod image {
    pub const VERSION: u32 = 1;
    /// Zero only if the supplied absolute path is already canonical.
    /// A negative result delegates the entire operation to bionic.
    pub const FN_CHECK_PATH: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CheckPath {
        /// Address of a NUL-terminated guest path.
        pub path: u64,
    }
}

/// Module [`module::HEALTH`]: the host's battery, for
/// `android.hardware.health`.
pub mod health {
    pub const VERSION: u32 = 2;

    /// Fill a [`Battery`]. Returns 0.
    pub const FN_BATTERY: u32 = 1;

    /// Fill [`ChargingLimits`]. Returns 0. Added in version 2.
    pub const FN_CHARGING_LIMITS: u32 = 2;

    /// The attached adapter's limits; 0 for a value the host cannot read.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ChargingLimits {
        pub current_microamps: i32,
        pub voltage_microvolts: i32,
    }

    const _: () = assert!(core::mem::size_of::<ChargingLimits>() == 8);

    /// `android.hardware.health.BatteryStatus` values.
    pub mod status {
        pub const UNKNOWN: u32 = 1;
        pub const CHARGING: u32 = 2;
        pub const DISCHARGING: u32 = 3;
        pub const NOT_CHARGING: u32 = 4;
        pub const FULL: u32 = 5;
    }

    /// `android.hardware.health.BatteryHealth` values.
    pub mod condition {
        pub const UNKNOWN: u32 = 1;
        pub const GOOD: u32 = 2;
        pub const UNSPECIFIED_FAILURE: u32 = 6;
        pub const FAIR: u32 = 8;
        pub const NOT_AVAILABLE: u32 = 11;
    }

    /// Argument block of [`FN_BATTERY`] (output only). Units and signs
    /// follow `android.hardware.health.HealthInfo`; a value the host does
    /// not know is 0, and -1 for the two times.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Battery {
        /// 0 when the host has no battery; the battery fields are then 0.
        pub present: u32,
        /// External power is connected.
        pub ac_online: u32,
        /// One of [`status`].
        pub status: u32,
        /// One of [`condition`].
        pub health: u32,
        pub level_percent: i32,
        pub voltage_millivolts: i32,
        /// Positive while charging, negative while discharging.
        pub current_microamps: i32,
        pub temperature_tenths_celsius: i32,
        pub cycle_count: i32,
        pub charge_counter_uah: i32,
        pub full_charge_uah: i32,
        pub full_charge_design_uah: i32,
        pub time_to_full_seconds: i64,
        pub time_to_empty_seconds: i64,
    }

    const _: () = assert!(core::mem::size_of::<Battery>() == 64);
}

/// Module [`module::GPU`]: EGL and OpenGL ES over the host's ANGLE on
/// Metal, for the guest GLES driver (`docs/gles-driver.md`).
pub mod gpu;

/// Module [`module::DISPLAY`]: the macOS window that shows a display, for
/// the composer HAL (`docs/composer.md`).
///
/// A display is served by the display server (`aim-display`, named by
/// `linux-run --display`), which owns the window and its display link. The
/// composer shows graphics buffers there without copying them: the server
/// maps each buffer's memory once and presents it with one GPU pass.
/// Asynchronous events (vsync) arrive as [`Event`] records on a descriptor
/// the guest reads, since host code never calls guest code.
pub mod display;

/// Module [`module::SENSORS`]: the host's ambient light sensor and lid
/// angle, for `android.hardware.sensors`.
pub mod sensors {
    pub const VERSION: u32 = 1;

    /// Fill a [`Readings`]. Returns 0.
    pub const FN_READ: u32 = 1;

    /// Bits of [`Readings::present`].
    pub mod present {
        pub const LIGHT: u32 = 1 << 0;
        pub const HINGE: u32 = 1 << 1;
    }

    /// Argument block of [`FN_READ`] (output only). A reading is valid when
    /// its bit is set in `present`.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Readings {
        /// Bits of [`present`]: the sensors this host has.
        pub present: u32,
        pub light_lux: f32,
        /// Lid opening, 0 (closed) to 360 degrees.
        pub hinge_degrees: f32,
    }

    const _: () = assert!(core::mem::size_of::<Readings>() == 12);
}

/// Module [`module::LOCATION`]: CoreLocation fixes, for
/// `android.hardware.gnss`.
pub mod location {
    pub const VERSION: u32 = 1;

    /// Start location updates (no argument block). Returns 0.
    pub const FN_START: u32 = 1;
    /// Stop location updates (no argument block). Returns 0.
    pub const FN_STOP: u32 = 2;
    /// Fill a [`Fix`] with the latest location. Returns 0.
    pub const FN_READ: u32 = 3;

    /// Whether the host lets us read the location.
    pub mod authorization {
        /// The user has not answered the prompt yet.
        pub const NOT_DETERMINED: u32 = 0;
        pub const RESTRICTED: u32 = 1;
        pub const DENIED: u32 = 2;
        pub const AUTHORIZED: u32 = 3;
        /// Location Services are off system-wide.
        pub const SERVICES_OFF: u32 = 4;
    }

    /// Argument block of [`FN_READ`] (output only). Units follow
    /// CoreLocation: degrees, meters, meters per second; an accuracy below
    /// 0 marks its value as invalid.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct Fix {
        /// One of [`authorization`].
        pub authorization: u32,
        /// 1 when the fields below hold a location.
        pub valid: u32,
        pub latitude: f64,
        pub longitude: f64,
        pub altitude: f64,
        pub horizontal_accuracy: f64,
        pub vertical_accuracy: f64,
        pub speed: f64,
        pub speed_accuracy: f64,
        /// Course over ground, degrees clockwise from true north.
        pub course: f64,
        pub course_accuracy: f64,
        /// Time since the fix, in nanoseconds.
        pub age_ns: u64,
        /// Time of the fix, in milliseconds since the Unix epoch.
        pub unix_ms: i64,
    }

    const _: () = assert!(core::mem::size_of::<Fix>() == 96);
}

/// Module [`module::AUDIO`]: PCM streams on the Mac's default output and
/// input devices, for `android.hardware.audio.core` (`docs/audio.md`).
///
/// A stream moves frames through a [`Ring`] in a memfd that the guest
/// creates and maps; the host maps the same file. The ring is single
/// producer, single consumer and lock-free: for output the guest produces
/// and the device callback consumes, for input the reverse. The device
/// callback never waits for the guest: a short ring plays silence (and
/// counts the frames in [`Ring::xruns`]), a full one drops captured frames.
pub mod audio;

/// Module [`module::BLUETOOTH`]: a virtual HCI controller over
/// CoreBluetooth, for `android.hardware.bluetooth` (`docs/bluetooth.md`).
///
/// Packets are H4 payloads without the type byte, as `IBluetoothHci`
/// carries them. Controller-to-host packets queue in the host; the fd
/// [`FN_OPEN`] returns becomes readable when the queue is not empty, and
/// the guest drains it with [`FN_RECV`]. Host code never calls the guest.
pub mod bluetooth {
    pub const VERSION: u32 = 1;

    /// Open the controller (powered off until HCI_Reset). Takes no argument
    /// block. Returns the wake fd (a pipe's read end, close-on-exec,
    /// non-blocking): each byte in it means "the queue has packets". Returns
    /// `-EBUSY` when the controller is already open.
    pub const FN_OPEN: u32 = 1;
    /// Hand a host-to-controller packet to the controller ([`Packet`], the
    /// data read). Returns 0, `-EINVAL` for an unknown kind or malformed
    /// packet, or `-ENODEV` when the controller is not open.
    pub const FN_SEND: u32 = 2;
    /// Take the next controller-to-host packet ([`Packet`], the data
    /// written, `len` set to its length). Returns 0, `-EAGAIN` when the
    /// queue is empty, `-EMSGSIZE` when `capacity` is too small (the packet
    /// stays queued), or `-ENODEV`.
    pub const FN_RECV: u32 = 3;
    /// Close the controller: drop every link and scan, and the queue. Takes
    /// no argument block. Returns 0.
    pub const FN_CLOSE: u32 = 4;

    /// Packet kinds, the H4 type numbers.
    pub mod kind {
        pub const COMMAND: u32 = 1;
        pub const ACL: u32 = 2;
        pub const SCO: u32 = 3;
        pub const EVENT: u32 = 4;
        pub const ISO: u32 = 5;
    }

    /// The largest packet either way: an ACL packet of 4 header bytes and
    /// the controller's 1021-byte buffers, or an event of 2 + 255.
    pub const MAX_PACKET: usize = 1028;

    /// Argument block of [`FN_SEND`] and [`FN_RECV`].
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Packet {
        /// One of [`kind`]; set by the host in [`FN_RECV`].
        pub kind: u32,
        /// Bytes in `data`; set by the host in [`FN_RECV`].
        pub len: u32,
        /// Guest buffer.
        pub data: u64,
        /// Size of the buffer at `data` ([`FN_RECV`] only).
        pub capacity: u64,
    }

    const _: () = assert!(core::mem::size_of::<Packet>() == 24);
}

/// Module [`module::CAMERA`]: the Mac's cameras over AVFoundation, for
/// `android.hardware.camera.provider` (`docs/camera.md`).
///
/// A session captures BGRA frames from one camera (or a test pattern, when
/// macOS has not granted camera access) on a host thread and keeps the
/// latest one. [`FN_FRAME`] waits for a frame newer than the guest last saw
/// and converts it into the guest's buffers: scaled with a centered crop to
/// each output's size, and packed as RGBA, NV12/NV21 or JPEG.
pub mod camera;

/// Module [`module::MEMORY`]: the Mac's memory pressure, for lmkd.
///
/// The guest reports the Mac's whole RAM, so the kills that make room
/// follow the Mac's own pressure level (`DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`)
/// rather than Linux PSI or memcg events.
pub mod memory {
    pub const VERSION: u32 = 1;

    /// Fill a [`Memory`]. Returns 0.
    pub const FN_READ: u32 = 1;
    /// Watch the pressure level. Takes no argument block. Returns a pipe's
    /// read end (close-on-exec, non-blocking): a byte arrives in it each
    /// time the Mac's level changes. Each call makes a new pipe.
    pub const FN_WATCH: u32 = 2;

    /// The Mac's pressure levels (`kern.memorystatus_vm_pressure_level`).
    pub mod level {
        pub const NORMAL: u32 = 1;
        pub const WARN: u32 = 2;
        pub const CRITICAL: u32 = 4;
    }

    /// Argument block of [`FN_READ`] (output only). Sizes are in bytes.
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Memory {
        /// One of [`level`].
        pub level: u32,
        pub reserved: u32,
        /// Physical memory.
        pub total: u64,
        /// Free memory (free and speculative pages).
        pub free: u64,
        /// File-backed memory the kernel can drop (file-backed and
        /// purgeable pages): the Linux page cache's counterpart.
        pub file: u64,
    }

    const _: () = assert!(core::mem::size_of::<Memory>() == 32);
}

/// A host module, as linked into the syscall layer's registry.
pub struct HostModule {
    pub id: u32,
    pub name: &'static str,
    /// Returned by [`FN_VERSION`], which the registry answers itself.
    pub version: u32,
    /// Runs function `func` (never [`FN_VERSION`]) with the guest's
    /// argument block. Returns a value >= 0 or a negative Linux errno.
    ///
    /// # Safety
    /// `args` is a guest address the host has not validated; `len` is the
    /// length the guest claims for it. The function must check `len` (see
    /// [`args_mut`]) before touching the block.
    pub call: unsafe fn(func: u32, args: u64, len: u64) -> i64,
}

/// The argument block of type `T` at guest address `args`, if `len` is its
/// exact size and `args` is non-null and aligned; `-EINVAL` otherwise.
///
/// # Safety
/// When the checks pass, `args` must point to `len` bytes of writable guest
/// memory not aliased for the returned lifetime (the calling thread's
/// argument block during its host call).
pub unsafe fn args_mut<'a, T>(args: u64, len: u64) -> Result<&'a mut T, i64> {
    let invalid = Err(-(errno::EINVAL as i64));
    if len != core::mem::size_of::<T>() as u64
        || args == 0
        || args % core::mem::align_of::<T>() as u64 != 0
    {
        return invalid;
    }
    // SAFETY: checked above; the caller vouches for the memory.
    Ok(unsafe { &mut *(args as *mut T) })
}

/// Module [`module::VULKAN`]: Vulkan over the host's MoltenVK, for the
/// guest Vulkan driver (`docs/vulkan-driver.md`).
pub mod vulkan {
    pub const VERSION: u32 = 2;

    /// Load MoltenVK and resolve the forwarded entry points ([`Init`]).
    /// Returns 0, `-ENODEV` when the host has no MoltenVK, or `-EINVAL`
    /// when the guest's table is not the host's.
    pub const FN_INIT: u32 = 1;
    /// Make guest memory the storage of a `VkImage`: a linear Metal texture
    /// over the mapping replaces the image's own ([`Attach`]). Returns 0,
    /// `-EINVAL` for a bad layout or format, or `-ENODEV` before
    /// [`FN_INIT`].
    pub const FN_ATTACH: u32 = 2;
    /// A sync_file that signals when a timeline semaphore reaches a value
    /// ([`Timeline`]). Returns the new sync_file's guest fd, or `-EINVAL`
    /// for a semaphore without a Metal event.
    pub const FN_FENCE: u32 = 3;
    /// Set a timeline semaphore to a value once a sync_file has signaled
    /// ([`Timeline`]; the guest keeps its fd). Returns 0, `-EBADF` when
    /// the fd is not a sync_file, or `-EINVAL` for a semaphore without a
    /// Metal event.
    pub const FN_SIGNAL: u32 = 4;
    /// Forwarded entry point `i` of the generated table
    /// (`tools/gen-vulkan-thunks.py`) is function `FN_TABLE_BASE + i`, with
    /// the register image of `gpu::FN_TABLE_BASE`: the x registers, then
    /// the d registers, then the stack words in the Apple arm64 layout,
    /// 8 bytes per value. The call returns the callee's x0 unchanged.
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

    /// Argument block of [`FN_ATTACH`].
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Attach {
        /// The `VkPhysicalDevice` of the image's device.
        pub physical_device: u64,
        /// The `VkImage`: 2D, one level and layer, not yet used.
        pub image: u64,
        /// Page-aligned guest mapping of the whole buffer, pixels at 0.
        pub address: u64,
        /// Length of the mapping, a multiple of the page size.
        pub length: u64,
        pub width: u32,
        pub height: u32,
        pub stride_bytes: u32,
        /// The image's `VkFormat`.
        pub format: i32,
        /// Out: MoltenVK's `VkResult`.
        pub result: i32,
        pub _reserved: u32,
    }

    /// Argument block of [`FN_FENCE`] and [`FN_SIGNAL`].
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Timeline {
        /// The `VkDevice` and its timeline `VkSemaphore`.
        pub device: u64,
        pub semaphore: u64,
        pub value: u64,
        /// [`FN_SIGNAL`]'s sync_file.
        pub fd: i32,
        pub _reserved: u32,
    }

    const _: () = assert!(core::mem::size_of::<Init>() == 32);
    const _: () = assert!(core::mem::size_of::<Attach>() == 56);
    const _: () = assert!(core::mem::size_of::<Timeline>() == 32);
}

/// Guest side: the call instruction and typed wrappers.
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "android", target_os = "linux")
))]
pub mod guest;
