//! Start on first create. The endpoint's kernel peer selects the original
//! broker after fork, host exec, or receipt by an unrelated runner.
use crate::errno::{EBADF, EIO};
use aim_binder_host::client::Client;
use std::sync::Mutex;
static OWNER: Mutex<Option<(u32, u32)>> = Mutex::new(None);

fn connect(pid: u32) -> Option<Client> {
    Client::connect(&format!("dev.aim.memfd.{pid}"))
}

fn launch() -> Result<Client, i32> {
    use std::process::{Command, Stdio};
    let mut owner = OWNER.lock().unwrap();
    let me = std::process::id();
    if let Some((parent, pid)) = *owner
        && parent == me
        && let Some(client) = connect(pid)
    {
        return Ok(client);
    }
    let mut command = Command::new(std::env::current_exe().map_err(|_| EIO)?);
    #[cfg(not(test))]
    command.arg("--memfd-broker");
    #[cfg(test)]
    command.args([
        "--ignored",
        "--exact",
        "sys::memfd::standalone::broker_process",
    ]);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| EIO)?;
    for _ in 0..5000 {
        if let Some(client) = connect(child.id()) {
            *owner = Some((me, child.id()));
            return Ok(client);
        }
        if child.try_wait().map_err(|_| EIO)?.is_some() {
            return Err(EIO);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(EIO)
}

pub(in crate::sys) fn call<T>(
    fd: Option<i32>,
    f: impl FnOnce(&Client) -> Result<T, i32>,
) -> Result<T, i32> {
    let client = if let Some(fd) = fd {
        let mut pid = 0u32;
        let mut n = size_of::<u32>() as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut n,
            )
        } != 0
            || pid == 0
        {
            return Err(EBADF);
        }
        connect(pid).ok_or(EBADF)?
    } else {
        launch()?
    };
    let result = f(&client);
    client.release_service();
    result
}

#[test]
#[ignore = "subprocess for standalone memfd tests"]
fn broker_process() {
    if !std::env::args().any(|arg| arg == "sys::memfd::standalone::broker_process") {
        return;
    }
    aim_storage::inherited::close_above_stdio();
    aim_binder_host::memfd::serve_standalone().unwrap();
}
