//! The module against the pinned ANGLE build, driven the way the guest
//! driver drives it (register images through `MODULE.call`). Skipped when
//! the ANGLE build is absent.

use std::ffi::CStr;
use std::time::Instant;

use aim_host_gpu::{MODULE, function, set_library_dir, table_identity};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use aim_hostcall::gpu::{
    FN_FENCE, FN_IMPORT_BUFFER, FN_INIT, FN_PRESENT, FN_WAIT, Fence, ImportBuffer, Init, Present,
    Wait,
};
use aim_sync_file::State;

/// Call a forwarded entry point with integer-class arguments.
fn x(name: &CStr, args: &[u64]) -> u64 {
    let id = function(name).unwrap_or_else(|| panic!("{name:?} not forwarded"));
    // SAFETY: the values are this entry point's register image.
    unsafe { (MODULE.call)(id, args.as_ptr() as u64, (args.len() * 8) as u64) as u64 }
}

fn block<T>(func: u32, a: &mut T) -> i64 {
    // SAFETY: the argument block of `func`.
    unsafe { (MODULE.call)(func, a as *mut T as u64, size_of::<T>() as u64) }
}

fn angle_display(display_attribs: &[i64]) -> Option<u64> {
    if aim_paths::input(aim_paths::angle().join("libGLESv2.dylib"), "angle").is_none() {
        return None;
    }
    set_library_dir(&aim_paths::angle());
    let (hash, len) = table_identity();
    let mut bits = vec![0u64; (len as usize).div_ceil(64)];
    let mut init = Init {
        table_hash: hash,
        table_len: len,
        resolved: bits.as_mut_ptr() as u64,
        resolved_words: bits.len() as u64,
    };
    assert_eq!(block(FN_INIT, &mut init), 0);
    let resolved: u32 = bits.iter().map(|w| w.count_ones()).sum();
    assert_eq!(resolved as u64, len, "every generated entry point resolves");

    let dpy = x(
        c"eglGetPlatformDisplay",
        &[0x3202, 0, display_attribs.as_ptr() as u64],
    );
    assert_ne!(dpy, 0);
    let (mut major, mut minor) = (0i32, 0i32);
    assert_eq!(
        x(
            c"eglInitialize",
            &[
                dpy,
                &mut major as *mut _ as u64,
                &mut minor as *mut _ as u64
            ]
        ),
        1
    );
    Some(dpy)
}

fn choose(dpy: u64, attrs: &[i32], configs: &mut [u64]) -> usize {
    let mut count = 0i32;
    let out = if configs.is_empty() {
        0
    } else {
        configs.as_mut_ptr() as u64
    };
    assert_eq!(
        x(
            c"eglChooseConfig",
            &[
                dpy,
                attrs.as_ptr() as u64,
                out,
                configs.len() as u64,
                &mut count as *mut _ as u64,
            ]
        ),
        1
    );
    count.try_into().unwrap()
}

fn config_attr(dpy: u64, config: u64, attr: u64) -> i32 {
    let mut value = -1i32;
    assert_eq!(
        x(
            c"eglGetConfigAttrib",
            &[dpy, config, attr, &mut value as *mut _ as u64]
        ),
        1
    );
    value
}

fn gl_int(attr: u64) -> i32 {
    let mut value = -1i32;
    x(c"glGetIntegerv", &[attr, &mut value as *mut _ as u64]);
    value
}

