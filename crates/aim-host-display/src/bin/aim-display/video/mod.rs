//! An opt-in local consumer of actual presents. The present lock orders
//! cold-start/keyframe snapshots with new frames. No clock generates frames.
use crate::objc::{Id, release};
use crate::{Display, Shown, vsync};
use aim_host_display::layers::Rect;
use aim_host_display::unixsock;
use aim_hostcall::display::Connect;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[link(name = "VideoToolbox", kind = "framework")]
#[link(name = "CoreMedia", kind = "framework")]
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn aim_video_create(
        device: Id,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        socket: i32,
        status: *mut i32,
    ) -> Id;
    fn aim_video_close(encoder: Id);
    fn aim_video_acquire(encoder: Id, texture: *mut Id) -> Id;
    fn aim_video_finish(frame: Id, pts: i64, force_key: bool, rendered: bool);
}

// Allow a client to open its replacement session before closing the old one.
const SLOTS: usize = 2;
pub type Frames = [Option<Frame>; SLOTS];
pub const NONE: Frames = [None, None];

pub struct Frame {
    handle: Id,
    pub texture: Id,
    pub crop: Option<Rect>,
    pts: i64,
    key: bool,
}

impl Frame {
    pub fn finish(&self, rendered: bool) {
        // SAFETY: Metal finished writing this live lease; the encoder retains it.
        unsafe { aim_video_finish(self.handle, self.pts, self.key, rendered) };
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        release(self.handle);
    }
}

struct Config {
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    interval_us: i64,
}

impl Config {
    fn read(socket: &mut UnixStream, source: &Connect) -> io::Result<Self> {
        let mut request = [0; 20];
        socket.read_exact(&mut request)?;
        let word = |at| u32::from_be_bytes(request[at..at + 4].try_into().unwrap());
        let (max_size, max_fps, bitrate) = (word(8), word(12), word(16));
        if &request[..4] != b"AIMV"
            || word(4) != 1
            || max_size == 1
            || max_fps > 1000
            || bitrate > i32::MAX as u32
        {
            return Err(io::Error::other("invalid AIMV v1 request"));
        }
        if source.width < 2 || source.height < 2 {
            return Err(io::Error::other("display too small for 4:2:0 video"));
        }
        let long = source.width.max(source.height);
        let size = if max_size == 0 {
            long
        } else {
            max_size.min(long)
        };
        let scale = |v| ((u64::from(v) * u64::from(size) / u64::from(long)) as u32 & !1).max(2);
        let (width, height) = (scale(source.width), scale(source.height));
        if width.max(height) > 16_384 {
            return Err(io::Error::other("video dimensions exceed scrcpy v4 limits"));
        }
        let refresh = (1e9 / source.vsync_period_ns.max(1) as f64)
            .round()
            .clamp(1., 1000.) as u32;
        let fps = if max_fps == 0 {
            refresh
        } else {
            refresh.min(max_fps)
        };
        let bitrate = if bitrate == 0 {
            (u64::from(width) * u64::from(height) * u64::from(fps) / 8).clamp(500_000, 80_000_000)
                as u32
        } else {
            bitrate
        };
        Ok(Self {
            width,
            height,
            fps,
            bitrate,
            interval_us: if max_fps == 0 {
                0
            } else {
                1_000_000 / i64::from(max_fps)
            },
        })
    }

    fn announce(&self, socket: &mut UnixStream) -> io::Result<()> {
        let mut head = [0; 81];
        head[1..12].copy_from_slice(b"AIM display");
        head[65..69].copy_from_slice(b"h264");
        head[69..73].copy_from_slice(&0x8000_0000u32.to_be_bytes());
        head[73..77].copy_from_slice(&self.width.to_be_bytes());
        head[77..81].copy_from_slice(&self.height.to_be_bytes());
        socket.write_all(&head)
    }
}

struct Subscriber {
    encoder: Id,
    config: Config,
    next: i64,
    last_pts: i64,
    needs_key: bool,
}

// SAFETY: access is serialized by its slot; the native queues own their leases.
unsafe impl Send for Subscriber {}

impl Subscriber {
    fn new(device: Id, config: Config, stream: &UnixStream) -> io::Result<Self> {
        if device.is_null() {
            return Err(io::Error::other("streaming requires a Metal compositor"));
        }
        let fd = stream.try_clone()?.into_raw_fd();
        let mut status = 0;
        // SAFETY: the SDK bridge takes fd on every path and retains its own resources.
        let encoder = unsafe {
            aim_video_create(
                device,
                config.width,
                config.height,
                config.fps,
                config.bitrate,
                fd,
                &mut status,
            )
        };
        if encoder.is_null() {
            return Err(io::Error::other(format!("VideoToolbox setup: {status}")));
        }
        Ok(Self {
            encoder,
            config,
            next: 0,
            last_pts: 0,
            needs_key: true,
        })
    }

    fn frame(&mut self, now: i64, crop: Option<Rect>) -> Option<Frame> {
        let period = self.config.interval_us;
        let tolerance = (period / 8).min(1000);
        if !self.needs_key && now + tolerance < self.next {
            return None;
        }
        let mut texture = std::ptr::null_mut();
        // SAFETY: the encoder stays in this slot while acquiring. The returned
        // frame owns both the pixel buffer and the Metal texture until dropped.
        let handle = unsafe { aim_video_acquire(self.encoder, &mut texture) };
        if handle.is_null() {
            return None;
        }
        self.next = if self.needs_key {
            now + period
        } else {
            // Keep the cadence through normal present jitter. A pause starts a new period.
            (self.next + period).max(now + period - tolerance)
        };
        self.last_pts = now.max(self.last_pts + 1);
        Some(Frame {
            handle,
            texture,
            crop,
            pts: self.last_pts,
            key: std::mem::take(&mut self.needs_key),
        })
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        // SAFETY: called by the connection thread outside the display locks.
        unsafe { aim_video_close(self.encoder) };
    }
}

