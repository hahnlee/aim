//! Exercise the real Metal compositor and hardware codec over their public
//! process/socket boundaries, including an overlapped subscriber handover.
use aim_host_display::{layers, unixsock, wire};
use aim_hostcall::display::{Import, Layer, layer};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const WIDTH: u32 = 128;
const HEIGHT: u32 = 64;
const CONFIG: u64 = 1 << 62;
const KEY: u64 = 1 << 61;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn present(composer: &UnixStream, request: wire::Request, layers: &[Layer]) {
    let (fence, writer) = aim_sync_file::pair().unwrap();
    wire::send(
        composer.as_fd(),
        wire::bytes(&request),
        Some(writer.as_raw_fd()),
    )
    .unwrap();
    writer.sent();
    if request.op == wire::OP_LAYERS {
        wire::send(composer.as_fd(), &layers::encode(layers, &[]), None).unwrap();
    }
    assert!(
        aim_sync_file::wait(fence.as_fd(), 2000),
        "compositor did not release its input"
    );
}

struct Client {
    socket: UnixStream,
    last_pts: u64,
}

impl Client {
    fn connect(path: &Path, max_size: u32, max_fps: u32) -> Self {
        let mut socket = unixsock::connect(path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket.write_all(b"AIMV").unwrap();
        for word in [1, max_size, max_fps, 4_000_000] {
            socket.write_all(&word.to_be_bytes()).unwrap();
        }
        let mut head = [0; 81];
        socket.read_exact(&mut head).unwrap();
        assert_eq!(head[0], 0);
        assert_eq!(&head[65..73], b"h264\x80\0\0\0");
        let width = if max_size == 0 { WIDTH } else { max_size };
        assert_eq!(u32::from_be_bytes(head[73..77].try_into().unwrap()), width);
        assert_eq!(
            u32::from_be_bytes(head[77..81].try_into().unwrap()),
            width / 2
        );
        Self {
            socket,
            last_pts: 0,
        }
    }

    fn packet(&mut self) -> (u64, Vec<u8>) {
        let mut head = [0; 12];
        self.socket.read_exact(&mut head).unwrap();
        let flags = u64::from_be_bytes(head[..8].try_into().unwrap());
        let size = u32::from_be_bytes(head[8..].try_into().unwrap());
        assert!((1..=16 * 1024 * 1024).contains(&size));
        let mut bytes = vec![0; size as usize];
        self.socket.read_exact(&mut bytes).unwrap();
        assert!(bytes.starts_with(&[0, 0, 0, 1]));
        if flags & CONFIG == 0 {
            let pts = flags & (KEY - 1);
            assert!(pts > self.last_pts);
            self.last_pts = pts;
        }
        (flags, bytes)
    }

    fn key(&mut self) -> Vec<u8> {
        let (flags, mut config) = self.packet();
        assert_eq!(flags, CONFIG);
        let kinds = |bytes: &[u8]| {
            bytes
                .windows(5)
                .filter(|w| w[..4] == [0, 0, 0, 1])
                .map(|w| w[4] & 31)
                .collect::<Vec<_>>()
        };
        let parameters = kinds(&config);
        assert!(
            parameters.contains(&7) && parameters.contains(&8),
            "missing SPS/PPS"
        );
        let (flags, bytes) = self.packet();
        assert_ne!(flags & KEY, 0);
        assert!(
            kinds(&bytes).contains(&5),
            "keyframe is missing an IDR slice"
        );
        config.extend(bytes);
        config
    }

    fn request_key(&mut self) -> Vec<u8> {
        self.socket.write_all(&[17]).unwrap();
        self.key()
    }

    fn idle(&self) {
        let mut fd = libc::pollfd {
            fd: self.socket.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut fd, 1, 100) },
            0,
            "data or EOF on a static screen"
        );
    }
}

