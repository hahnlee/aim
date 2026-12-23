use super::{Incoming, authenticate_actor, error};
use crate::process_namespace::ProcessIdentity;
use std::{io, sync::OnceLock};

/// A process that signs its replies. The kernel gives each program a process
/// runs its own version, so its first reply is authenticated and later ones
/// are compared with that one's audit token.
pub struct Peer {
    process: ProcessIdentity,
    token: OnceLock<(i32, u32)>,
}
impl From<ProcessIdentity> for Peer {
    fn from(process: ProcessIdentity) -> Self {
        Self {
            process,
            token: Default::default(),
        }
    }
}
impl Peer {
    pub fn process(&self) -> ProcessIdentity {
        self.process
    }
    pub(super) fn authenticate(&self, incoming: &Incoming) -> io::Result<()> {
        let token = (incoming.pid, incoming.pid_version);
        if self.token.get() == Some(&token) {
            return Ok(());
        }
        if authenticate_actor(token.0, token.1)? != self.process {
            return Err(error(libc::EPERM));
        }
        self.token.get_or_init(|| token);
        Ok(())
    }
}
