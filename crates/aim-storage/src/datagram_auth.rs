//! Private native datagram endpoints. Init derives a sender key from credentials
//! checked on a Darwin stream. The boot key never goes to a guest process.
use crate::process_namespace::{ProcessIdentity, mount_namespace_of};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

pub const ENDPOINT: &str = "datagram-endpoint";
pub const ISSUER: &str = "datagram-issuer";
pub type Key = [u8; 32];
pub const TAG: usize = 32;

fn mac(key: &Key, data: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(data);
    mac
}

pub fn derive(boot: &Key, credentials: &[u8; 12]) -> Key {
    mac(boot, credentials).finalize().into_bytes().into()
}

pub fn sign(sender: &Key, payload: &[u8]) -> [u8; TAG] {
    mac(sender, payload).finalize().into_bytes().into()
}

pub fn verify<'a>(boot: &Key, packet: &'a [u8]) -> Option<&'a [u8]> {
    let (frame, tag) = packet.split_at_checked(packet.len().checked_sub(TAG)?)?;
    let credentials = frame.get(4..16)?.try_into().ok()?;
    mac(&derive(boot, credentials), &frame[16..])
        .verify_slice(tag)
        .ok()?;
    Some(frame)
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

pub fn peer_pid(stream: &UnixStream) -> io::Result<i32> {
    let (mut uid, mut gid, mut pid) = (0, 0, 0i32);
    let mut len = size_of_val(&pid) as libc::socklen_t;
    // SAFETY: the stream is connected and the outputs have the requested types.
    unsafe {
        if libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0
            || libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut len,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if uid != libc::geteuid() || pid <= 0 {
            return Err(denied());
        }
    }
    Ok(pid)
}

/// Resolve the peer in this boot's process table, checking PID reuse around
/// the locked read. Missing fields must never imply root.
pub fn credentials(table: &Path, pid: i32) -> io::Result<(u32, u32)> {
    let process = ProcessIdentity::running_strict(pid)?;
    mount_namespace_of(table, process)?;
    let file = std::fs::File::open(table.join(pid.to_string()))?;
    file.lock_shared()?;
    let mut text = String::new();
    (&file).read_to_string(&mut text)?;
    if !process.is_live() {
        return Err(denied());
    }
    effective_ids(&text)
}

fn effective_ids(text: &str) -> io::Result<(u32, u32)> {
    let mut ids = [None; 4];
    for line in text.lines() {
        let Some((key, value)) = line.split_once('\t') else {
            continue;
        };
        let idx = match key {
            "uid" => 0,
            "gid" => 1,
            "euid" => 2,
            "egid" => 3,
            _ => continue,
        };
        if ids[idx]
            .replace(value.parse().map_err(|_| denied())?)
            .is_some()
        {
            return Err(denied());
        }
    }
    let [Some(uid), Some(gid), euid, egid] = ids else {
        return Err(denied());
    };
    Ok((euid.unwrap_or(uid), egid.unwrap_or(gid)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binds_record_to_issuer_and_effective_ids() {
        let key = [9; 32];
        let mut frame = b"LXCRabcdefghijklmessage".to_vec();
        let sender = derive(&key, frame[4..16].try_into().unwrap());
        let tag = sign(&sender, &frame[16..]);
        assert!(verify(&key, &frame).is_none());
        frame.extend_from_slice(&tag);
        assert_eq!(verify(&key, &frame).unwrap(), &frame[..23]);
        assert!(verify(&[8; 32], &frame).is_none());
        for i in 4..frame.len() {
            frame[i] ^= 1;
            assert!(verify(&key, &frame).is_none());
            frame[i] ^= 1;
        }
    }

    #[test]
    fn identity_does_not_default_to_root() {
        assert_eq!(
            effective_ids("uid\t0\ngid\t1000\neuid\t12345\negid\t222").unwrap(),
            (12345, 222)
        );
        for text in [
            "",
            "gid\t1",
            "uid\t1\ngid\t2\neuid\tbad",
            "uid\t1\nuid\t0\ngid\t2",
        ] {
            assert!(effective_ids(text).is_err());
        }
    }
}
