//! The pager's state across a fork.

use super::*;

pub(super) struct ForkMapping {
    pub(super) base: u64,
    pub(super) length: u64,
    pub(super) offset: u64,
    pub(super) shared: bool,
    pub(super) source: Arc<Source>,
    pub(super) pages: Vec<PageState>,
}

pub struct ForkSnapshot {
    mappings: Vec<ForkMapping>,
    carriers: Vec<crate::sys::fdtab::ForkPrivateFd>,
}

/// The page states of every mapping, held still ([`ForkSnapshot::freeze`]).
pub struct Frozen {
    _pages: Vec<std::sync::MutexGuard<'static, Vec<PageState>>>,
    _mappings: std::sync::MutexGuard<'static, Vec<Registration>>,
}

impl ForkSnapshot {
    pub fn capture() -> io::Result<Self> {
        let mappings: Vec<ForkMapping> = MAPPINGS
            .lock()
            .unwrap()
            .iter()
            .map(|registration| {
                let map = unsafe { &*registration.mapping };
                ForkMapping {
                    base: map.base,
                    length: map.length,
                    offset: map.offset,
                    shared: map.shared,
                    source: map.source.clone(),
                    pages: map.operation.lock().unwrap().clone(),
                }
            })
            .collect();
        let mut carriers = Vec::new();
        let mut targets = std::collections::BTreeSet::new();
        for mapping in &mappings {
            use std::os::fd::AsRawFd;
            for descriptor in [
                Some(mapping.source.data.as_fd()),
                mapping.source.description.as_ref().and_then(|description| {
                    description
                        .writer
                        .as_ref()
                        .map(|writer| writer.descriptor())
                }),
            ]
            .into_iter()
            .flatten()
            {
                if targets.insert(descriptor.as_raw_fd()) {
                    carriers.push(
                        crate::sys::fdtab::hold_fork_private(descriptor)
                            .map_err(io::Error::from_raw_os_error)?,
                    );
                }
            }
        }
        Ok(Self { mappings, carriers })
    }
    /// Read the page states again and hold them still, no page faulted in
    /// or discarded, until the result is dropped: the fork copies the
    /// memory they describe meanwhile. The caller holds the VM epoch
    /// exclusively since [`capture`](Self::capture), so the mappings are
    /// the ones captured.
    pub fn freeze(&mut self) -> io::Result<Frozen> {
        let mappings = MAPPINGS.lock().unwrap();
        let pages: Vec<_> = mappings
            .iter()
            .map(|registration| unsafe { &*registration.mapping }.operation.lock().unwrap())
            .collect();
        if pages.len() != self.mappings.len() {
            return Err(io::Error::from_raw_os_error(libc::EBUSY));
        }
        for ((mapping, registration), held) in
            self.mappings.iter_mut().zip(mappings.iter()).zip(&pages)
        {
            if unsafe { &*registration.mapping }.base != mapping.base {
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
            mapping.pages = (*held).clone();
        }
        Ok(Frozen {
            _pages: pages,
            _mappings: mappings,
        })
    }
    /// Physical carriers only; the spawn owner must never publish them as guest FDs.
    pub fn private_fds(&self) -> Vec<(i32, i32)> {
        use std::os::fd::AsRawFd;
        self.carriers
            .iter()
            .map(|carrier| (carrier.source().as_raw_fd(), carrier.target()))
            .collect()
    }
    pub fn write(&self, w: &mut crate::sys::fork_state::Writer) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let identities = self
            .mappings
            .iter()
            .map(|mapping| mapping.source.identity())
            .collect::<io::Result<Vec<_>>>()?;
        w.seq(
            self.mappings.iter().zip(identities.iter()),
            |w, (mapping, identity)| {
                w.u64(mapping.base);
                w.u64(mapping.length);
                w.u64(mapping.offset);
                w.bool(mapping.shared);
                w.bool(mapping.source.proof.is_some());
                w.opt(mapping.source.extent, |w, (start, end)| {
                    w.u64(start);
                    w.u64(end);
                });
                w.opt(mapping.source.derivative.as_ref(), |w, artifact| {
                    let binding = artifact.binding();
                    w.u64(match artifact {
                        Derivative::Artifact(_) => 0,
                        Derivative::Rewrite(_) => 1,
                        Derivative::Composed(_) => 2,
                    });
                    w.u64(binding.source_offset);
                    w.u64(binding.source_length);
                    w.u64(binding.translator_version as u64);
                    w.u64(binding.ctr_el0 as u64);
                    for digest in [
                        &binding.original_sha256,
                        &binding.expected_output_sha256,
                        &binding.expected_sites_sha256,
                    ] {
                        w.bytes(digest.as_bytes());
                    }
                    let pages = match artifact {
                        Derivative::Rewrite(pages) => Some(pages),
                        Derivative::Composed(pages) => Some(&pages.rewrite),
                        _ => None,
                    };
                    if let Some(pages) = pages {
                        w.u64(pages.bias);
                        w.seq(pages.words.iter(), |w, &(offset, word)| {
                            w.u64(offset);
                            w.u64(word as u64);
                        });
                    }
                });
                w.i32(mapping.source.data.as_raw_fd());
                w.bytes(&identity.to_bytes());
                w.opt(mapping.source.description.as_ref(), |w, description| {
                    w.u64(description.flags);
                    w.opt(description.writer.as_ref(), |w, writer| {
                        w.i32(writer.descriptor().as_raw_fd())
                    });
                });
                w.seq(mapping.pages.iter(), |w, page| {
                    w.bool(page.ready);
                    w.i32(page.protection);
                });
            },
        );
        Ok(())
    }
    pub fn restore(r: &mut crate::sys::fork_state::Reader) -> io::Result<Vec<i32>> {
        use std::os::fd::{AsFd, FromRawFd};
        let records = r.seq(|r| {
            let base = r.u64();
            let length = r.u64();
            let offset = r.u64();
            let shared = r.bool();
            let enabled = r.bool();
            let extent = r.opt(|r| (r.u64(), r.u64()));
            let derived = r.opt(|r| {
                let kind = r.u64();
                let binding = (
                    r.u64(),
                    r.u64(),
                    r.u64(),
                    r.u64(),
                    r.bytes(),
                    r.bytes(),
                    r.bytes(),
                );
                let words = if kind > 0 {
                    Some((r.u64(), r.seq(|r| (r.u64(), r.u64()))))
                } else {
                    None
                };
                (kind, binding, words)
            });
            let fd = r.i32();
            let identity = r.bytes();
            let description = r.opt(|r| (r.u64(), r.opt(|r| r.i32())));
            let pages = r.seq(|r| PageState {
                ready: r.bool(),
                protection: r.i32(),
            });
            (
                base,
                length,
                offset,
                shared,
                enabled,
                extent,
                derived,
                fd,
                identity,
                description,
                pages,
            )
        });
        let mut consumed = std::collections::BTreeSet::new();
        for (
            base,
            length,
            offset,
            shared,
            enabled,
            extent,
            derived,
            fd,
            identity,
            description,
            pages,
        ) in records
        {
            let Some((flags, writer)) = description else {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            };
            let data = PrivateFd::allocate(|| {
                let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
                if copy < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(copy) })
            })?;
            if Identity::from_fd(data.as_fd())?.to_bytes().to_vec() != identity {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            let description = crate::sys::regular_file::restore(fd, flags, writer)
                .map_err(io::Error::from_raw_os_error)?;
            consumed.insert(fd);
            if let Some(writer) = writer {
                consumed.insert(writer);
            }
            let proof = description
                .store
                .lookup(description.identity)
                .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            if enabled != proof.is_some() {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            if pages.len() != (length / PAGE) as usize {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            let protection = pages.last().map_or(libc::PROT_READ, |page| page.protection);
            let mut source = Source::original(
                data,
                proof.map(Arc::new),
                Some(description.clone()),
                MappingCache::runtime()?,
                extent,
            );
            if let Some((
                kind,
                (source_offset, source_length, version, ctr, original_sha, output_sha, sites_sha),
                words,
            )) = derived
            {
                let original = Arc::new(
                    crate::sys::verified_source::VerifiedSource::from_descriptor(
                        source.data.as_fd(),
                        Some(description),
                    )
                    .map_err(io::Error::from_raw_os_error)?,
                );
                let expected = crate::xrt::DerivationBinding {
                    original_identity: source.identity()?,
                    source_offset,
                    source_length,
                    translator_version: u32::try_from(version)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                    ctr_el0: u32::try_from(ctr)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                    original_sha256: String::from_utf8(original_sha)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                    expected_output_sha256: String::from_utf8(output_sha)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                    expected_sites_sha256: String::from_utf8(sites_sha)
                        .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?,
                };
                let plan = if kind == 0 {
                    crate::xrt::prepare_verified_exec(
                        original,
                        std::path::Path::new(""),
                        source_offset,
                        source_length,
                    )
                } else {
                    crate::xrt::verified::prepare_verified_rewrite(
                        original,
                        std::path::Path::new(""),
                        &(source_offset..source_offset + source_length),
                    )
                    .map(crate::xrt::VerifiedExecPlan::Rewrite)
                }
                .map_err(io::Error::from_raw_os_error)?;
                source = match (plan, words) {
                    (crate::xrt::VerifiedExecPlan::Translated(artifact), None)
                        if kind == 0 && artifact.binding == expected =>
                    {
                        source.with_derivative(artifact)?
                    }
                    (crate::xrt::VerifiedExecPlan::Rewrite(plan), Some((bias, words)))
                        if (kind == 1 || kind == 2) && plan.binding == expected =>
                    {
                        let words = words
                            .into_iter()
                            .map(|(offset, word)| {
                                u32::try_from(word)
                                    .map(|word| (offset, word))
                                    .map_err(|_| io::Error::from_raw_os_error(libc::EIO))
                            })
                            .collect::<io::Result<Vec<_>>>()?;
                        {
                            let pages = Arc::new(RewritePages::restore(plan, bias, words)?);
                            if kind == 2 {
                                source.with_composed(ComposedPages::new(pages)?)?
                            } else {
                                source.with_rewrite(pages)?
                            }
                        }
                    }
                    _ => return Err(io::Error::from_raw_os_error(libc::EIO)),
                };
            }
            let mapping = register(base, length, offset, protection, shared, Arc::new(source))?;
            *unsafe { &*mapping.mapping }.operation.lock().unwrap() = pages;
            retain(mapping);
        }
        Ok(consumed.into_iter().collect())
    }
}