// Use an independent decoder for the encoded pixels. The wire/VT assertions
// above run on every supported machine, including hosts without FFmpeg.
fn check_colors(h264: &[u8], width: usize, left: [u8; 3], right: [u8; 3]) {
    let child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "h264",
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn();
    let mut child = match child {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            aim_paths::skip("ffmpeg for the independent H.264 pixel check");
            return;
        }
        result => result.unwrap(),
    };
    child.stdin.take().unwrap().write_all(h264).unwrap();
    let decoded = child.wait_with_output().unwrap();
    assert!(decoded.status.success());
    assert_eq!(decoded.stdout.len(), width * (width / 2) * 3);
    for (x, expected) in [(width / 4, left), (width * 3 / 4, right)] {
        let start = ((width / 4) * width + x) * 3;
        let actual = &decoded.stdout[start..start + 3];
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(&a, e)| a.abs_diff(e) <= 8),
            "decoded {actual:?}, expected {expected:?}"
        );
    }
}

#[test]
fn hardware_stream_follows_buffers_layers_and_subscription_lifetime() {
    let tmp = aim_paths::Scratch::new("aim-video");
    let display = tmp.join("s");
    let video = tmp.join("s.h264");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_aim-display"))
            .args([
                "--mode",
                "headless",
                "--size",
                "128x64",
                "--refresh-rate",
                "120",
                "--socket",
            ])
            .arg(&display)
            .arg("--video-stream")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut banner = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut banner)
        .unwrap();
    assert!(banner.contains("headless 128x64"), "{banner}");
    assert!(
        banner.contains(&format!("vsync {} ns", 1_000_000_000 / 120)),
        "{banner}"
    );
    assert_eq!(
        video.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let composer = unixsock::connect(&display).unwrap();

    let mut graphics = std::fs::File::create_new(tmp.join("buffer")).unwrap();
    for _ in 0..HEIGHT {
        for x in 0..WIDTH {
            let rgba = if x < WIDTH / 2 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            graphics.write_all(&rgba).unwrap();
        }
    }
    let import = Import {
        format: 1,
        width: WIDTH,
        height: HEIGHT,
        stride_bytes: WIDTH * 4,
        id: 8,
        length: u64::from(WIDTH * HEIGHT * 4),
        ..Default::default()
    };
    let load = wire::Request {
        op: wire::OP_IMPORT,
        id: import.id,
        import,
        ..Default::default()
    };
    wire::send(
        composer.as_fd(),
        wire::bytes(&load),
        Some(graphics.as_raw_fd()),
    )
    .unwrap();
    present(
        &composer,
        wire::Request {
            op: wire::OP_PRESENT,
            id: import.id,
            ..Default::default()
        },
        &[],
    );

    let mut native = Client::connect(&video, 0, 0);
    check_colors(&native.key(), 128, [255, 0, 0], [0, 0, 255]);
    native.idle();
    let mut small = Client::connect(&video, 64, 15);
    check_colors(&small.key(), 64, [255, 0, 0], [0, 0, 255]);
    check_colors(&native.request_key(), 128, [255, 0, 0], [0, 0, 255]);
    drop(native);
    small.idle();

    let full = Layer {
        kind: layer::COLOR,
        frame: [0, 0, 128, 64],
        color: [0., 1., 0., 1.],
        alpha: 1.,
        acquire: -1,
        id: 1,
        ..Default::default()
    };
    let right = Layer {
        frame: [64, 0, 128, 64],
        color: [1., 1., 0., 1.],
        id: 2,
        ..full
    };
    present(
        &composer,
        wire::Request {
            op: wire::OP_LAYERS,
            ..Default::default()
        },
        &[full, right],
    );
    let (flags, _) = small.packet();
    assert_eq!(flags & (CONFIG | KEY), 0);
    check_colors(&small.request_key(), 64, [0, 255, 0], [255, 255, 0]);
    drop(small);

    // Reconnect on a stationary, layer-composed screen. A different size
    // exercises the full-display crop rather than cropping to the encoder size.
    let mut reconnected = Client::connect(&video, 96, 60);
    check_colors(&reconnected.key(), 96, [0, 255, 0], [255, 255, 0]);
    reconnected.idle();
    drop(reconnected);
    unsafe { libc::kill(server.0.id() as i32, libc::SIGTERM) };
    assert!(server.0.wait().unwrap().success());
    assert!(!video.exists());
}
