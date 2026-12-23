//! The sockets that carry typed descriptors: their kernel identity, and one
//! descriptor sent or received with a message.
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

/// Darwin's kernel socket handles, not a socket type or userspace marker.
pub(crate) fn socket_identity(fd: RawFd) -> io::Result<(u64, u64)> {
    // SDK sys/proc_info.h: socket_fdinfo, psi.soi_so, psi.soi_proto.pri_un.
    let mut info = [0u8; 792];
    let n = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            fd,
            3,
            info.as_mut_ptr().cast(),
            info.len() as i32,
        )
    };
    if n as usize != info.len() {
        return Err(io::Error::last_os_error());
    }
    let word = |at| u64::from_ne_bytes(info[at..at + 8].try_into().unwrap());
    Ok((word(160), word(264)))
}

/// Compare two pinned descriptors' actual kernel endpoints, never FD numbers.
pub fn same_endpoint(first: RawFd, second: RawFd) -> io::Result<bool> {
    let mut ty = 0i32;
    let mut size = std::mem::size_of::<i32>() as u32;
    if unsafe {
        libc::getsockopt(
            first,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut ty as *mut i32).cast(),
            &mut size,
        )
    } < 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSOCK) {
            return Ok(false);
        }
        return Err(error);
    }
    Ok(socket_identity(first)? == socket_identity(second)?)
}

pub(crate) fn send(fd: RawFd, bytes: &[u8], reply: RawFd) -> io::Result<()> {
    let mut control = [0usize; 4];
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut _,
        iov_len: bytes.len(),
    };
    // SAFETY: aligned control buffer with one SCM_RIGHTS descriptor.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(4);
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(4);
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<i32>(), reply);
        let n = libc::sendmsg(fd, &msg, 0);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n as usize != bytes.len() {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}
pub(crate) fn receive_flags(
    fd: RawFd,
    bytes: &mut [u8],
    flags: i32,
) -> io::Result<(usize, Option<OwnedFd>)> {
    receive_flags_phase(fd, bytes, flags).map_err(|failure| failure.error)
}
pub(crate) struct ReceiveFailure {
    pub error: io::Error,
    pub consumed: bool,
}
pub(crate) fn receive_flags_phase(
    fd: RawFd,
    bytes: &mut [u8],
    flags: i32,
) -> Result<(usize, Option<OwnedFd>), ReceiveFailure> {
    let mut control = [0usize; 4];
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: bounded data/control buffers; transferred descriptors are owned.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as u32;
        let n = libc::recvmsg(fd, &mut msg, flags);
        if n <= 0 {
            return Err(ReceiveFailure {
                error: if n < 0 {
                    io::Error::last_os_error()
                } else {
                    io::Error::from_raw_os_error(libc::ECONNRESET)
                },
                consumed: false,
            });
        }
        let mut descriptors = Vec::new();
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let length = (*c).cmsg_len.saturating_sub(libc::CMSG_LEN(0));
                for index in 0..length / 4 {
                    descriptors.push(OwnedFd::from_raw_fd(std::ptr::read_unaligned(
                        libc::CMSG_DATA(c).add(index as usize * 4).cast::<i32>(),
                    )));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        // These are host/private capabilities. Guest descriptor flags are
        // installed separately by the ABI after authenticated adoption.
        for descriptor in &descriptors {
            let fd_flags = libc::fcntl(descriptor.as_raw_fd(), libc::F_GETFD);
            if fd_flags < 0
                || libc::fcntl(
                    descriptor.as_raw_fd(),
                    libc::F_SETFD,
                    fd_flags | libc::FD_CLOEXEC,
                ) < 0
            {
                return Err(ReceiveFailure {
                    error: io::Error::last_os_error(),
                    consumed: true,
                });
            }
        }
        let reply = if descriptors.len() == 1
            && msg.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) == 0
        {
            descriptors.pop()
        } else {
            None
        };
        Ok((n as usize, reply))
    }
}
