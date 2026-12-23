//! The broker's state and its requests.

use super::*;

pub(super) struct State {
    pub(super) spare: Mutex<Option<thread::JoinHandle<io::Result<Native>>>>,
    pub(super) config: Config,
    pub(super) controller: ProcessIdentity,
    pub(super) namespace: Mutex<Option<Namespace>>,
    pub(super) owners: Mutex<BTreeMap<Key, Arc<Holder>>>,
    pub(super) exits: Exits,
    pub(super) failures: Mutex<Vec<String>>,
}

impl State {
    pub(super) fn take_spare(&self) -> Option<Native> {
        let worker = self.spare.lock().unwrap().take()?;
        match worker.join().unwrap_or_else(|_| Err(error(libc::EIO))) {
            Ok(holder) => Some(holder),
            Err(e) => {
                eprintln!("POSIX holder prelaunch failed: {e}");
                None
            }
        }
    }

    pub(super) fn record(&self, failure: io::Error) {
        self.failures.lock().unwrap().push(failure.to_string());
    }
    pub(super) fn retire_dead(&self) -> io::Result<()> {
        let dead = {
            let mut owners = self.owners.lock().unwrap();
            if !self.exits.any() {
                return Ok(());
            }
            let keys = owners
                .iter()
                .filter(|(_, holder)| !holder.owner.process.is_live())
                .map(|(key, _)| *key)
                .collect::<Vec<_>>();
            keys.into_iter()
                .filter_map(|key| owners.remove(&key))
                .collect::<Vec<_>>()
        };
        for holder in dead {
            if let Err(failure) = holder.stop() {
                eprintln!(
                    "[posix-owner] stage=retire-dead controller={:?} actor={:?} error={failure}",
                    self.controller, holder.owner.process
                );
                return Err(failure);
            }
        }
        Ok(())
    }
    pub(super) fn retire_all(&self) -> io::Result<()> {
        let owners = std::mem::take(&mut *self.owners.lock().unwrap());
        let mut failure = self.take_spare().and_then(|n| n.stop().err());
        for holder in owners.into_values() {
            if let Err(error) = holder.stop() {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    pub(super) fn admit_fork(&self, actor: ProcessIdentity) -> io::Result<Arc<Holder>> {
        let failed = |stage: &str, failure: io::Error| admission_failure(stage, actor, failure);
        let namespace = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| failed("fork-bound-namespace", error(libc::EPERM)))?;
        // This root was supplied by the native watcher launcher, never by a
        // request payload. Descendants still need a live admitted XNU parent.
        if namespace.standalone && actor == namespace.init.process {
            crate::process_namespace::mount_namespace_of(&namespace.table, actor)?;
            let holder = Holder::new(
                &self.config,
                Owner {
                    process: actor,
                    guest_pid: actor.host_pid,
                },
                self.controller,
            );
            let mut owners = self.owners.lock().unwrap();
            let holder = owners.entry(key(actor)).or_insert(holder).clone();
            self.exits.watch(actor);
            return Ok(holder);
        }
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        if unsafe {
            libc::proc_pidinfo(
                actor.host_pid,
                libc::PROC_PIDTBSDINFO,
                1,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        } != size
        {
            return Err(failed("fork-actor-metadata", error(libc::ESRCH)));
        }
        let parent=self.owners.lock().unwrap().values().find(|holder|holder.owner.process.host_pid==info.pbi_ppid as i32&&holder.owner.process.is_live()).cloned().ok_or_else(||{admission_diagnostic(format_args!("[posix-owner] stage=fork-parent-lookup controller={:?} actor={actor:?} parent_host_pid={}",self.controller,info.pbi_ppid));failed("fork-parent-lookup",error(libc::EPERM))})?;
        let init = if namespace.standalone {
            if !namespace.init.process.is_live() {
                return Err(error(libc::ESRCH));
            }
            namespace.init.clone()
        } else {
            crate::process_namespace::InitRegistration::read(&namespace.table)
                .map_err(|failure| failed("fork-init-record", failure))?
        };
        let parent_namespace =
            crate::process_namespace::mount_namespace_of(&namespace.table, parent.owner.process)
                .map_err(|failure| failed("fork-parent-namespace", failure))?;
        let child_namespace = crate::process_namespace::mount_namespace_of(&namespace.table, actor)
            .map_err(|failure| {
                failed(
                    "fork-child-namespace",
                    if failure.kind() == io::ErrorKind::NotFound {
                        error(libc::EPERM)
                    } else {
                        failure
                    },
                )
            })?;
        // CLONE_NEWNS/unshare may change the child's filesystem view. Both
        // native receipts must still attest their exact live process births;
        // neither a namespace name from a request nor ppid alone admits it.
        if init.process != namespace.init.process
            || init.mount_namespace != namespace.init.mount_namespace
        {
            return Err(failed("fork-namespace-match", error(libc::EPERM)));
        }
        if !actor.is_live() || !parent.owner.process.is_live() {
            return Err(failed("fork-parent-child-live", error(libc::ESRCH)));
        }
        let owner = Owner {
            process: actor,
            guest_pid: if !namespace.standalone && actor == namespace.init.process {
                1
            } else {
                actor.host_pid
            },
        };
        let holder = Holder::new(&self.config, owner, self.controller);
        if !actor.is_live() || !parent.owner.process.is_live() {
            holder
                .stop()
                .map_err(|failure| failed("fork-holder-stop", failure))?;
            return Err(failed("fork-post-spawn-live", error(libc::ESRCH)));
        }
        if crate::process_namespace::mount_namespace_of(&namespace.table, actor)
            .map_err(|failure| failed("fork-post-child-namespace", failure))?
            != child_namespace
            || crate::process_namespace::mount_namespace_of(&namespace.table, parent.owner.process)
                .map_err(|failure| failed("fork-post-parent-namespace", failure))?
                != parent_namespace
        {
            holder
                .stop()
                .map_err(|failure| failed("fork-holder-stop", failure))?;
            return Err(failed("fork-post-namespace-match", error(libc::EPERM)));
        }
        let mut owners = self.owners.lock().unwrap();
        if let Some(existing) = owners.get(&key(actor)).cloned() {
            drop(owners);
            holder
                .stop()
                .map_err(|failure| failed("fork-duplicate-holder-stop", failure))?;
            return Ok(existing);
        }
        owners.insert(key(actor), holder.clone());
        self.exits.watch(actor);
        Ok(holder)
    }
    pub(super) fn external_namespace(&self, actor: ProcessIdentity) -> io::Result<String> {
        let namespace = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| error(libc::EPERM))?;
        if namespace.standalone {
            return Err(error(libc::EPERM));
        }
        let init = crate::process_namespace::InitRegistration::read(&namespace.table)?;
        if init.process != self.controller
            || init.process != namespace.init.process
            || init.mount_namespace != namespace.init.mount_namespace
        {
            return Err(error(libc::EPERM));
        }
        let entry = crate::process_namespace::InitNamespaceEntry::read(
            &namespace.table,
            actor,
            init.process,
        )?;
        let current = entry.namespace;
        if crate::process_namespace::mount_namespace_of(&namespace.table, actor)? != current {
            return Err(error(libc::EPERM));
        }
        crate::mount_namespace::Namespace::open(
            namespace
                .table
                .parent()
                .and_then(std::path::Path::parent)
                .ok_or_else(|| error(libc::EPROTO))?,
            &current,
        )?
        .read()?;
        // Namespace entry is a privileged operation; the native owner reads the
        // retained guest identity, never UID or guest PID claims in a Mach frame.
        let credentials = read_credentials(&namespace.table, actor)?;
        if credentials.effective_capabilities & ((1 << 21) | (1 << 18)) != ((1 << 21) | (1 << 18)) {
            return Err(error(libc::EPERM));
        }
        if !actor.is_live() {
            return Err(error(libc::ESRCH));
        }
        Ok(current)
    }
    fn admit_external(&self, actor: ProcessIdentity) -> io::Result<Arc<Holder>> {
        // Entries exist only for external actors, so they are retired as one
        // joins or exits, not on every request.
        if let Some(namespace) = self.namespace.lock().unwrap().clone() {
            crate::process_namespace::InitNamespaceEntry::retire_dead(
                &namespace.table,
                self.controller,
            )?;
        }
        let namespace = self.external_namespace(actor)?;
        let init = self
            .namespace
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| error(libc::EPERM))?
            .init;
        let guest_pid = if actor == init.process {
            1
        } else {
            actor.host_pid
        };
        let holder = Holder::new(
            &self.config,
            Owner {
                process: actor,
                guest_pid,
            },
            self.controller,
        );
        let validation = self.external_namespace(actor);
        if !matches!(validation,Ok(ref current)if *current==namespace) {
            holder.stop()?;
            return Err(validation.err().unwrap_or_else(|| error(libc::EPERM)));
        }
        let mut owners = self.owners.lock().unwrap();
        if let Some(existing) = owners.get(&key(actor)).cloned() {
            drop(owners);
            holder.stop()?;
            return Ok(existing);
        }
        // This native-created Holder is the revocable process capability. Its key
        // includes the audited actor birth; retire_dead destroys its final lock owner.
        owners.insert(key(actor), holder.clone());
        self.exits.watch(actor);
        Ok(holder)
    }
    pub(super) fn begin(&self, request: Request) -> io::Result<Option<Forwarded>> {
        let Request {
            frame,
            proof,
            actor,
            reply,
        } = request;
        let holder = self.owners.lock().unwrap().get(&key(actor)).cloned();
        let holder = if holder.is_none()
            && matches!(
                frame.operation,
                Operation::Attach | Operation::ExternalAttach
            ) {
            match if frame.operation == Operation::ExternalAttach {
                self.admit_external(actor)
            } else {
                self.admit_fork(actor)
            } {
                Ok(holder) => Some(holder),
                Err(failure) => {
                    let mut response = frame;
                    response.host_pid = 0;
                    response.guest_pid = 0;
                    response.errno = failure.raw_os_error().unwrap_or(libc::EPERM);
                    reply.send(response)?;
                    return Ok(None);
                }
            }
        } else {
            holder
        };
        if matches!(
            frame.operation,
            Operation::Attach | Operation::ExternalAttach
        ) {
            let mut response = frame;
            response.host_pid = 0;
            response.guest_pid = 0;
            response.errno = match holder.as_ref() {
                Some(holder)
                    if holder.owner.process == actor && actor.is_live() && holder.alive() =>
                {
                    match holder.rebind() {
                        Ok(()) => {
                            response.guest_pid = holder.owner.guest_pid;
                            response.ticket = u64::from(holder.registered.load(Ordering::Acquire));
                            0
                        }
                        Err(failure) => failure.raw_os_error().unwrap_or(libc::EIO),
                    }
                }
                _ => libc::EPERM,
            };
            reply.send(response)?;
            return Ok(None);
        }
        // Without a holder process nothing is registered, so a close releases
        // nothing.
        if frame.operation == Operation::Close
            && holder
                .as_ref()
                .is_some_and(|holder| holder.owner.process == actor && holder.started().is_none())
        {
            reply.send(frame)?;
            return Ok(None);
        }
        let prepared = (|| {
            let holder = holder.ok_or_else(|| error(libc::EPERM))?;
            if !actor.is_live() || holder.owner.process != actor || !holder.alive() {
                return Err(error(libc::ESRCH));
            }
            if frame.operation == Operation::Exit {
                return Err(error(libc::EPERM));
            }
            if holder.started().is_none() && frame.operation == Operation::Cancel {
                return Err(error(libc::ENOENT));
            }
            // The Mach send copies the right. Pin its owner through the
            // send instead of acquiring another send reference per request.
            let endpoint = holder.native(self)?;
            // An attach to this holder (an exec of the same process) may find files
            // registered before it; the attach reply says so.
            if frame.operation == Operation::Register {
                holder.registered.store(true, Ordering::Release);
            }
            // Forward in endpoint receive order, before starting a reply waiter.
            // Cancel must not overtake the corresponding Wait reservation.
            let dispatch = holder.dispatch.lock().unwrap();
            let native = holder.remap(frame)?;
            let pending = match endpoint.client.begin_right(native, proof.as_ref()) {
                Ok(value) => value,
                Err(failure) => {
                    holder.finished(frame.request, native.request);
                    return Err(failure);
                }
            };
            drop(dispatch);
            Ok((holder, pending, native.request))
        })();
        match prepared {
            Ok((holder, pending, native_request)) => Ok(Some(Forwarded {
                frame,
                native_request,
                actor,
                reply,
                holder,
                pending,
            })),
            Err(failure) => {
                let mut response = frame;
                response.errno = failure.raw_os_error().unwrap_or(libc::EIO);
                reply.send(response)?;
                Ok(None)
            }
        }
    }
    pub(super) fn handle(&self, forwarded: Forwarded) -> io::Result<()> {
        let Forwarded {
            frame,
            native_request,
            actor,
            reply,
            holder,
            pending,
        } = forwarded;
        let mut response = frame;
        let result = (|| {
            response = loop {
                match pending.wait(Duration::from_millis(100)) {
                    Ok(value) => break value,
                    Err(failure)
                        if matches!(
                            failure.raw_os_error(),
                            Some(libc::ETIMEDOUT) | Some(libc::EINTR)
                        ) =>
                    {
                        if !actor.is_live() || !holder.alive() {
                            return Err(error(libc::ESRCH));
                        }
                    }
                    Err(failure) => return Err(failure),
                }
            };
            if frame.operation == Operation::Get && response.errno == 0 && response.range.kind != 2
            {
                // The controller's exact live holder registry is authoritative. Host
                // processes outside this guest namespace have no guest PID.
                let owners = self.owners.lock().unwrap();
                response.guest_pid = owners
                    .values()
                    .find(|entry| {
                        entry.started().is_some_and(|native| {
                            native.process.host_pid == response.host_pid && native.process.is_live()
                        }) && entry.owner.process.is_live()
                    })
                    .map_or(0, |entry| entry.owner.guest_pid);
                response.host_pid = 0;
            }
            Ok(())
        })();
        if let Err(failure) = result {
            response.errno = failure.raw_os_error().unwrap_or(libc::EIO);
        }
        holder.finished(frame.request, native_request);
        response.request = frame.request;
        reply.send(response)
    }
}
