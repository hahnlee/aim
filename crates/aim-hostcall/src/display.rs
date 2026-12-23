pub const VERSION: u32 = 6;

/// Connect to the display server and describe display
/// [`Connect::display`]. Returns a new guest fd that yields [`Event`]
/// records, `-ENODEV` without a display server, or `-ECONNREFUSED`
/// when it is not running. A second connect replaces the first.
pub const FN_CONNECT: u32 = 1;
/// Give the server a graphics buffer ([`Import`]). Returns 0, or
/// `-EBADF`/`-EINVAL` for a bad fd or layout, `-ENOTCONN` before
/// [`FN_CONNECT`].
pub const FN_IMPORT: u32 = 2;
/// Show an imported buffer once its acquire fence has signaled
/// ([`Present`]). Returns 0, `-EBADF` for a bad fence or `-ENOTCONN`.
pub const FN_PRESENT: u32 = 3;
/// Forget an imported buffer ([`Buffer`]). Returns 0 or `-ENOTCONN`.
pub const FN_RELEASE: u32 = 4;
/// Start or stop [`event::VSYNC`] records ([`SetVsync`]). Returns 0 or
/// `-ENOTCONN`. A stop takes effect in the server after the call
/// returns; [`event::VSYNC_STOPPED`] marks it on the events fd.
pub const FN_SET_VSYNC: u32 = 5;
/// Connect to the display server as the guest's task bridge
/// ([`Windows`]). Returns a new guest fd that carries [`Window`]
/// records both ways, or the errors of [`FN_CONNECT`].
pub const FN_WINDOWS: u32 = 6;
/// Set the display's hardware cursor ([`Cursor`]): the mouse pointer's
/// sprite, which the Mac's cursor shows. Returns 0, `-EBADF` for a bad
/// fence or `-ENOTCONN`.
pub const FN_CURSOR: u32 = 7;
/// Show a frame of layers, each window its task's ([`Layers`], window
/// mode, docs/layers.md). Returns 0, `-EBADF` for a bad fence,
/// `-EINVAL` for a bad array or `-ENOTCONN`.
pub const FN_LAYERS: u32 = 8;

/// Argument block of [`FN_CONNECT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Connect {
    /// In: display index (0 is the main display).
    pub display: u32,
    /// Out: the display mode, in pixels.
    pub width: u32,
    pub height: u32,
    /// Out: dots per inch times 1000.
    pub dpi_x_milli: u32,
    pub dpi_y_milli: u32,
    /// Out: how the server shows the display, one of [`mode`].
    pub mode: u32,
    /// Out: nominal time between vsyncs.
    pub vsync_period_ns: u64,
}

/// Argument block of [`FN_IMPORT`]. The buffer is `length` bytes of
/// `fd` from offset 0 (docs/graphics-buffers.md): rows of
/// `stride_bytes`, the top row first.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Import {
    /// The buffer's guest fd; the server keeps its own reference.
    pub fd: i32,
    /// `PixelFormat` of the buffer.
    pub format: i32,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub _reserved: u32,
    /// A multiple of the page size, covering all the pixels.
    pub length: u64,
    /// The caller's name for the buffer in later calls.
    pub id: u64,
}

/// Argument block of [`FN_RELEASE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Buffer {
    pub id: u64,
}

/// Argument block of [`FN_PRESENT`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Present {
    pub id: u64,
    /// A sync_file fd that signals when the buffer's content is ready,
    /// or -1. The caller keeps it.
    pub acquire: i32,
    /// Out: a sync_file fd that signals when the buffer is on screen
    /// (the present fence), or -1.
    pub present: i32,
}

/// Argument block of [`FN_CURSOR`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    /// The imported buffer showing the cursor, or 0 for none.
    pub id: u64,
    /// The buffer's top left corner on the display, in pixels.
    pub x: i32,
    pub y: i32,
    /// 1 when the buffer's content is new, 0 when only the position
    /// moved.
    pub changed: u32,
    /// A sync_file fd that signals when new content is ready, or -1.
    /// The caller keeps it.
    pub acquire: i32,
}

/// [`Layer::kind`] values.
pub mod layer {
    /// The imported buffer [`super::Layer::buffer`].
    pub const BUFFER: u32 = 1;
    /// [`super::Layer::color`].
    pub const COLOR: u32 = 2;
    /// Composed into the client target: the frame's client target
    /// shows here.
    pub const CLIENT: u32 = 3;
}

/// [`Layer::owner`] values, set by the server (docs/layers.md).
pub mod owner {
    /// Shown nowhere: the desktop, a closed task's, or not yet known.
    pub const NONE: u32 = 0;
    /// Task [`super::Layer::task`]'s window shows it.
    pub const TASK: u32 = 1;
    /// A system window's: a panel of its own shows it.
    pub const SYSTEM: u32 = 2;
}

