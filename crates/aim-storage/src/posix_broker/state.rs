//! The broker's state and its requests.

use super::*;

pub(super) struct State {
    pub(super) controller: ProcessIdentity,
    pub(super) namespace: Mutex<Option<Namespace>>,
    pub(super) owners: Mutex<BTreeMap<Key, Owner>>,
    pub(super) exits: Exits,
    pub(super) failures: Mutex<Vec<String>>,
}

impl State {
    pub(super) fn record(&self, failure: io::Error) {
        self.failures.lock().unwrap().push(failure.to_string());
    }
    pub(super) fn retire_dead(&self) {
        let mut owners = self.owners.lock().unwrap();
        if self.exits.any() {
            owners.retain(|_, owner| owner.process.is_live());
        }
    }
    /// The owner of its process, unless that has one.
    fn admit(&self, owner: Owner) -> Owner {
        let mut owners = self.owners.lock().unwrap();
        let admitted = *owners.entry(key(owner.process)).or_insert(owner);
        self.exits.watch(owner.process);
        admitted
    }
    pub(super) fn admit_fork(&self, actor: ProcessIdentity) -> io::Result<Owner> {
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
            return Ok(self.admit(Owner {
                process: actor,
                guest_pid: actor.host_pid,
            }));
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
        let parent = self
            .owners
            .lock()
            .unwrap()
            .values()
            .find(|owner| {
                owner.process.host_pid == info.pbi_ppid as i32 && owner.process.is_live()
            })
            .copied()
            .ok_or_else(|| {
                admission_diagnostic(format_args!(
                    "[posix-owner] stage=fork-parent-lookup controller={:?} actor={actor:?} parent_host_pid={}",
                    self.controller, info.pbi_ppid
                ));
                failed("fork-parent-lookup", error(libc::EPERM))
            })?;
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
            crate::process_namespace::mount_namespace_of(&namespace.table, parent.process)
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
        if !actor.is_live() || !parent.process.is_live() {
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
        if crate::process_namespace::mount_namespace_of(&namespace.table, actor)
            .map_err(|failure| failed("fork-post-child-namespace", failure))?
            != child_namespace
            || crate::process_namespace::mount_namespace_of(&namespace.table, parent.process)
                .map_err(|failure| failed("fork-post-parent-namespace", failure))?
                != parent_namespace
        {
            return Err(failed("fork-post-namespace-match", error(libc::EPERM)));
        }
        Ok(self.admit(owner))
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
    fn admit_external(&self, actor: ProcessIdentity) -> io::Result<Owner> {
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
        match self.external_namespace(actor) {
            Ok(current) if current == namespace => {}
            Ok(_) => return Err(error(libc::EPERM)),
            Err(failure) => return Err(failure),
        }
        // The key includes the audited actor birth.
        Ok(self.admit(Owner {
            process: actor,
            guest_pid,
        }))
    }
    /// Answers an attach: with the guest pid of its sender, admitted before
    /// (an exec of it) or now.
    pub(super) fn attach(&self, request: Request) -> io::Result<()> {
        let Request {
            frame,
            actor,
            reply,
        } = request;
        let known = self.owners.lock().unwrap().get(&key(actor)).copied();
        let admitted = match (known, frame.operation) {
            (Some(owner), _) => Ok(owner),
            (None, Operation::Attach) => self.admit_fork(actor),
            (None, Operation::ExternalAttach) => self.admit_external(actor),
        };
        let mut response = Frame::new(frame.operation, frame.request);
        match admitted {
            Ok(owner) if actor.is_live() => response.guest_pid = owner.guest_pid,
            Ok(_) => response.errno = libc::EPERM,
            Err(failure) => response.errno = failure.raw_os_error().unwrap_or(libc::EPERM),
        }
        reply.send(response)
    }
}