#[derive(Default)]
pub struct Subscriptions {
    active: AtomicUsize,
    slots: [Mutex<Option<Subscriber>>; SLOTS],
    reserved: [AtomicBool; SLOTS],
}

impl Subscriptions {
    pub fn frames(&self, crop: Option<Rect>) -> Frames {
        let mask = self.active.load(Ordering::Acquire);
        if mask == 0 {
            return NONE;
        }
        let now = vsync::monotonic_ns() / 1000;
        std::array::from_fn(|i| {
            if mask & (1 << i) == 0 {
                return None;
            }
            self.slots[i].lock().unwrap().as_mut()?.frame(now, crop)
        })
    }

    fn seed(&self, display: &Display, slot: usize) -> bool {
        let last = display.last.lock().unwrap();
        let Some(shown) = last.as_ref() else {
            return true;
        };
        let mut entry = self.slots[slot].lock().unwrap();
        let sub = entry.as_mut().unwrap();
        if !sub.needs_key {
            return true;
        }
        let crop = match shown {
            Shown::Layers(_) => Some(display.display_area()),
            Shown::Buffer(_) => None,
        };
        let Some(frame) = sub.frame(vsync::monotonic_ns() / 1000, crop) else {
            return false;
        };
        drop(entry);
        let mut frames = NONE;
        frames[slot] = Some(frame);
        match shown {
            Shown::Buffer(t) => {
                display.renderer.present(Some(t), &[], None, frames);
            }
            Shown::Layers(f) => {
                display.renderer.compose(f, &[], None, frames);
            }
        }
        true
    }

    fn request_key(&self, display: &Display, slot: usize) -> io::Result<()> {
        self.slots[slot].lock().unwrap().as_mut().unwrap().needs_key = true;
        // A slow socket may own every credit when a stationary viewer asks.
        // Retry only that request; a real present may satisfy it in between.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.seed(display, slot) {
            if Instant::now() >= deadline {
                return Err(io::Error::other("keyframe timed out under backpressure"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn serve(&self, display: &Display, slot: usize, mut stream: UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let config = Config::read(&mut stream, &display.info)?;
        let sub = Subscriber::new(display.renderer.device(), config, &stream)?;
        sub.config.announce(&mut stream)?;
        stream.set_read_timeout(None)?;
        eprintln!(
            "aim-display: video {}x{} H.264 hardware, {} bps, subscriber {}",
            sub.config.width,
            sub.config.height,
            sub.config.bitrate,
            slot + 1
        );
        *self.slots[slot].lock().unwrap() = Some(sub);
        self.active.fetch_or(1 << slot, Ordering::Release);
        let result = (|| {
            // needs_key was set at creation. Don't re-arm if a present won the race.
            if !self.seed(display, slot) {
                self.request_key(display, slot)?;
            }
            let mut controls = [0; 64];
            loop {
                let n = stream.read(&mut controls)?;
                if n == 0 {
                    return Ok(());
                }
                if controls[..n].iter().any(|&v| v != 17) {
                    return Err(io::Error::other("unknown AIMV control"));
                }
                self.request_key(display, slot)?;
            }
        })();
        // A submit holds the present lock until its GPU work is complete and
        // its VT work is queued. Retire only this subscriber, then drain it.
        self.active.fetch_and(!(1 << slot), Ordering::Release);
        let removed = {
            let _present = display.last.lock().unwrap();
            self.slots[slot].lock().unwrap().take()
        };
        drop(removed);
        result
    }
}

static SOCKET: OnceLock<(PathBuf, u64)> = OnceLock::new();

pub fn start(display: &'static Display, path: &Path) -> io::Result<()> {
    let path = PathBuf::from({
        let mut name = path.as_os_str().to_owned();
        name.push(".h264");
        name
    });
    let uid = unsafe { libc::geteuid() };
    if let Ok(meta) = path.symlink_metadata()
        && (!meta.file_type().is_socket() || meta.uid() != uid || unixsock::connect(&path).is_ok())
    {
        return Err(io::Error::other(format!(
            "video socket path is in use: {}",
            path.display()
        )));
    }
    let listener = unixsock::listen(&path, SLOTS as i32)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let ino = path.symlink_metadata()?.ino();
    let _ = SOCKET.set((path, ino));
    let video = display.video.get_or_init(Subscriptions::default);
    std::thread::Builder::new()
        .name("video-listener".into())
        .spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { break };
                let (mut peer, mut group) = (0, 0);
                if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut peer, &mut group) } != 0
                    || peer != uid
                {
                    continue;
                }
                let Some(i) = video.reserved.iter().position(|v| {
                    v.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                }) else {
                    continue;
                };
                if let Err(e) = std::thread::Builder::new()
                    .name("video-client".into())
                    .spawn(move || {
                        if let Err(e) = video.serve(display, i, stream) {
                            eprintln!("aim-display: video: {e}");
                        }
                        video.reserved[i].store(false, Ordering::Release);
                    })
                {
                    video.reserved[i].store(false, Ordering::Release);
                    eprintln!("aim-display: video client: {e}");
                }
            }
        })?;
    Ok(())
}

pub fn unlink() {
    if let Some((path, ino)) = SOCKET.get()
        && path.symlink_metadata().is_ok_and(|m| m.ino() == *ino)
    {
        let _ = std::fs::remove_file(path);
    }
}