/// A layer of a [`Layers`] frame. Rectangles are left, top, right,
/// bottom.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Layer {
    /// The composer's layer id, the same while the layer lasts.
    pub id: u64,
    /// The imported buffer of a [`layer::BUFFER`] layer, else 0.
    pub buffer: u64,
    /// One of [`layer`].
    pub kind: u32,
    /// The buffer's `Transform`: flip horizontally 1, vertically 2,
    /// then turn 90 degrees clockwise 4.
    pub transform: u32,
    /// Where it lies on the display, in pixels.
    pub frame: [i32; 4],
    /// The part of the buffer that fills `frame`, in buffer pixels.
    pub crop: [f32; 4],
    /// A [`layer::COLOR`] layer's red, green, blue and alpha.
    pub color: [f32; 4],
    /// The plane alpha.
    pub alpha: f32,
    /// `BlendMode`: none 1, premultiplied 2, coverage 3.
    pub blend: u32,
    /// Its visible region: `visible_count` rectangles of the frame's,
    /// from `visible_first`.
    pub visible_first: u32,
    pub visible_count: u32,
    /// In: a sync_file fd that signals when the buffer is ready, or
    /// -1. The caller keeps it.
    pub acquire: i32,
    /// One of [`owner`], and the task of [`owner::TASK`].
    pub owner: u32,
    pub task: i32,
    pub _reserved: u32,
}

/// Argument block of [`FN_LAYERS`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layers {
    /// Guest array of `count` [`Layer`]s, bottom first.
    pub layers: u64,
    pub count: u32,
    /// Rectangles of the layers' visible regions.
    pub rect_count: u32,
    /// Guest array of `rect_count` `[i32; 4]`.
    pub rects: u64,
    /// The client target, an imported buffer, when a layer is
    /// [`layer::CLIENT`]; else 0.
    pub client_target: u64,
    /// The client target's acquire fence, or -1. The caller keeps it.
    pub client_acquire: i32,
    /// Out: the present fence, as [`Present::present`].
    pub present: i32,
}

/// Argument block of [`FN_SET_VSYNC`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SetVsync {
    pub enabled: u32,
}

/// [`Event::kind`] values.
pub mod event {
    /// A vsync: [`super::Event::timestamp_ns`] is when it happened and
    /// [`super::Event::period_ns`] the time to the next one.
    pub const VSYNC: u32 = 1;
    /// The server has stopped this connection's vsyncs: no
    /// [`VSYNC`] record follows it until they are started again.
    pub const VSYNC_STOPPED: u32 = 2;
}

/// A record read from the fd [`FN_CONNECT`] returns. Times are the
/// guest's `CLOCK_MONOTONIC`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Event {
    /// One of [`event`].
    pub kind: u32,
    pub _reserved: u32,
    pub timestamp_ns: i64,
    pub period_ns: i64,
    /// When the server sent the record.
    pub sent_ns: i64,
}

/// [`Windows::mode`] values: how the display server shows the display.
pub mod mode {
    /// One window showing the whole display.
    pub const DEVICE: u32 = 1;
    /// One window per task: the display is congruent with the Mac's
    /// main screen, and each task's window shows its part of it.
    pub const WINDOWS: u32 = 2;
    /// A fixed-size display without windows or native UI surfaces.
    pub const HEADLESS: u32 = 3;
}

/// Argument block of [`FN_WINDOWS`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Windows {
    /// Out: one of [`mode`].
    pub mode: u32,
    pub _reserved: u32,
}

