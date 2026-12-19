// One status byte and, on success, one descriptor. The sender waits for
// the receiver to drain its buffered command stream before attaching an fd.
use aim_host_display::wire;
use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
};

pub fn send(socket: &UnixStream, fd: Option<RawFd>) -> io::Result<()> {
    wire::send(socket.as_fd(), &[fd.is_some() as u8], fd)
}
pub fn recv(socket: &UnixStream) -> io::Result<Option<OwnedFd>> {
    receive(socket, false)
}

pub fn receive(socket: &UnixStream, worker: bool) -> io::Result<Option<OwnedFd>> {
    let mut tag = [0];
    let mut fds = vec![];
    if !wire::recv(socket.as_fd(), &mut tag, &mut fds)? {
        if worker {
            return Ok(None);
        }
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if (worker && tag[0] != 1) || tag[0] > 1 || tag[0] as usize != fds.len() {
        return Err(io::Error::other("malformed GPU descriptor transfer"));
    }
    let fd = fds.pop();
    if let Some(file) = &fd {
        // SCM_RIGHTS does not preserve the sender's close-on-exec flag.
        // SAFETY: the receiver owns this new descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_stream_requires_a_descriptor_and_allows_clean_eof() {
        let (a, b) = UnixStream::pair().unwrap();
        send(&a, None).unwrap();
        assert!(receive(&b, true).is_err());
        drop(a);
        assert!(receive(&b, true).unwrap().is_none());
        assert_eq!(recv(&b).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn transferred_fence_outlives_sender_and_is_close_on_exec() {
        let (a, b) = UnixStream::pair().unwrap();
        let (file, writer) = aim_sync_file::pair().unwrap();
        send(&a, Some(file.as_raw_fd())).unwrap();
        drop(file);
        let received = recv(&b).unwrap().unwrap();
        // SAFETY: query the flags of our live descriptor.
        let flags = unsafe { libc::fcntl(received.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags, libc::FD_CLOEXEC);
        assert!(aim_sync_file::is_sync_file(received.as_fd()));
        assert_eq!(
            aim_sync_file::state(received.as_fd()),
            aim_sync_file::State::Active
        );
        writer.signal(1);
        assert!(matches!(
            aim_sync_file::state(received.as_fd()),
            aim_sync_file::State::Signaled { status: 1, .. }
        ));
        send(&a, None).unwrap();
        assert!(recv(&b).unwrap().is_none());
    }
}
