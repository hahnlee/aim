//! Policies and keys as the kernel's `ioctl`s see them.

use super::*;

impl Owner {
    /// Creates the persistent directory and its secret under `data`, and
    /// an empty keyring, the shared page and the locator under `runtime`,
    /// then drops the policy roots that are gone.
    pub fn prepare(runtime: &Path, data: &Path) -> io::Result<Self> {
        let dir = data.join("fscrypt");
        fs::create_dir_all(&dir)?;
        if fs::symlink_metadata(&dir)?.file_type().is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        let dir = fs::canonicalize(dir)?;
        let secret = dir.join(SECRET);
        if !secret.exists() {
            // Written whole, then linked: a boot killed mid-way leaves
            // either no secret or all of it.
            let next = dir.join(SECRET_NEXT);
            let mut bytes = [0u8; 32];
            unsafe { libc::arc4random_buf(bytes.as_mut_ptr().cast(), bytes.len()) };
            let mut file = open(&next, true)?;
            if unsafe { libc::ftruncate(file.as_raw_fd(), 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            file.write_all(&bytes)?;
            file.sync_all()?;
            match fs::hard_link(&next, &secret) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => fs::remove_file(next)?,
            }
        }
        read_secret(&secret)?;
        let mut locator = MAGIC.to_vec();
        locator.extend_from_slice(dir.as_os_str().as_bytes());
        crate::kernfs::InodeState::open(runtime)?
            .keyring()
            .reset()?;
        let path = runtime.join(LOCATOR);
        fs::write(&path, locator)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        let owner =
            Self::locate(runtime)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        owner.change(|_, _| Ok(()))?;
        Ok(owner)
    }

    /// The owner guest-init prepared under `runtime`, if any.
    pub fn locate(runtime: &Path) -> io::Result<Option<Self>> {
        let mut bytes = Vec::new();
        match open(&runtime.join(LOCATOR), false) {
            Ok(mut file) => file.read_to_end(&mut bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let dir = bytes
            .strip_prefix(MAGIC)
            .filter(|dir| !dir.is_empty() && !dir.contains(&0))
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let dir = Path::new(OsStr::from_bytes(dir));
        let secret = read_secret(&dir.join(SECRET))?;
        let mut fsid: libc::statfs = unsafe { std::mem::zeroed() };
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
        if unsafe { libc::statfs(path.as_ptr(), &mut fsid) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(Self {
            table: dir.join(TABLE),
            region: crate::kernfs::InodeState::existing(runtime)?,
            device: fs::symlink_metadata(dir)?.dev(),
            secret,
            fsid: fsid.f_fsid,

            added: Mutex::new((0, Vec::new())),
        }))
    }

    /// The host device of the data filesystem: no inode elsewhere has a
    /// policy.
    pub fn device(&self) -> u64 {
        self.device
    }

    /// Marks the filesystem as encrypted (`mount_all` of a `/data` with
    /// `fileencryption=`) before any directory gets a policy: from then on
    /// [`has_policies`](Self::has_policies) answers true, so a boot that
    /// ends between making the first encrypted directory and recording its
    /// policy is not taken for one from before file-based encryption.
    pub fn encrypt(&self) -> io::Result<()> {
        let _lock = self.region.keyring().lock.lock()?;
        if self.has_policies()? {
            return Ok(());
        }
        replace(&self.table.with_file_name(TABLE_NEXT), &self.table, "")?;
        // Nothing in it has a policy yet, and what this build writes
        // host-side adopts one.
        self.mark_whole()
    }

    fn mark_whole(&self) -> io::Result<()> {
        let whole = self.table.with_file_name(WHOLE);
        let text = format!("{WHOLE_VERSION}\n");
        replace(&self.table.with_file_name(WHOLE_NEXT), &whole, &text)
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", whole.display())))
    }

    /// [`repair`]s `tree` (`/data`) unless the filesystem is known whole
    /// at [`WHOLE_VERSION`]: encrypted by a build whose host-side writers
    /// adopt, or repaired before, by a build with no writer fix since. A
    /// data directory first encrypted by an earlier build pays the walk
    /// once; a mark that is missing, older or unreadable is walked again,
    /// and a walk that ends early leaves it so. Returns what was repaired,
    /// None when skipped.
    pub fn repair_once(&self, tree: &Path) -> io::Result<Option<Vec<PathBuf>>> {
        let whole = self.table.with_file_name(WHOLE);
        let marked = match fs::read_to_string(&whole) {
            Ok(text) => text.trim().parse::<u32>().ok(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{}: {error}", whole.display()),
                ));
            }
        };
        if marked.is_some_and(|version| version >= WHOLE_VERSION) {
            return Ok(None);
        }
        let repaired = repair(tree)?;
        self.mark_whole()?;
        Ok(Some(repaired))
    }

    /// Records `protector` as what protects the users' CE keys of the
    /// filesystem (the LockSettings of the image that first mounts it),
    /// unless one is already: returns that one if it is another. The
    /// record is written whole and synced before it is linked, as the
    /// secret is; one naming no protector is corrupt (InvalidData).
    pub fn claim_ce_protection(&self, protector: CeProtector) -> io::Result<Option<CeProtector>> {
        let path = self.table.with_file_name(CE_PROTECTOR);
        let mut recorded = String::new();
        match open(&path, false) {
            Ok(mut file) => file.read_to_string(&mut recorded)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let next = self.table.with_file_name(CE_PROTECTOR_NEXT);
                let mut file = open(&next, true)?;
                if unsafe { libc::ftruncate(file.as_raw_fd(), 0) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                file.write_all(protector.record().as_bytes())?;
                file.sync_all()?;
                fs::rename(next, path)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let recorded = [CeProtector::AppHost, CeProtector::Original]
            .into_iter()
            .find(|known| known.record() == recorded)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: a corrupt CE protector record", path.display()),
                )
            })?;
        Ok((recorded != protector).then_some(recorded))
    }

