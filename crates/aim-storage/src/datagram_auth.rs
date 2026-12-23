//! Private native datagram endpoints. Init derives a sender key from credentials
//! checked on a Darwin stream. The boot key never goes to a guest process.
use crate::process_namespace::{ProcessIdentity, mount_namespace_of};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

pub const ENDPOINT: &str = "datagram-endpoint";
pub const ISSUER: &str = "datagram-issuer";
pub type Key = [u8; 32];
pub const TAG: usize = 32;

/// What every guest AF_UNIX datagram socket's host receive buffer has over
/// the SO_RCVBUF the guest sees. Linux charges a datagram to its sender and
/// ignores the receiver's SO_RCVBUF; Darwin's receiver must have room, and
/// this holds the largest datagram an unforced SO_SNDBUF allows.
pub const RECEIVE_ROOM: i32 = 512 << 10;

pub fn derive(boot: &Key, credentials: &[u8; 12]) -> Key {
    Signer::new(boot).sign(credentials)
}

/// Clone the keyed state before each packet. Signing consumes the clone.
#[derive(Clone)]
pub struct Signer(Hmac<Sha256>);

impl Signer {
    pub fn new(key: &Key) -> Self {
        Self(Hmac::<Sha256>::new_from_slice(key).unwrap())
    }

    pub fn sign(mut self, payload: &[u8]) -> [u8; TAG] {
        self.0.update(payload);
        self.0.finalize().into_bytes().into()
    }
}

/// One boot's private endpoint. Cache only the last authenticated sender,
/// and start every packet from its keyed state, before any payload bytes.
pub struct Verifier {
    boot: Key,
    last: Option<([u8; 12], Hmac<Sha256>)>,
}

impl Verifier {
    pub fn new(boot: Key) -> Self {
        Self { boot, last: None }
    }

    pub fn verify<'a>(&mut self, packet: &'a [u8]) -> Option<&'a [u8]> {
        let (frame, tag) = packet.split_at_checked(packet.len().checked_sub(TAG)?)?;
        let ids: &[u8; 12] = frame.get(4..16)?.try_into().ok()?;
        let check = |sender: &Hmac<Sha256>| {
            let mut mac = sender.clone();
            mac.update(&frame[16..]);
            mac.verify_slice(tag).ok()
        };
        if let Some((known, sender)) = &self.last
            && known == ids
        {
            check(sender)?;
        } else {
            let sender = Hmac::<Sha256>::new_from_slice(&derive(&self.boot, ids)).unwrap();
            check(&sender)?;
            self.last = Some((*ids, sender));
        }
        Some(frame)
    }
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
    crate::process_identity::with_entry(&table.join(pid.to_string()), |text| {
        if !process.is_live() {
            return Err(denied());
        }
        effective_ids(text)
    })?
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
        let mut verifier = Verifier::new(key);
        let tag = Signer::new(&sender).sign(&frame[16..]);
        assert!(verifier.verify(&frame).is_none());
        frame.extend_from_slice(&tag);
        assert_eq!(verifier.verify(&frame).unwrap(), &frame[..23]);
        assert!(Verifier::new([8; 32]).verify(&frame).is_none());
        for i in 4..frame.len() {
            frame[i] ^= 1;
            assert!(verifier.verify(&frame).is_none());
            frame[i] ^= 1;
        }
    }

    #[test]
    fn cached_sender_accepts_independent_hmac_frames_across_credential_changes() {
        let key = [7; 32];
        let mut verifier = Verifier::new(key);
        for (i, ids) in [[1; 12], [1; 12], [2; 12], [1; 12]].iter().enumerate() {
            let mut frame = b"LXCR".to_vec();
            frame.extend_from_slice(ids);
            frame.extend_from_slice(&[i as u8; 128]);
            let mut kdf = Hmac::<Sha256>::new_from_slice(&key).unwrap();
            kdf.update(ids);
            let mut mac = Hmac::<Sha256>::new_from_slice(&kdf.finalize().into_bytes()).unwrap();
            mac.update(&frame[16..]);
            frame.extend_from_slice(&mac.finalize().into_bytes());
            assert_eq!(verifier.verify(&frame), Some(&frame[..144]));
            frame[16] ^= 1;
            assert!(verifier.verify(&frame).is_none());
        }
    }

    #[test]
    fn cloned_signer_starts_each_packet_from_the_key() {
        let key = [3; 32];
        let sender = Signer::new(&key);
        for length in [0, 63, 64, 65, 512, 0] {
            let payload = vec![7; length];
            let mut independent = Hmac::<Sha256>::new_from_slice(&key).unwrap();
            independent.update(&payload);
            independent
                .verify_slice(&sender.clone().sign(&payload))
                .unwrap();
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
