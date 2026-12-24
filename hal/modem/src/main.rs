//! `modem.aim`: the modem the original ranchu radio HAL talks to
//! (docs/vendor-hals.md, "Radio"). The emulator has it behind a virtio port
//! whose path is `vendor.qemu.vport.modem`; here the port is a pty.

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};

use modem_core::Modem;

const PORT_PROPERTY: &CStr = c"vendor.qemu.vport.modem";

unsafe extern "C" {
    fn __system_property_set(name: *const libc::c_char, value: *const libc::c_char) -> libc::c_int;
}

fn main() {
    daemon_log::init("modem.aim");
    let error = run().unwrap_err();
    log::error!("{error}");
    std::process::exit(1);
}

fn run() -> io::Result<std::convert::Infallible> {
    // The port side stays open here, so the modem reads no hang-up while the
    // HAL restarts.
    let (mut modem_side, _port) = open_port()?;
    let mut modem = Modem::default();
    let mut buf = [0; 512];
    loop {
        let n = modem_side.read(&mut buf)?;
        modem_side.write_all(&modem.receive(&buf[..n]))?;
    }
}

/// A raw pty, with its port side's path published for the HAL.
fn open_port() -> io::Result<(File, OwnedFd)> {
    let (mut modem_side, mut port) = (-1, -1);
    let mut path = [0; 64];
    // SAFETY: out-pointers to locals; `path` holds "/dev/pts/<n>".
    unsafe {
        let mut raw = std::mem::zeroed();
        libc::cfmakeraw(&mut raw);
        // A raw port still needs its reads to wait for a byte.
        raw.c_cflag |= libc::CREAD;
        raw.c_cc[libc::VMIN] = 1;
        check(libc::openpty(
            &mut modem_side,
            &mut port,
            path.as_mut_ptr(),
            &raw,
            std::ptr::null(),
        ))?;
        let fds = (File::from_raw_fd(modem_side), OwnedFd::from_raw_fd(port));
        check(__system_property_set(PORT_PROPERTY.as_ptr(), path.as_ptr()))?;
        Ok(fds)
    }
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