    /// Whether the filesystem is encrypted ([`encrypt`](Self::encrypt), or
    /// a directory was given a policy): until it is, no inode has a policy
    /// to read or inherit.
    pub fn has_policies(&self) -> io::Result<bool> {
        match fs::symlink_metadata(&self.table) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Records the policy root `inode`, whose policy names `spec`.
    pub fn policy_root(&self, spec: Spec, inode: u64) -> io::Result<()> {
        self.change(|_, roots| {
            let root = Root {
                spec: spec.encode(),
                inode,
            };
            if !roots.contains(&root) {
                roots.push(root);
            }
            Ok(())
        })
    }

    /// `FS_IOC_SET_ENCRYPTION_POLICY` by a host-side owner with root's
    /// capabilities (init's `FscryptSetDirectoryPolicy`, which may name a
    /// key it did not add): `dir` gets `policy` (a `struct
    /// fscrypt_policy_v1` or `_v2`) if it has none, which needs it to be an
    /// empty directory; one it has already must be the same (EEXIST).
    pub fn set_policy(&self, dir: &Path, policy: &[u8]) -> io::Result<()> {
        let error = io::Error::from_raw_os_error;
        let new = match (policy.first(), policy.len()) {
            (Some(0), 12) => [&[1], &policy[1..], &[0; NONCE][..]].concat(),
            (Some(2), 24) => [policy, &[0; NONCE][..]].concat(),
            _ => return Err(error(libc::EINVAL)),
        };
        let metadata = fs::symlink_metadata(dir)?;
        if let Some(existing) = context(dir)? {
            if super::policy(&existing).as_deref() != Some(policy) {
                return Err(error(libc::EEXIST));
            }
            // A boot that ended between storing the policy and recording
            // it leaves the root to record now.
            let spec = Spec::of_context(&existing).ok_or_else(|| error(libc::EINVAL))?;
            let recorded = self
                .roots()?
                .iter()
                .any(|root| root.inode == metadata.ino());
            if recorded || dir.parent().map(context).transpose()?.flatten().is_some() {
                return Ok(());
            }
            return self.policy_root(spec, metadata.ino());
        }
        if !metadata.is_dir() {
            return Err(error(libc::ENOTDIR));
        }
        let empty = || Ok::<_, io::Error>(fs::read_dir(dir)?.next().is_none());
        if !empty()? {
            return Err(error(libc::ENOTEMPTY));
        }
        if !supported(policy) {
            return Err(error(libc::EINVAL));
        }
        store(dir, &new)?;
        // A guest process may have created an entry meanwhile: as on Linux
        // the directory was not empty, so it and what inherited its policy
        // lose it again.
        if !empty()? {
            withdraw(dir)?;
            for entry in fs::read_dir(dir)? {
                withdraw(&entry?.path())?;
            }
            return Err(error(libc::ENOTEMPTY));
        }
        let spec = Spec::of_context(&new).ok_or_else(|| error(libc::EINVAL))?;
        self.policy_root(spec, metadata.ino()).inspect_err(|_| {
            let _ = withdraw(dir);
        })
    }

    /// Whether a key some policy root names is absent: until one is, no
    /// directory is locked.
    pub fn locking(&self) -> bool {
        self.region.keyring().generation() & 1 != 0
    }

    /// Whether the key is in the keyring, for any user.
    pub fn has_key(&self, spec: Spec) -> io::Result<bool> {
        let generation = self.region.keyring().generation();
        let mut added = self.added.lock().unwrap();
        if added.0 != generation {
            let ring = self.region.keyring();
            let specs = ring.entries(&ring.lock.lock()?)?;
            *added = (
                generation,
                specs.into_iter().map(|entry| entry.spec).collect(),
            );
        }
        Ok(added.1.contains(&spec.encode()))
    }

    /// Enciphers, or deciphers, `bytes` (a name in a directory, or a
    /// symlink's target) of the inode with `nonce`: the stand-in for
    /// fscrypt's ciphertext, deterministic per inode as Linux's is and keyed
    /// by the volume's secret, so only the owner can decode it.
    pub fn cipher(&self, nonce: &[u8], bytes: &mut [u8]) {
        for (block, chunk) in bytes.chunks_mut(64).enumerate() {
            let stream = hmac(
                &self.secret,
                &[b"fscrypt name\0", nonce, &(block as u32).to_le_bytes()],
            );
            chunk
                .iter_mut()
                .zip(stream)
                .for_each(|(byte, key)| *byte ^= key);
        }
    }

    /// Adds `user`'s claim to a key (v2), or the key (v1, `user` None).
    /// Adding a key again succeeds.
    pub fn add_key(&self, spec: Spec, user: Option<u32>) -> io::Result<()> {
        self.change(|entries, _| {
            let spec = spec.encode();
            let index = match entries.iter().position(|entry| entry.spec == spec) {
                Some(index) => index,
                None => {
                    entries.push(Entry {
                        spec,
                        users: user.map(|_| Vec::new()),
                    });
                    entries.len() - 1
                }
            };
            if let (Some(users), Some(user)) = (&mut entries[index].users, user)
                && !users.contains(&user)
            {
                users.push(user);
            }
            Ok(())
        })
    }

    /// Drops `user`'s claim to a key (every user's with `all_users`), and
    /// the key once nobody else holds it.
    pub fn remove_key(&self, spec: Spec, user: u32, all_users: bool) -> io::Result<Removal> {
        self.change(|entries, _| {
            let spec = spec.encode();
            let Some(index) = entries.iter().position(|entry| entry.spec == spec) else {
                return Ok(Removal::NotAdded);
            };
            if let Some(users) = &mut entries[index].users {
                if all_users {
                    users.clear();
                } else if let Some(at) = users.iter().position(|added| *added == user) {
                    users.remove(at);
                } else {
                    return Ok(Removal::NotAdded);
                }
                if !users.is_empty() {
                    return Ok(Removal::OtherUsers);
                }
            }
            entries.remove(index);
            Ok(Removal::Removed)
        })
    }

    /// The key's state for `user`; None when it is not in the keyring.
    pub fn key_status(&self, spec: Spec, user: u32) -> io::Result<Option<Status>> {
        let ring = self.region.keyring();
        let spec = spec.encode();
        Ok(ring
            .entries(&ring.lock.lock()?)?
            .into_iter()
            .find(|entry| entry.spec == spec)
            .map(|entry| {
                let users = entry.users.unwrap_or_default();
                Status {
                    users: users.len() as u32,
                    added_by_self: users.contains(&user),
                }
            }))
    }

    /// Applies a change to the keyring and the roots, after dropping the
    /// roots that are gone, then publishes the generation and the number of
    /// absent keys if anything changed (or nothing was published since the
    /// boot, generation 0).
    pub(super) fn change<T>(
        &self,
        apply: impl FnOnce(&mut Vec<Entry>, &mut Vec<Root>) -> io::Result<T>,
    ) -> io::Result<T> {
        let _lock = self.region.keyring().lock.lock()?;
        let ring = self.region.keyring();
        let mut entries = ring.entries(&_lock)?;
        let keys = entries.clone();
        let before = self.roots()?;
        let mut roots = Vec::new();
        for root in &before {
            if live(root, self.fsid)? {
                roots.push(root.clone());
            }
        }
        let result = apply(&mut entries, &mut roots)?;
        if entries == keys && roots == before && ring.generation() != 0 {
            return Ok(result);
        }
        let text: String = entries
            .iter()
            .map(|entry| {
                let mut line = entry.spec.clone();
                for user in entry.users.iter().flatten() {
                    line.push_str(&format!(" {user}"));
                }
                line + "\n"
            })
            .collect();
        ring.stage(&text, &_lock)?;
        if roots != before {
            let text: String = roots
                .iter()
                .map(|root| format!("{} {}\n", root.spec, root.inode))
                .collect();
            replace(&self.table.with_file_name(TABLE_NEXT), &self.table, &text)?;
        }
        let mut absent: Vec<&String> = roots
            .iter()
            .map(|root| &root.spec)
            .filter(|spec| !entries.iter().any(|entry| &entry.spec == *spec))
            .collect();
        absent.sort();
        absent.dedup();
        let next = (ring.generation() & !1).wrapping_add(2) | u64::from(!absent.is_empty());
        ring.generation.store(next, Ordering::Release);
        Ok(result)
    }

    /// Drops the root `inode` if it is one and is gone (its last link was
    /// just removed).
    pub fn removed(&self, inode: u64) -> io::Result<()> {
        if self.roots()?.iter().any(|root| root.inode == inode) {
            self.change(|_, _| Ok(()))?;
        }
        Ok(())
    }

    /// The table of policy roots: one line each, its key's encoded
    /// specifier and its inode number.
    pub(super) fn roots(&self) -> io::Result<Vec<Root>> {
        let mut text = String::new();
        match open(&self.table, false) {
            Ok(mut file) => file.read_to_string(&mut text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        text.lines()
            .map(|line| {
                let (spec, inode) = line
                    .split_once(' ')
                    .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
                let inode = inode
                    .parse()
                    .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                Ok(Root {
                    spec: spec.to_string(),
                    inode,
                })
            })
            .collect()
    }
}