#[test]
fn opaque_rgb8_configs_and_framebuffers() {
    // EGL_PLATFORM_ANGLE_DISPLAY_KEY_ANGLE gives these readbacks their own
    // Metal queue while the shared-memory test exercises asynchronous fences.
    let Some(dpy) = angle_display(&[0x3203, 0x3489, 0x34dc, 1, 0x3038]) else {
        return;
    };
    const NONE: i32 = 0x3038;
    const CONFIG_ID: i32 = 0x3028;
    const ALPHA_SIZE: i32 = 0x3021;
    const DEPTH_SIZE: i32 = 0x3025;
    const RENDERABLE_TYPE: i32 = 0x3040;
    let mut total = 0i32;
    assert_eq!(
        x(c"eglGetConfigs", &[dpy, 0, 0, &mut total as *mut _ as u64]),
        1
    );
    assert_eq!(total, 14);
    let mut all = vec![0; total as usize];
    assert_eq!(
        x(
            c"eglGetConfigs",
            &[
                dpy,
                all.as_mut_ptr() as u64,
                total as u64,
                &mut total as *mut _ as u64
            ]
        ),
        1
    );
    let mut ids = std::collections::BTreeSet::new();
    assert_eq!(
        all.iter()
            .filter(|&&config| config_attr(dpy, config, ALPHA_SIZE as u64) == 8)
            .count(),
        10,
        "retain the RGBA family"
    );
    for config in all {
        let id = config_attr(dpy, config, CONFIG_ID as u64);
        assert!(ids.insert(id), "duplicate config ID {id}");
        let mut found = [0];
        assert_eq!(choose(dpy, &[CONFIG_ID, id, NONE], &mut found), 1);
        assert_eq!(found, [config]);
    }

    // GLSurfaceView asks EGL for minima, then matches RGBA exactly in Java.
    let mut attrs = [
        0x3024,
        8,
        0x3023,
        8,
        0x3022,
        8,
        ALPHA_SIZE,
        0,
        DEPTH_SIZE,
        0,
        0x3026,
        0,
        RENDERABLE_TYPE,
        4,
        NONE,
    ];
    let exact = |depth: i32, version: i32, attrs: &mut [i32]| {
        attrs[9] = depth;
        attrs[13] = version;
        let count = choose(dpy, attrs, &mut []);
        let mut matches = vec![0; count];
        assert_eq!(choose(dpy, attrs, &mut matches), count);
        let mut first = [0];
        assert_eq!(choose(dpy, attrs, &mut first), 1);
        assert_eq!(first[0], matches[0]);
        matches
            .into_iter()
            .find(|&config| {
                [0x3024, 0x3023, 0x3022].map(|attr| config_attr(dpy, config, attr)) == [8; 3]
                    && config_attr(dpy, config, ALPHA_SIZE as u64) == 0
            })
            .expect("an exact RGB888 config")
    };
    let opaque = exact(0, 4, &mut attrs);
    let with_depth = exact(16, 0x40, &mut attrs);
    assert!(config_attr(dpy, with_depth, DEPTH_SIZE as u64) >= 16);
    assert_eq!(config_attr(dpy, opaque, 0x3020), 24); // EGL_BUFFER_SIZE
    assert_eq!(config_attr(dpy, opaque, 0x3033) & 5, 5); // window and pbuffer
    assert_eq!(config_attr(dpy, opaque, 0x303b), 0); // EGL_BIND_TO_TEXTURE_RGBA
    attrs[7] = 8;
    let mut rgba = [0];
    assert_eq!(choose(dpy, &attrs, &mut rgba), 1);
    assert_eq!(config_attr(dpy, rgba[0], ALPHA_SIZE as u64), 8);

    for (config, client_version, alpha_bits) in [
        (opaque, 2, 0),
        (with_depth, 3, 0),
        (rgba[0], 2, 8),
        (rgba[0], 3, 8),
    ] {
        // ANGLE otherwise promotes the ES2 request to ES3 and skips the
        // stricter format matching of GL_ANGLE_framebuffer_blit.
        const EGL_CONTEXT_OPENGL_BACKWARDS_COMPATIBLE_ANGLE: i32 = 0x3483;
        let context_attrs = [
            0x3098,
            client_version,
            EGL_CONTEXT_OPENGL_BACKWARDS_COMPATIBLE_ANGLE,
            0,
            NONE,
        ];
        let context = x(
            c"eglCreateContext",
            &[dpy, config, 0, context_attrs.as_ptr() as u64],
        );
        assert_ne!(context, 0);
        let mut actual = 0i32;
        assert_eq!(
            x(
                c"eglQueryContext",
                &[dpy, context, 0x3098, &mut actual as *mut _ as u64]
            ),
            1
        );
        assert_eq!(actual, client_version);
        let surface_attrs = [0x3057, 4, 0x3056, 4, NONE];
        let surface = x(
            c"eglCreatePbufferSurface",
            &[dpy, config, surface_attrs.as_ptr() as u64],
        );
        assert_ne!(surface, 0);
        assert_eq!(x(c"eglMakeCurrent", &[dpy, surface, surface, context]), 1);
        assert_eq!(gl_int(0x0d55), alpha_bits); // GL_ALPHA_BITS
        if client_version == 2 && alpha_bits == 0 {
            // Before any clear, blending must already see destination alpha one.
            draw_with_destination_alpha();
            assert_eq!(read_pixel(), [0, 255, 0, 255]);
        }
        check_alpha_writes(if alpha_bits == 0 { 255 } else { 0 });

        // The opaque default framebuffer must not affect an RGBA user FBO.
        if alpha_bits == 0 {
            let (mut fbo, mut color) = (0u32, 0u32);
            x(c"glGenFramebuffers", &[1, &mut fbo as *mut _ as u64]);
            x(c"glGenRenderbuffers", &[1, &mut color as *mut _ as u64]);
            x(c"glBindFramebuffer", &[0x8d40, fbo as u64]);
            x(c"glBindRenderbuffer", &[0x8d41, color as u64]);
            x(c"glRenderbufferStorage", &[0x8d41, 0x8056, 4, 4]); // GL_RGBA4
            x(
                c"glFramebufferRenderbuffer",
                &[0x8d40, 0x8ce0, 0x8d41, color as u64],
            );
            assert_eq!(x(c"glCheckFramebufferStatus", &[0x8d40]), 0x8cd5);
            assert_eq!(gl_int(0x0d55), 4);
            check_alpha_writes(0);
            x(c"glBindFramebuffer", &[0x8d40, 0]);
        }
        assert_eq!(x(c"eglMakeCurrent", &[dpy, 0, 0, 0]), 1);
        assert_eq!(x(c"eglDestroySurface", &[dpy, surface]), 1);
        check_window_colorspaces(dpy, config, context, client_version, alpha_bits);
        assert_eq!(x(c"eglDestroyContext", &[dpy, context]), 1);
    }
    assert_eq!(x(c"eglGetError", &[]), 0x3000);
}

