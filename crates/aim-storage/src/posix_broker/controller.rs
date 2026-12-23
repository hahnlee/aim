//! Running the broker, and what guest-init asks of it.

use super::*;

pub struct Controller {
    endpoint: String,
    pub(super) process: ProcessIdentity,
    pub(super) state: Arc<State>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Controller {
    pub fn start(name: String) -> io::Result<Self> {
        let endpoint = Endpoint::register(&name)?;
        let process = ProcessIdentity::running(std::process::id() as i32)?;
        let state = Arc::new(State {
            controller: process,
            namespace: Mutex::new(None),
            owners: Mutex::new(BTreeMap::new()),
            exits: Exits::new()?,
            failures: Mutex::new(Vec::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let serving = state.clone();
        let stopped = stop.clone();
        let thread = thread::Builder::new()
            .name("posix-controller".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    let received = endpoint.receive(Duration::from_millis(50));
                    // Before a new request can observe a dead owner.
                    serving.retire_dead();
                    match received.map(|request| serving.attach(request)) {
                        Ok(Ok(())) => {}
                        Ok(Err(failure)) => serving.record(failure),
                        Err(failure) => match failure.raw_os_error() {
                            Some(libc::ETIMEDOUT | libc::EINTR) => {}
                            Some(libc::ESRCH | libc::EPERM | libc::EPROTO) => {
                                serving.record(failure)
                            }
                            _ => {
                                eprintln!(
                                    "[posix-owner] stage=controller-terminal controller={:?} error={failure}",
                                    serving.controller
                                );
                                break;
                            }
                        },
                    }
                }
            })?;
        Ok(Self {
            endpoint: name,
            process,
            state,
            stop,
            thread: Mutex::new(Some(thread)),
        })
    }
    /// Bind the native namespace receipt directory, already verified by boot
    /// to be outside all guest-visible mounts.
    pub fn bind_namespace(
        &self,
        table: &std::path::Path,
        init: &crate::process_namespace::InitRegistration,
    ) -> io::Result<()> {
        let table = std::fs::canonicalize(table)?;
        let current = crate::process_namespace::InitRegistration::read(&table)?;
        if current.process != init.process
            || current.mount_namespace != init.mount_namespace
            || init.process != self.process
        {
            return Err(error(libc::EPERM));
        }
        let mut namespace = self.state.namespace.lock().unwrap();
        if let Some(prior) = namespace.as_ref() {
            if prior.table == table
                && prior.init.process == init.process
                && prior.init.mount_namespace == init.mount_namespace
            {
                return Ok(());
            }
            return Err(error(libc::EBUSY));
        }
        *namespace = Some(Namespace {
            table,
            init: init.clone(),
            standalone: false,
        });
        Ok(())
    }
    /// The detached private-PID-namespace watcher admits its initial guest by
    /// the launcher's actual incarnation; no Android init/PID-1 is invented.
    pub fn bind_standalone(
        &self,
        table: &std::path::Path,
        root: ProcessIdentity,
    ) -> io::Result<()> {
        if !root.is_live() {
            return Err(error(libc::ESRCH));
        }
        let mut namespace = self.state.namespace.lock().unwrap();
        if namespace.is_some() {
            return Err(error(libc::EBUSY));
        }
        *namespace = Some(Namespace {
            table: std::fs::canonicalize(table)?,
            init: crate::process_namespace::InitRegistration {
                process: root,
                mount_namespace: String::new(),
            },
            standalone: true,
        });
        Ok(())
    }
    /// Native admission passes the actual launched child/namespace receipt.
    /// No Mach frame, Darwin UID, or guest-supplied PID can create this entry.
    pub fn register_guest(&self, owner: Owner) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire)
            || !self.process.is_live()
            || !owner.process.is_live()
            || owner.guest_pid <= 0
        {
            return Err(error(libc::ESRCH));
        }
        self.state.retire_dead();
        let mut owners = self.state.owners.lock().unwrap();
        if let Some(known) = owners.get(&key(owner.process)) {
            return if *known == owner {
                Ok(())
            } else {
                Err(error(libc::EINVAL))
            };
        }
        if owners
            .values()
            .any(|entry| entry.guest_pid == owner.guest_pid && entry.process.is_live())
        {
            return Err(error(libc::EEXIST));
        }
        owners.insert(key(owner.process), owner);
        self.state.exits.watch(owner.process);
        Ok(())
    }
    /// Native wait/reap retains the birth receipt even after the PID is gone.
    pub fn guest_exited(&self, owner: Owner) -> io::Result<()> {
        if owner.process.is_live() {
            return Err(error(libc::EBUSY));
        }
        {
            let mut owners = self.state.owners.lock().unwrap();
            if owners
                .get(&key(owner.process))
                .is_some_and(|known| *known != owner)
            {
                return Err(error(libc::EPERM));
            }
            owners.remove(&key(owner.process));
        }
        if let Some(namespace) = self
            .state
            .namespace
            .lock()
            .unwrap()
            .clone()
            .filter(|namespace| !namespace.standalone)
        {
            crate::process_namespace::InitNamespaceEntry::retire_dead(
                &namespace.table,
                self.process,
            )?;
        }
        Ok(())
    }
    pub fn owner_config(&self) -> io::Result<OwnerConfig> {
        if self.stop.load(Ordering::Acquire) || !self.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        Ok(OwnerConfig {
            endpoint: self.endpoint.clone(),
            process: self.process,
        })
    }
    pub fn failures(&self) -> Vec<String> {
        self.state.failures.lock().unwrap().clone()
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.join()
    }
    pub(super) fn join(&self) -> io::Result<()> {
        self.stop.store(true, Ordering::Release);
        let thread = self.thread.lock().map_err(|_| error(libc::EIO))?.take();
        match thread {
            Some(thread) => thread.join().map_err(|_| error(libc::EIO)),
            None => Ok(()),
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Err(failure) = self.join() {
            eprintln!("POSIX controller shutdown: {failure}");
        }
    }
}