/// [`Window::op`] values. The guest reports tasks; the server asks for
/// changes. Bounds are the task's, in display pixels.
pub mod window {
    /// Guest: a task that gets a window, new or changed:
    /// [`super::Window::bounds`] and [`super::Window::windowing_mode`].
    /// It also answers [`SET_WINDOWING_MODE`], refused or not.
    pub const TASK: u32 = 1;
    /// Guest: the task's title (its `TaskDescription` label), in
    /// [`super::Window::text`].
    pub const TITLE: u32 = 2;
    /// Guest: the task's package, in [`super::Window::text`].
    pub const PACKAGE: u32 = 3;
    /// Guest: the task is now the top (focused) one.
    pub const FRONT: u32 = 4;
    /// Guest: the task is gone.
    pub const REMOVED: u32 = 5;
    /// Guest: the task went behind the others (Back on its root
    /// activity moves it to the back).
    pub const MOVED_TO_BACK: u32 = 6;
    /// Guest: the activity the task was started with,
    /// `package/class`, in [`super::Window::text`].
    pub const ACTIVITY: u32 = 7;
    /// Guest: an activity of the task asked for an orientation
    /// (`setRequestedOrientation`), [`super::Window::orientation`].
    pub const ORIENTATION: u32 = 8;
    /// Guest: the task's app went home (the desktop came to the front
    /// while the task was in front): the app's windows hide, as Cmd+H
    /// hides a Mac app's.
    pub const HIDE: u32 = 9;
    /// Guest: the launch of `package/class` in [`super::Window::text`]
    /// the server asked for ([`LAUNCH`]) has drawn its first frame, or
    /// ended without one.
    pub const DRAWN: u32 = 10;
    /// Guest: the task is in picture-in-picture: its window floats
    /// above the others, on every space, keeping its proportions.
    pub const PINNED: u32 = 11;
    /// Guest: the task left picture-in-picture.
    pub const UNPINNED: u32 = 12;
    /// Guest: the task description's ARGB primary and background
    /// colors. Zero means unset; an update may clear both.
    pub const COLORS: u32 = 13;
    /// Host: WCT reorder to bottom, preserving the window's visibility.
    pub const REORDER_TO_BACK: u32 = 14;
    /// Server: move or resize the task to [`super::Window::bounds`].
    pub const SET_BOUNDS: u32 = 16;
    /// Server: make the task the top (focused) one.
    pub const FOCUS: u32 = 17;
    /// Server: remove the task, as closing its window does.
    pub const CLOSE: u32 = 18;
    /// Server: start the launcher activity `package/class` in
    /// [`super::Window::text`], in a new task (or bring its task to the
    /// front).
    pub const LAUNCH: u32 = 19;
    /// Server: expand a picture-in-picture task to its normal window.
    pub const EXPAND_PIP: u32 = 20;
    /// Server: the user put the task's window into or out of the Mac's
    /// full screen: give the task windowing mode
    /// [`super::Window::windowing_mode`], fullscreen or freeform.
    pub const SET_WINDOWING_MODE: u32 = 21;
}

/// [`Window::windowing_mode`] values the server reads: the task's
/// `WindowConfiguration` windowing mode.
pub mod windowing_mode {
    /// The bridge does not say: the window never takes the full screen.
    pub const UNDEFINED: i32 = 0;
    /// The task's window is in the Mac's full screen, a space of its own.
    pub const FULLSCREEN: i32 = 1;
    pub const FREEFORM: i32 = 5;
}

/// [`Window::orientation`] values.
pub mod orientation {
    /// Any: the window has the user's proportions.
    pub const ANY: u32 = 0;
    pub const LANDSCAPE: u32 = 1;
    pub const PORTRAIT: u32 = 2;
}

/// A record on the connection [`FN_WINDOWS`] returns.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// One of [`window`].
    pub op: u32,
    pub task: i32,
    /// Left, top, right, bottom.
    pub bounds: [i32; 4],
    /// The task's windowing mode ([`windowing_mode`]), with
    /// [`window::TASK`] and [`window::SET_WINDOWING_MODE`].
    pub windowing_mode: i32,
    /// One of [`orientation`], with [`window::ORIENTATION`].
    pub orientation: u32,
    /// Task description colors, with [`window::COLORS`].
    pub primary_color: u32,
    pub background_color: u32,
    /// UTF-8, NUL-padded (cut at a character boundary).
    pub text: [u8; 224],
}

impl Default for Window {
    fn default() -> Self {
        Window {
            op: 0,
            task: 0,
            bounds: [0; 4],
            windowing_mode: 0,
            orientation: 0,
            primary_color: 0,
            background_color: 0,
            text: [0; 224],
        }
    }
}

impl Window {
    /// A record of `op` for `task` carrying `text`.
    pub fn with_text(op: u32, task: i32, text: &str) -> Window {
        let mut w = Window {
            op,
            task,
            ..Default::default()
        };
        let mut n = text.len().min(w.text.len());
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        w.text[..n].copy_from_slice(&text.as_bytes()[..n]);
        w
    }

    /// [`Window::text`] up to its padding.
    pub fn text(&self) -> &str {
        let n = self
            .text
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.text.len());
        core::str::from_utf8(&self.text[..n]).unwrap_or("")
    }
}

const _: () = assert!(core::mem::size_of::<Connect>() == 32);
const _: () = assert!(core::mem::size_of::<Windows>() == 8);
const _: () = assert!(core::mem::size_of::<Window>() == 264);
const _: () = assert!(core::mem::size_of::<Import>() == 40);
const _: () = assert!(core::mem::size_of::<Layer>() == 104);
const _: () = assert!(core::mem::size_of::<Layers>() == 40);
const _: () = assert!(core::mem::size_of::<Buffer>() == 8);
const _: () = assert!(core::mem::size_of::<Present>() == 16);
const _: () = assert!(core::mem::size_of::<SetVsync>() == 4);
const _: () = assert!(core::mem::size_of::<Event>() == 32);