fn check_window_colorspaces(dpy: u64, config: u64, context: u64, version: i32, alpha_bits: i32) {
    const EGL_GL_COLORSPACE: i32 = 0x309d;
    const EGL_GL_COLORSPACE_LINEAR: i32 = 0x308a;
    const EGL_GL_COLORSPACE_SRGB: i32 = 0x3089;
    // Reuse a single gralloc allocation across surfaces. The first target
    // must not dictate the encoding of later swaps in this context.
    let buffer = window_buffer(dpy, if alpha_bits == 0 { 2 } else { 1 });
    for (colorspace, encoding, rgb) in [
        (EGL_GL_COLORSPACE_SRGB, 0x8c40, 188),   // GL_SRGB
        (EGL_GL_COLORSPACE_LINEAR, 0x2601, 128), // GL_LINEAR
        (EGL_GL_COLORSPACE_SRGB, 0x8c40, 188),   // reuse the cached target
    ] {
        let attrs = [
            0x3057,
            64,
            0x3056,
            64,
            EGL_GL_COLORSPACE,
            colorspace,
            0x3038,
        ];
        let surface = x(
            c"eglCreatePbufferSurface",
            &[dpy, config, attrs.as_ptr() as u64],
        );
        assert_ne!(surface, 0);
        let mut actual = 0i32;
        assert_eq!(
            x(
                c"eglQuerySurface",
                &[
                    dpy,
                    surface,
                    EGL_GL_COLORSPACE as u64,
                    &mut actual as *mut _ as u64
                ]
            ),
            1
        );
        assert_eq!(actual, colorspace);
        assert_eq!(x(c"eglMakeCurrent", &[dpy, surface, surface, context]), 1);
        if version >= 3 {
            x(
                c"glGetFramebufferAttachmentParameteriv",
                &[0x8d40, 0x0405, 0x8210, &mut actual as *mut _ as u64],
            ); // GL_FRAMEBUFFER, GL_BACK, GL_FRAMEBUFFER_ATTACHMENT_COLOR_ENCODING
            assert_eq!(x(c"glGetError", &[]), 0);
            assert_eq!(actual, encoding);
        }
        let pixel = clear_pixel([0.5; 4]);
        let alpha = if alpha_bits == 0 { 255 } else { 128 };
        for (actual, expected) in pixel.into_iter().zip([rgb, rgb, rgb, alpha]) {
            assert!(
                actual.abs_diff(expected) <= 1,
                "colorspace {colorspace:#x}, {alpha_bits} alpha bits: read {pixel:?}"
            );
        }
        let mut present = Present {
            image: buffer.image,
            src_width: buffer.width,
            src_height: buffer.height,
            dst_width: buffer.width,
            dst_height: buffer.height,
            fence: -1,
            ..Default::default()
        };
        x(c"glEnable", &[0xffff]); // pending application error
        assert_eq!(block(FN_PRESENT, &mut present), 0);
        assert_eq!(x(c"glGetError", &[]), 0x500); // GL_INVALID_ENUM
        assert_eq!(x(c"glGetError", &[]), 0);
        // SAFETY: a successful present returns an owned fence.
        let fence = unsafe { OwnedFd::from_raw_fd(present.fence) };
        assert!(aim_sync_file::wait(fence.as_fd(), 5000));
        // SAFETY: the mapping stays live and the GPU has finished writing.
        let presented = unsafe { *(buffer.address as *const [u8; 4]) };
        assert_eq!(
            presented, pixel,
            "ES{version} colorspace {colorspace:#x}, {alpha_bits} alpha bits"
        );

        if version == 2 && alpha_bits == 0 && colorspace == EGL_GL_COLORSPACE_LINEAR {
            // ES2 disallows a blit across formats. A failed copy must not
            // produce a fence or leak an internal GL error to the app.
            let wrong = window_buffer(dpy, 1);
            present.image = wrong.image;
            present.fence = -1;
            assert_eq!(block(FN_PRESENT, &mut present), -22);
            assert_eq!(present.fence, -1);
            assert_eq!(x(c"glGetError", &[]), 0);
            release_window_buffer(wrong);
        }
        assert_eq!(x(c"eglMakeCurrent", &[dpy, 0, 0, 0]), 1);
        assert_eq!(x(c"eglDestroySurface", &[dpy, surface]), 1);
    }
    release_window_buffer(buffer);
}

