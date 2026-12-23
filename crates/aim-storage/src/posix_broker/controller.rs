//! Running the broker, and what guest-init asks of it.

use super::*;

pub struct Controller {
    pub(super) config: Config,
    pub(super) process: ProcessIdentity,
    pub(super) state: Arc<State>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) thread: Mutex<Option<thread::JoinHandle<io::Result<()>>>>,
}

impl Controller {
    pub fn start(config: Config) -> io::Result<Self> {
        Self::start_inner(config, false)
    }

    /// During DATA attachment, prepare one authenticated process with no
    /// guest identity or descriptors. Only an admitted owner can claim it.
    pub fn start_for_boot(config: Config) -> io::Result<Self> {
        Self::start_inner(config, true)
    }

    fn start_inner(config: Config, prelaunch: bool) -> io::Result<Self> {
        if config.startup_timeout.is_zero()
            || !config.holder.is_absolute()
            || !config.holder.is_file()
        {
            return Err(error(libc::EINVAL));
        }
        let endpoint = Endpoint::register(&config.endpoint)?;
        let process = ProcessIdentity::running(std::process::id() as i32)?;
        let state = Arc::new(State {
            config: config.clone(),
            controller: process,
            spare: Mutex::new(None),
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
                if prelaunch {
                    let config = serving.config.clone();
                    match thread::Builder::new()
                        .name("posix-spare".into())
                        .spawn(move || Native::spawn(&config, process, process))
                    {
                        Ok(worker) => *serving.spare.lock().unwrap() = Some(worker),
                        Err(e) => eprintln!("POSIX holder prelaunch thread: {e}"),
                    }
                }
                let mut requests: Vec<thread::JoinHandle<io::Result<()>>> = Vec::new();
                let result = (|| {
                    while !stopped.load(Ordering::Acquire) {
                        for index in (0..requests.len()).rev() {
                            if requests[index].is_finished() {
                                match requests.swap_remove(index).join() {
                                    Ok(Ok(())) => {}
                                    Ok(Err(failure)) => serving.record(failure),
                                    Err(_) => return Err(error(libc::EIO)),
                                }
                            }
                        }
                        let received = endpoint.receive(Duration::from_millis(50));
                        // Reap once after each receive, including idle timeouts,
                        // before a new request can observe a dead owner.
                        serving.retire_dead()?;
                        match received {
                            Ok(request) => {
                                match serving.begin(request) {
                                    Ok(Some(forwarded)) => {
                                        // Only F_SETLKW can sleep on a lock conflict.
                                        // Drain the other replies here instead of
                                        // imposing a timing-dependent EAGAIN limit
                                        // on unrelated operations and sleepers.
                                        if forwarded.frame.operation == Operation::Wait {
                                            let state = serving.clone();
                                            requests.push(thread::spawn(move || {
                                                state.handle(forwarded)
                                            }));
                                        } else if let Err(failure) = serving.handle(forwarded) {
                                            serving.record(failure);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(failure) => serving.record(failure),
                                }
                            }
                            Err(failure)
                                if matches!(
                                    failure.raw_os_error(),
                                    Some(libc::ETIMEDOUT) | Some(libc::EINTR)
                                ) => {}
                            Err(failure)
                                if matches!(
                                    failure.raw_os_error(),
                                    Some(libc::ESRCH) | Some(libc::EPERM) | Some(libc::EPROTO)
                                ) =>
                            {
                                serving.record(failure)
                            }
                            Err(failure) => return Err(failure),
                        }
                    }
                    Ok(())
                })();
                if let Err(failure) = &result {
                    eprintln!(
                        "[posix-owner] stage=controller-terminal controller={:?} error={failure}",
                        serving.controller
                    );
                }
                let cleanup = serving.retire_all();
                for request in requests {
                    match request.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(failure)) => serving.record(failure),
                        Err(_) => serving.record(error(libc::EIO)),
                    }
                }
                result.and(cleanup)
            })?;
        Ok(Self {
            config,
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
    /// Its holder process starts at its first lock, as a fork child's does.
    pub fn register_guest(&self, owner: Owner) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire)
            || !self.process.is_live()
            || !owner.process.is_live()
            || owner.guest_pid <= 0
        {
            return Err(error(libc::ESRCH));
        }
        self.state.retire_dead()?;
        let mut owners = self.state.owners.lock().unwrap();
        if let Some(holder) = owners.get(&key(owner.process)) {
            if holder.owner != owner {
                return Err(error(libc::EINVAL));
            }
            if !holder.alive() {
                return Err(error(libc::ECHILD));
            }
            return Ok(());
        }
        if owners
            .values()
            .any(|entry| entry.owner.guest_pid == owner.guest_pid && entry.owner.process.is_live())
        {
            return Err(error(libc::EEXIST));
        }
        owners.insert(
            key(owner.process),
            Holder::new(&self.config, owner, self.process),
        );
        self.state.exits.watch(owner.process);
        Ok(())
    }
    /// The holder process of the registered `owner`, once its first lock
    /// has claimed it.
    pub fn holder_process(&self, owner: ProcessIdentity) -> Option<ProcessIdentity> {
        let owners = self.state.owners.lock().unwrap();
        Some(owners.get(&key(owner))?.started()?.process)
    }
    /// Native exec handoff retires old blocking requests, while keeping the
    /// same process's file-backed locks and cached holder descriptors.
    pub fn rebind_guest(&self, owner: Owner) -> io::Result<()> {
        let holder = self
            .state
            .owners
            .lock()
            .unwrap()
            .get(&key(owner.process))
            .cloned()
            .ok_or_else(|| error(libc::ESRCH))?;
        if holder.owner != owner || !owner.process.is_live() {
            return Err(error(libc::ESRCH));
        }
        holder.rebind()
    }
    /// Native wait/reap retains the birth receipt even after the PID is gone.
    pub fn guest_exited(&self, owner: Owner) -> io::Result<()> {
        if owner.process.is_live() {
            return Err(error(libc::EBUSY));
        }
        let holder = {
            let mut owners = self.state.owners.lock().unwrap();
            if let Some(holder) = owners.get(&key(owner.process)) {
                if holder.owner != owner {
                    return Err(error(libc::EPERM));
                }
            }
            owners.remove(&key(owner.process))
        };
        if let Some(holder) = holder {
            holder.stop()?;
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
            endpoint: self.config.endpoint.clone(),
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
            Some(thread) => thread.join().map_err(|_| error(libc::EIO))?,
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
