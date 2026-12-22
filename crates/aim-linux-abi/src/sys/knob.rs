//! Kernel files whose writes act rather than store: selinuxfs's `access`
//! transaction, a thread's `comm`, a device's `uevent`.
//!
//! The shared open description stores the serialized owner and reply.
use crate::errno::Errno;

/// The owner of the open file, independent of the process writing it.
/// Fork carries this identity, never a callback or the opener's credentials.
#[derive(Debug, PartialEq, Eq)]
pub enum Knob {
    MemfdNoexec,
    Ipv6(super::ipv6conf::Scope, String),
    SelinuxAttr(i32, String),
    SelinuxAccess,
    SelinuxContext,
    OomScoreAdj(i32),
    TimerSlack(i32, i32),
    Comm(i32),
    Uevent(super::uevent::Device),
    FuseAbort(super::fuse::SessionKey),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Unsigned(u64),
    Signed(i32),
    Access,
}

impl Knob {
    pub(super) fn request(&self, bytes: &[u8]) -> Result<Option<Reply>, Errno> {
        match self {
            Self::MemfdNoexec => {
                super::memfd::write_noexec(bytes).map(|v| Some(Reply::Unsigned(v.into())))
            }
            Self::Ipv6(scope, name) => {
                super::ipv6conf::write(*scope, name, bytes).map(|v| v.map(Reply::Signed))
            }
            Self::SelinuxAttr(opener, name) => {
                super::selinuxfs::write_attr(*opener, name, bytes).map(|()| None)
            }
            Self::SelinuxAccess => Ok(Some(Reply::Access)),
            // With no policy loaded every context is valid.
            Self::SelinuxContext => Ok(None),
            Self::OomScoreAdj(pid) => super::cred::write_oom_score_adj(*pid, bytes).map(|()| None),
            Self::TimerSlack(pid, tid) => {
                super::procfs::write_slack(*pid, *tid, bytes).map(|v| Some(Reply::Unsigned(v)))
            }
            Self::Comm(tid) => super::procfs::write_comm(*tid, bytes).map(|()| None),
            Self::Uevent(dev) => super::uevent::synthesize(dev, bytes).map(|()| None),
            Self::FuseAbort(key) => super::fuse::abort(key).map(|()| None),
        }
    }
}

pub(super) fn save(k: &Knob, w: &mut super::fork_state::Writer) {
    match k {
        Knob::MemfdNoexec => w.u32(0),
        Knob::Ipv6(scope, name) => {
            w.u32(1);
            match scope {
                super::ipv6conf::Scope::All => w.u32(0),
                super::ipv6conf::Scope::Default => w.u32(1),
                super::ipv6conf::Scope::Dev(index) => {
                    w.u32(2);
                    w.u32(*index);
                }
            }
            w.str(name);
        }
        Knob::SelinuxAttr(opener, name) => {
            w.u32(2);
            w.i32(*opener);
            w.str(name);
        }
        Knob::SelinuxAccess => w.u32(3),
        Knob::SelinuxContext => w.u32(4),
        Knob::OomScoreAdj(pid) => {
            w.u32(5);
            w.i32(*pid);
        }
        Knob::TimerSlack(pid, tid) => {
            w.u32(9);
            w.i32(*pid);
            w.i32(*tid);
        }
        Knob::Comm(tid) => {
            w.u32(6);
            w.i32(*tid);
        }
        Knob::Uevent(dev) => {
            w.u32(7);
            w.str(&dev.devpath);
            w.str(&dev.subsystem);
            w.seq(dev.env.iter(), |w, v| w.str(v));
        }
        Knob::FuseAbort(key) => {
            w.u32(8);
            w.path(key.transport());
        }
    }
}

pub(super) fn load(r: &mut super::fork_state::Reader) -> Option<Knob> {
    let k = match r.u32() {
        0 => Knob::MemfdNoexec,
        1 => {
            let scope = match r.u32() {
                0 => super::ipv6conf::Scope::All,
                1 => super::ipv6conf::Scope::Default,
                2 => super::ipv6conf::Scope::Dev(r.u32()),
                _ => {
                    r.invalidate();
                    return None;
                }
            };
            Knob::Ipv6(scope, r.str())
        }
        2 => Knob::SelinuxAttr(r.i32(), r.str()),
        3 => Knob::SelinuxAccess,
        4 => Knob::SelinuxContext,
        9 => Knob::TimerSlack(r.i32(), r.i32()),
        5 => Knob::OomScoreAdj(r.i32()),
        6 => Knob::Comm(r.i32()),
        7 => Knob::Uevent(super::uevent::Device {
            devpath: r.str(),
            subsystem: r.str(),
            env: r.seq(|r| r.str()),
        }),
        8 => Knob::FuseAbort(super::fuse::SessionKey::from_transport(r.path())),
        _ => {
            r.invalidate();
            return None;
        }
    };
    r.intact().then_some(k)
}

#[cfg(test)]
mod tests {
    use super::super::{control, fdtab::Kind};
    use super::super::{
        fdtab,
        fork_state::{Reader, Writer},
        ipv6conf::Scope,
    };
    use super::*;
    use crate::errno;
    use std::sync::Arc;