fn window_buffer(display: u64, format: i32) -> ImportBuffer {
    let length = 16384;
    // SAFETY: a fresh page-aligned shared mapping.
    let mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(mem, libc::MAP_FAILED);
    let mut buffer = ImportBuffer {
        display,
        address: mem as u64,
        length: length as u64,
        width: 64,
        height: 64,
        stride_bytes: 256,
        format,
        image: 0,
    };
    assert_eq!(block(FN_IMPORT_BUFFER, &mut buffer), 0);
    buffer
}

fn release_window_buffer(buffer: ImportBuffer) {
    assert_eq!(x(c"eglDestroyImageKHR", &[buffer.display, buffer.image]), 1);
    // SAFETY: this test owns the mapping and has waited for every copy.
    assert_eq!(
        unsafe { libc::munmap(buffer.address as *mut _, buffer.length as usize) },
        0
    );
}

fn draw_with_destination_alpha() {
    let program = x(c"glCreateProgram", &[]);
    for (stage, source) in [
        (
            0x8b31,
            c"attribute vec4 pos; void main() { gl_Position = pos; }",
        ),
        (
            0x8b30,
            c"void main() { gl_FragColor = vec4(0.0, 1.0, 0.0, 0.0); }",
        ),
    ] {
        let shader = x(c"glCreateShader", &[stage]);
        let source = source.as_ptr();
        x(
            c"glShaderSource",
            &[shader, 1, &source as *const _ as u64, 0],
        );
        x(c"glCompileShader", &[shader]);
        x(c"glAttachShader", &[program, shader]);
        x(c"glDeleteShader", &[shader]);
    }
    x(
        c"glBindAttribLocation",
        &[program, 0, c"pos".as_ptr() as u64],
    );
    x(c"glLinkProgram", &[program]);
    let mut linked = 0i32;
    x(
        c"glGetProgramiv",
        &[program, 0x8b82, &mut linked as *mut _ as u64],
    );
    assert_eq!(linked, 1);
    x(c"glUseProgram", &[program]);
    let triangle = [-1f32, -1.0, 3.0, -1.0, -1.0, 3.0];
    x(c"glEnableVertexAttribArray", &[0]);
    x(
        c"glVertexAttribPointer",
        &[0, 2, 0x1406, 0, 0, triangle.as_ptr() as u64],
    );
    x(c"glEnable", &[0x0be2]); // GL_BLEND
    x(c"glBlendFunc", &[0x0304, 0]); // GL_DST_ALPHA, GL_ZERO
    x(c"glDrawArrays", &[4, 0, 3]);
    x(c"glDisable", &[0x0be2]);
    x(c"glDisableVertexAttribArray", &[0]);
    x(c"glDeleteProgram", &[program]);
}

