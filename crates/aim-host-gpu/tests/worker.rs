//! Exercise the real daemon's process and worker boundaries without loading
//! ANGLE into the test process.
#[path = "../../../tools/gpu-study/shared.rs"]
mod shared;
#[path = "../../../tools/gpu-study/wire.rs"]
mod wire;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use wire::{BUFFER_SUB, EGL_ERROR, SESSION, UPLOAD_REGION, WORKER_READY};

fn connect(path: &Path) -> UnixStream {
    let mut control = UnixStream::connect(path).unwrap();
    control
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    control.write_all(&[SESSION]).unwrap();
    let mut ack = [0];
    control.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [SESSION]);
    control
}

fn worker(mut control: &UnixStream) -> UnixStream {
    let (mut link, remote) = UnixStream::pair().unwrap();
    link.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    aim_host_display::wire::send(control.as_fd(), &[1], Some(remote.as_raw_fd())).unwrap();
    let mut ack = [0];
    control.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [WORKER_READY]);
    link.write_all(&[EGL_ERROR]).unwrap();
    let mut reply = [0; 4];
    link.read_exact(&mut reply).unwrap();
    assert_eq!(u32::from_le_bytes(reply), 0x3000);
    link
}

fn partial(control: &UnixStream) -> UnixStream {
    let mut link = worker(control);
    link.write_all(&[BUFFER_SUB]).unwrap();
    for word in [0x8892u32, 0, 65536] {
        link.write_all(&word.to_le_bytes()).unwrap();
    }
    link.write_all(&[1; 4096]).unwrap();
    link
}

#[test]
fn interrupted_upload() {
    if std::env::args_os().any(|s| s == "interrupted-upload-client") {
        let control = connect(Path::new("gpu.sock"));
        // A second worker dies while filling an unpublished texture. The
        // renderer has the mapping but must never see a partial command.
        let mut texture = worker(&control);
        texture.write_all(&[UPLOAD_REGION]).unwrap();
        let mut name = [0; 28];
        texture.read_exact(&mut name).unwrap();
        let region = shared::Mapping::open(&name, false, true).unwrap();
        texture.write_all(&[UPLOAD_REGION]).unwrap();
        // SAFETY: the first page of this client's writable upload region.
        unsafe { region.ptr().write_bytes(1, 4096) };
        let _link = partial(&control);
        // SAFETY: terminate this isolated test client while its upload is live.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGKILL) }, 0);
        unreachable!();
    }
    let Some(daemon) = aim_paths::input(aim_paths::gpu_daemon().join("daemon"), "gpu-daemon")
    else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("aim-worker-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("gpu.sock");
    let mut server = Command::new(daemon)
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "ready\n");

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "interrupted_upload",
            "--skip",
            "interrupted-upload-client",
        ])
        .current_dir(&dir)
        .spawn()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));

    let control = connect(&path);
    let mut broken = partial(&control);
    broken.shutdown(Shutdown::Write).unwrap();
    assert_eq!(broken.read(&mut [0]).unwrap(), 0);
    // Trigger worker reaping, then attach again on the same control socket.
    drop(worker(&control));
    drop(worker(&control));
    drop(control);
    let output = server.wait_with_output().unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(
        output.status.success() && !log.contains("panicked"),
        "{log}"
    );
    assert_eq!(log.matches("GPU worker cancelled:").count(), 1, "{log}");
    assert_eq!(log.matches("GPU session failed:").count(), 1, "{log}");
    assert!(
        log.contains(&format!(
            "GPU worker cancelled: pid={} SIGKILL op={BUFFER_SUB} ",
            child.id()
        )),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "GPU session failed: pid={} op={BUFFER_SUB} ",
            std::process::id()
        )),
        "{log}"
    );
}