    #[test]
    fn fork_preserves_every_owner_and_rejects_damage() {
        let owners = [
            Knob::MemfdNoexec,
            Knob::Ipv6(Scope::All, "forwarding".into()),
            Knob::Ipv6(Scope::Default, "hop_limit".into()),
            Knob::Ipv6(Scope::Dev(2), "stable_secret".into()),
            Knob::SelinuxAttr(43, "current".into()),
            Knob::SelinuxAccess,
            Knob::SelinuxContext,
            Knob::OomScoreAdj(43),
            Knob::TimerSlack(43, 44),
            Knob::Comm(44),
            Knob::Uevent(super::super::uevent::Device {
                devpath: "/devices/virtual/input/input0/event0".into(),
                subsystem: "input".into(),
                env: vec!["MAJOR=13".into(), "MINOR=64".into()],
            }),
            Knob::FuseAbort(super::super::fuse::SessionKey::from_transport(
                "/runtime/fuse/socket".into(),
            )),
        ];
        for owner in owners {
            let mut w = Writer::default();
            save(&owner, &mut w);
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            assert_eq!(load(&mut r).unwrap(), owner);
            assert!(r.ok());
            for end in 0..bytes.len() {
                let mut r = Reader::new(&bytes[..end]);
                assert!(load(&mut r).is_none(), "{owner:?}: {end}");
                assert!(!r.intact());
            }
        }
        for tags in [[99, 0], [1, 99]] {
            let mut w = Writer::default();
            for tag in tags {
                w.u32(tag);
            }
            let bytes = w.into_bytes();
            let mut r = Reader::new(&bytes);
            assert!(load(&mut r).is_none());
            assert!(!r.intact());
        }
    }

    #[test]
    fn restored_handlers_validate_and_answer_transactions() {
        let mut w = Writer::default();
        save(&Knob::SelinuxAccess, &mut w);
        let bytes = w.into_bytes();
        let k = load(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(k.request(b"request").unwrap().unwrap(), Reply::Access);
        let mut w = Writer::default();
        save(&Knob::Comm(i32::MAX), &mut w);
        let bytes = w.into_bytes();
        let k = load(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(k.request(b"name"), Err(errno::EINVAL));
        let mut w = Writer::default();
        save(&Knob::SelinuxAttr(-1, "current".into()), &mut w);
        let bytes = w.into_bytes();
        let k = load(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(k.request(b"u:r:child:s0"), Err(errno::EPERM));
    }

    #[test]
    fn fork_table_restores_aliases_and_current_writer_checks() {
        const TEST: &str =
            "sys::knob::tests::fork_table_restores_aliases_and_current_writer_checks";
        const CHILD: &str = "knob-fork-table-child";
        if !std::env::args().any(|arg| arg == CHILD) {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--skip", CHILD])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = super::super::shared_files::opened(control::transaction(
            "/sys/fs/selinux/access",
            b"",
            2 | super::super::fs::O_CLOEXEC,
            Some(Knob::SelinuxAccess),
        )) as i32;
        assert!(fd >= 0);
        let alias = super::super::fs::dup([fd as u64, 0, 0, 0, 0, 0]) as i32;
        assert!(alias >= 0);
        let noexec = super::super::shared_files::opened(control::transaction(
            "/proc/sys/vm/memfd_noexec",
            b"0\n",
            2,
            Some(Knob::MemfdNoexec),
        )) as i32;
        assert!(noexec >= 0);
        let mut w = Writer::default();
        fdtab::fork_save(&mut w);
        // Replace the in-process kinds to prove restore reconstructs them.
        for fd in [fd, alias, noexec] {
            fdtab::insert(fd, Kind::Random);
        }
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        fdtab::fork_restore(&mut r);
        assert!(r.ok(), "{}", r.diagnostic());
        let Some(Kind::Snapshot(original)) = fdtab::get(fd) else {
            panic!("lost knob");
        };
        let Some(Kind::Snapshot(copy)) = fdtab::get(alias) else {
            panic!("lost alias");
        };
        let Some(Kind::Snapshot(sysctl)) = fdtab::get(noexec) else {
            panic!("lost sysctl");
        };
        assert!(Arc::ptr_eq(&original, &copy));
        assert!(!Arc::ptr_eq(&original, &sysctl));
        assert_eq!(&*original.name, "/sys/fs/selinux/access");
        assert_eq!(&*sysctl.name, "/proc/sys/vm/memfd_noexec");
        // SAFETY: querying flags of our live descriptors.
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        assert_eq!(
            unsafe { libc::fcntl(noexec, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let req = b"request";
        let iov = libc::iovec {
            iov_base: req.as_ptr().cast_mut().cast(),
            iov_len: req.len(),
        };
        let mut reply = [0u8; 64];
        for _ in 0..2 {
            assert_eq!(
                control::snapshot_write(&copy, alias, &[iov]),
                req.len() as i64
            );
            let output = libc::iovec {
                iov_base: reply.as_mut_ptr().cast(),
                iov_len: reply.len(),
            };
            let n = control::snapshot_read(&original, fd, &[output], None);
            assert!(n >= 0);
            assert_eq!(&reply[..n as usize], b"ffffffff ffffffff 0 ffffffff 0 0");
            assert_eq!(control::snapshot_read(&copy, alias, &[output], None), 0);
        }
        // The deserialized owner must consult the writer, not saved credentials.
        let mut id = super::super::cred::current();
        id.cap_eff &= !(1 << super::super::cred::CAP_SYS_ADMIN);
        super::super::cred::init(id, None);
        assert_eq!(
            control::snapshot_write(
                &sysctl,
                noexec,
                &[libc::iovec {
                    iov_base: b"0".as_ptr().cast_mut().cast(),
                    iov_len: 1
                }]
            ),
            -(errno::EPERM as i64)
        );
        assert_eq!(
            control::snapshot_write(
                &sysctl,
                noexec,
                &[libc::iovec {
                    iov_base: b"junk".as_ptr().cast_mut().cast(),
                    iov_len: 4
                }]
            ),
            -(errno::EPERM as i64)
        );
        for fd in [fd, alias, noexec] {
            assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
        }
    }
}