fn check_alpha_writes(alpha: u8) {
    assert_eq!(clear_pixel([1.0, 0.0, 0.0, 0.0]), [255, 0, 0, alpha]);
}

fn clear_pixel(color: [f32; 4]) -> [u8; 4] {
    let args = color.map(|component| component.to_bits() as u64);
    let clear_color = function(c"glClearColor").unwrap();
    // SAFETY: four d-register values.
    unsafe { (MODULE.call)(clear_color, args.as_ptr() as u64, 32) };
    x(c"glClear", &[0x4000]);
    read_pixel()
}

fn read_pixel() -> [u8; 4] {
    let mut pixel = [0u8; 4];
    x(
        c"glReadPixels",
        &[0, 0, 1, 1, 0x1908, 0x1401, pixel.as_mut_ptr() as u64],
    );
    assert_eq!(x(c"glGetError", &[]), 0);
    pixel
}

#[test]
fn renders_into_a_shared_memory_buffer() {
    let Some(dpy) = angle_display(&[0x3203, 0x3489, 0x3038]) else {
        return;
    };
    let config_attribs = [
        0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3040, 0x40, 0x3033, 1, 0x3038i32,
    ];
    let (mut config, mut n) = (0u64, 0i32);
    x(
        c"eglChooseConfig",
        &[
            dpy,
            config_attribs.as_ptr() as u64,
            &mut config as *mut _ as u64,
            1,
            &mut n as *mut _ as u64,
        ],
    );
    assert_eq!(n, 1);
    let context_attribs = [0x3098, 3, 0x3038i32];
    let ctx = x(
        c"eglCreateContext",
        &[dpy, config, 0, context_attribs.as_ptr() as u64],
    );
    assert_ne!(ctx, 0);
    let (w, h) = (64u64, 64u64);
    let surface_attribs = [0x3057, w as i32, 0x3056, h as i32, 0x3038];
    let surface = x(
        c"eglCreatePbufferSurface",
        &[dpy, config, surface_attribs.as_ptr() as u64],
    );
    assert_eq!(x(c"eglMakeCurrent", &[dpy, surface, surface, ctx]), 1);

    // A buffer as the allocator makes it: shared memory, pixels at 0.
    let stride = w * 4;
    let size = 16384;
    // SAFETY: an anonymous shared mapping we own.
    let mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(mem, libc::MAP_FAILED);
    let mut import = ImportBuffer {
        display: dpy,
        address: mem as u64,
        length: size as u64,
        width: w as u32,
        height: h as u32,
        stride_bytes: stride as u32,
        format: 1,
        image: 0,
    };
    assert_eq!(block(FN_IMPORT_BUFFER, &mut import), 0);
    assert_ne!(import.image, 0);

    // Green everywhere, blue in the bottom quarter (GL's y = 0).
    let clear_color = function(c"glClearColor").unwrap();
    let color = |r: f32, g: f32, b: f32| {
        let v = [
            r.to_bits() as u64,
            g.to_bits() as u64,
            b.to_bits() as u64,
            1f32.to_bits() as u64,
        ];
        // SAFETY: four d-register values.
        unsafe { (MODULE.call)(clear_color, v.as_ptr() as u64, 32) };
    };
    color(0.0, 1.0, 0.0);
    x(c"glClear", &[0x4000]);
    x(c"glEnable", &[0x0c11]);
    x(c"glScissor", &[0, 0, w, h / 4]);
    color(0.0, 0.0, 1.0);
    x(c"glClear", &[0x4000]);
    x(c"glDisable", &[0x0c11]);
    let mut present = Present {
        image: import.image,
        src_width: w as u32,
        src_height: h as u32,
        dst_width: w as u32,
        dst_height: h as u32,
        ..Default::default()
    };
    let before = aim_sync_file::monotonic_ns();
    assert_eq!(block(FN_PRESENT, &mut present), 0);
    // SAFETY: the present's new fence, ours to close.
    let fence = unsafe { OwnedFd::from_raw_fd(present.fence) };
    assert!(
        aim_sync_file::wait(fence.as_fd(), 5000),
        "the copy's fence signals"
    );
    let State::Signaled {
        timestamp_ns,
        status: 1,
    } = aim_sync_file::state(fence.as_fd())
    else {
        panic!("fence {:?}", aim_sync_file::state(fence.as_fd()));
    };
    assert!(timestamp_ns >= before && timestamp_ns <= aim_sync_file::monotonic_ns());
    // SAFETY: the mapping above.
    let px = |row: u64| unsafe { *(mem as *const u32).add((row * stride / 4) as usize) };
    // Row 0 of the buffer is the top of the image.
    assert_eq!(px(0), 0xff00_ff00, "top row green");
    assert_eq!(px(h - 1), 0xffff_0000, "bottom row blue");
    // Again into the same buffer, through the framebuffer the first present
    // made.
    color(1.0, 0.0, 0.0);
    x(c"glClear", &[0x4000]);
    assert_eq!(block(FN_PRESENT, &mut present), 0);
    // SAFETY: the present's new fence, ours to close.
    let fence = unsafe { OwnedFd::from_raw_fd(present.fence) };
    assert!(aim_sync_file::wait(fence.as_fd(), 5000));
    assert_eq!((px(0), px(h - 1)), (0xff00_00ff, 0xff00_00ff), "red");
    assert_eq!(x(c"glGetError", &[]), 0);

    // A dequeued buffer's release fence is a GPU dependency, not a CPU
    // stall. Later commands cannot complete until it signals, even after
    // the import call and the caller's fd have gone away.
    let (input, writer) = aim_sync_file::pair().unwrap();
    let (signal, ready) = std::sync::mpsc::channel();
    let signaled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let marked = signaled.clone();
    let notifier = std::thread::spawn(move || {
        // Also release the GPU if the call incorrectly blocks or an
        // assertion unwinds, so a regression cannot strand this test.
        let _ = ready.recv_timeout(std::time::Duration::from_secs(2));
        marked.store(true, std::sync::atomic::Ordering::SeqCst);
        writer.signal(1);
    });
    assert_eq!(
        block(
            FN_WAIT,
            &mut Wait {
                display: dpy,
                fd: std::os::fd::AsRawFd::as_raw_fd(&input),
                _reserved: 0,
            }
        ),
        0
    );
    drop(input);
    x(c"glClear", &[0x4000]);
    let fd = block(FN_FENCE, &mut Fence { display: dpy });
    assert!(fd >= 0);
    // SAFETY: the new completion fence, owned by this test.
    let output = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    assert!(
        !signaled.load(std::sync::atomic::Ordering::SeqCst),
        "CPU wait blocked"
    );
    assert!(
        !aim_sync_file::wait(output.as_fd(), 20),
        "GPU passed an unsignaled dependency"
    );
    signal.send(()).unwrap();
    notifier.join().unwrap();
    assert!(aim_sync_file::wait(output.as_fd(), 5000));

    let (socket, _) = std::os::unix::net::UnixStream::pair().unwrap();
    assert_eq!(
        block(
            FN_WAIT,
            &mut Wait {
                display: dpy,
                fd: std::os::fd::AsRawFd::as_raw_fd(&socket),
                _reserved: 0,
            }
        ),
        -22,
        "only sync_files may be imported"
    );

    // A fence for later commands: each signals once its commands are done.
    let mut fences = Vec::new();
    for _ in 0..3 {
        color(1.0, 0.0, 0.0);
        x(c"glClear", &[0x4000]);
        let fd = block(FN_FENCE, &mut Fence { display: dpy });
        assert!(fd >= 0, "fence: {fd}");
        // SAFETY: a new fd, ours to close.
        fences.push(unsafe { OwnedFd::from_raw_fd(fd as i32) });
    }
    for f in &fences {
        assert!(aim_sync_file::wait(f.as_fd(), 5000));
    }
    let start = Instant::now();
    let n = 200;
    for _ in 0..n {
        x(c"glClear", &[0x4000]);
        let fd = block(FN_FENCE, &mut Fence { display: dpy });
        // SAFETY: a new fd, ours to close.
        let f = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        assert!(aim_sync_file::wait(f.as_fd(), 5000));
    }
    eprintln!(
        "clear + fence + wait for it: {:.1} us",
        start.elapsed().as_secs_f64() * 1e6 / n as f64
    );

    let n = 1_000_000;
    let start = Instant::now();
    for _ in 0..n {
        color(0.0, 0.0, 0.0);
    }
    eprintln!(
        "host dispatch + ANGLE glClearColor: {:.1} ns/call",
        start.elapsed().as_nanos() as f64 / n as f64
    );
    x(c"eglDestroyImageKHR", &[dpy, import.image]);
    x(c"eglMakeCurrent", &[dpy, 0, 0, 0]);
}
