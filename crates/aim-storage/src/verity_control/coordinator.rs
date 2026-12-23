//! Which inodes are open for writing, and reservations that wait for them.

use super::*;

#[derive(Default)]
pub(super) struct Inode {
    pub(super) generation: u64,
    pub(super) active: Option<u64>,
    pub(super) members: BTreeMap<u64, usize>,
    pub(super) admissions: usize,
    pub(super) poisoned: bool,
}

#[derive(Default)]
pub(super) struct Registry {
    pub(super) next: u64,
    pub(super) inodes: BTreeMap<[u8; 36], Inode>,
    pub(super) processes: BTreeMap<u64, ProcessIdentity>,
}

/// One native instance owns mapping admission and every live process generation.
#[derive(Default)]
pub struct Coordinator {
    pub(super) state: Mutex<Registry>,
    pub(super) changed: Condvar,
}

impl Coordinator {
    pub fn register(&self, process: ProcessIdentity) -> io::Result<u64> {
        if !process.is_live() {
            return Err(error(libc::ESRCH));
        }
        let mut state = self.state.lock().unwrap();
        state.next = state
            .next
            .checked_add(1)
            .ok_or_else(|| error(libc::EOVERFLOW))?;
        let id = state.next;
        state.processes.insert(id, process);
        Ok(id)
    }
    pub fn admission(self: &Arc<Self>, process: u64, identity: [u8; 36]) -> io::Result<Admission> {
        let mut state = self.state.lock().unwrap();
        loop {
            if !state.processes.get(&process).is_some_and(|p| p.is_live()) {
                return Err(error(libc::ESRCH));
            }
            let inode = state.inodes.entry(identity).or_default();
            if inode.poisoned {
                return Err(error(libc::EIO));
            }
            if inode.active.is_none() {
                inode.admissions += 1;
                return Ok(Admission {
                    owner: self.clone(),
                    process,
                    identity,
                    published: false,
                });
            }
            let (next, result) = self
                .changed
                .wait_timeout(state, Duration::from_secs(5))
                .unwrap();
            state = next;
            if result.timed_out() {
                return Err(error(libc::ETIMEDOUT));
            }
        }
    }
    pub fn unmap(&self, process: u64, identity: [u8; 36]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let inode = state
            .inodes
            .get_mut(&identity)
            .ok_or_else(|| error(libc::ENOENT))?;
        if inode.members.remove(&process).is_none() {
            return Err(error(libc::ENOENT));
        }
        self.changed.notify_all();
        Ok(())
    }
    pub fn unmap_many(&self, process: u64, identities: &BTreeSet<[u8; 36]>) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state
            .processes
            .get(&process)
            .is_some_and(|owner| owner.is_live())
        {
            return Err(error(libc::ESRCH));
        }
        if identities.iter().any(|identity| {
            !state
                .inodes
                .get(identity)
                .is_some_and(|inode| inode.members.contains_key(&process))
        }) {
            return Err(error(libc::ENOENT));
        }
        for identity in identities {
            state
                .inodes
                .get_mut(identity)
                .unwrap()
                .members
                .remove(&process);
        }
        self.changed.notify_all();
        Ok(())
    }
    pub fn reserve(self: &Arc<Self>, identity: [u8; 36]) -> io::Result<Reservation> {
        let mut state = self.state.lock().unwrap();
        loop {
            let inode = state.inodes.entry(identity).or_default();
            if inode.poisoned {
                return Err(error(libc::EIO));
            }
            if inode.active.is_none() && inode.admissions == 0 {
                break;
            }
            let (next, result) = self
                .changed
                .wait_timeout(state, Duration::from_secs(5))
                .unwrap();
            state = next;
            if result.timed_out() {
                return Err(error(libc::ETIMEDOUT));
            }
        }
        state.next = state
            .next
            .checked_add(1)
            .ok_or_else(|| error(libc::EOVERFLOW))?;
        let transaction = state.next;
        let members: Vec<u64> = state.inodes[&identity].members.keys().copied().collect();
        let mut peers = BTreeMap::new();
        for member in members {
            let process = state.processes[&member];
            if process.is_live() {
                peers.insert(member, process);
            } else {
                state
                    .inodes
                    .get_mut(&identity)
                    .unwrap()
                    .members
                    .remove(&member);
                state.processes.remove(&member);
            }
        }
        state.inodes.get_mut(&identity).unwrap().active = Some(transaction);
        Ok(Reservation {
            owner: self.clone(),
            identity,
            transaction,
            peers,
            prepared: BTreeSet::new(),
            durable: false,
            complete: false,
        })
    }
}

pub struct Admission {
    pub(super) owner: Arc<Coordinator>,
    pub(super) process: u64,
    pub(super) identity: [u8; 36],
    pub(super) published: bool,
}

impl Admission {
    pub fn published(mut self) -> io::Result<()> {
        let mut state = self.owner.state.lock().unwrap();
        if !state
            .processes
            .get(&self.process)
            .is_some_and(|p| p.is_live())
        {
            return Err(error(libc::ESRCH));
        }
        let inode = state.inodes.get_mut(&self.identity).unwrap();
        inode.members.insert(self.process, 1);
        inode.admissions -= 1;
        self.published = true;
        self.owner.changed.notify_all();
        Ok(())
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if !self.published {
            let mut state = self.owner.state.lock().unwrap();
            state.inodes.get_mut(&self.identity).unwrap().admissions -= 1;
            self.owner.changed.notify_all();
        }
    }
}

pub struct Reservation {
    pub(super) owner: Arc<Coordinator>,
    pub identity: [u8; 36],
    pub transaction: u64,
    pub peers: BTreeMap<u64, ProcessIdentity>,
    pub(super) prepared: BTreeSet<u64>,
    pub(super) durable: bool,
    complete: bool,
}

impl Reservation {
    pub fn prepared(&mut self, member: u64, process: ProcessIdentity) -> io::Result<()> {
        if self.peers.get(&member) != Some(&process) || !process.is_live() {
            return Err(error(libc::EPERM));
        }
        self.prepared.insert(member);
        Ok(())
    }
    pub fn ready(&self) -> bool {
        self.peers
            .keys()
            .all(|member| self.prepared.contains(member))
    }
    /// The actual storage owner calls this only after its durable atomic commit.
    pub fn published(&mut self) -> io::Result<()> {
        if !self.ready() {
            return Err(error(libc::EBUSY));
        }
        self.durable = true;
        Ok(())
    }
    pub fn finish(mut self, acknowledged: &BTreeSet<u64>) -> io::Result<()> {
        if acknowledged != &self.prepared {
            return Err(error(libc::EIO));
        }
        let mut state = self.owner.state.lock().unwrap();
        let inode = state.inodes.get_mut(&self.identity).unwrap();
        if self.durable {
            inode.generation = inode
                .generation
                .checked_add(1)
                .ok_or_else(|| error(libc::EOVERFLOW))?;
        }
        inode.active = None;
        self.complete = true;
        self.owner.changed.notify_all();
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.complete {
            let mut state = self.owner.state.lock().unwrap();
            let inode = state.inodes.get_mut(&self.identity).unwrap();
            if self.durable || !self.prepared.is_empty() {
                inode.poisoned = true;
            }
            inode.active = None;
            self.owner.changed.notify_all();
        }
    }
}
