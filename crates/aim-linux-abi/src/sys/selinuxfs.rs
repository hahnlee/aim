//! SELinux as the device runs it (ADR 0012: permissive), as far as
//! libselinux's `selinux_check_access` needs it:
//!
//! - selinuxfs at `/sys/fs/selinux` (libselinux finds it by its statfs
//!   magic) with `status` (the page `selinux_status_open` maps), `enforce`
//!   = 0 and `deny_unknown` = 0;
//! - `policyvers`: the newest policy format Linux loads, which libvintf
//!   checks against the framework matrix's `kernel-sepolicy-version`
//!   (without it libselinux answers 15, and ActivityManager warns of an
//!   inconsistent build);
//! - `class/<name>/index` and `class/<name>/perms/<perm>` for the classes
//!   of the image's policy (`plat_sepolicy.cil`, numbered as the kernel
//!   numbers the loaded policy), so every class is known;
//! - `access`, the transaction that computes a decision: every permission
//!   is allowed;
//! - `context`, which `security_check_context` writes: every context is
//!   valid;
//! - `/proc/<self>/attr/current`: the process's context (the identity's
//!   seclabel), which a write changes (`setcon`, zygote's
//!   `selinux_android_setcontext`); the other attributes (`exec`,
//!   `fscreate`, `keycreate`, `sockcreate`) keep what was written.

use std::sync::{Mutex, OnceLock};

use super::dir::{self, Entry};
use super::procfs::Node;

pub const SELINUX_MAGIC: u64 = 0xf97c_ff8c;
const MOUNT: &str = "/sys/fs/selinux";
const PAGE: usize = 16384;
/// Where the classes and permissions come from.
const POLICY: &str = "/system/etc/selinux/plat_sepolicy.cil";
/// `POLICYDB_VERSION_MAX` of Linux 6.12 (`POLICYDB_VERSION_COMP_FTRANS`).
const POLICY_VERSION: &[u8] = b"33";
/// `access`'s reply: allowed, decided, auditallow, auditdeny, seqno, flags.
const ALLOW_ALL: &[u8] = b"ffffffff ffffffff 0 ffffffff 0 0";

/// The statfs type of `guest`, if it is on selinuxfs.
pub fn statfs_magic(guest: &str) -> Option<u64> {
    (guest == MOUNT || guest.strip_prefix(MOUNT)?.starts_with('/')).then_some(SELINUX_MAGIC)
}

const ATTRS: [&str; 5] = ["current", "exec", "fscreate", "keycreate", "sockcreate"];

/// Written attributes other than `current`.
static WRITTEN: Mutex<Vec<(&'static str, Vec<u8>)>> = Mutex::new(Vec::new());

/// The attribute `guest` names, if it is this process's (or thread's).
fn own_attr(guest: &str) -> Option<&'static str> {
    let rest = guest.strip_prefix("/proc/")?;
    let (who, name) = rest.split_once("/attr/")?;
    let name = ATTRS.into_iter().find(|a| *a == name)?;
    let pid = super::process::getpid().to_string();
    let who = match who.split_once("/task/") {
        Some((p, t)) if t.bytes().all(|b| b.is_ascii_digit()) => p,
        Some(_) => return None,
        None => who,
    };
    (who == "self" || who == "thread-self" || who == pid).then_some(name)
}

fn attr_value(name: &str) -> Vec<u8> {
    if name == "current" {
        let mut bytes = super::cred::seclabel().into_bytes();
        bytes.push(0);
        return bytes;
    }
    let written = WRITTEN.lock().unwrap();
    written
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// A write to an attribute file: a whole context, NUL-terminated or not.
pub(super) fn write_attr(opener: i32, name: &str, bytes: &[u8]) -> Result<(), crate::errno::Errno> {
    // Linux proc_pid_attr_write requires the opener's mm; fork has a new one.
    if opener != super::process::getpid() as i32 {
        return Err(crate::errno::EPERM);
    }
    let name = ATTRS
        .into_iter()
        .find(|a| *a == name)
        .ok_or(crate::errno::EINVAL)?;
    let text = bytes
        .split(|&b| b == 0 || b == b'\n')
        .next()
        .unwrap_or_default();
    if name == "current" {
        if let Ok(label) = std::str::from_utf8(text)
            && !label.is_empty()
        {
            super::cred::set_seclabel(label);
        }
    } else {
        let mut written = WRITTEN.lock().unwrap();
        written.retain(|(n, _)| *n != name);
        written.push((name, text.to_vec()));
    }
    Ok(())
}

pub(super) fn access_reply() -> Vec<u8> {
    ALLOW_ALL.to_vec()
}

pub(super) const STATUS: &str = "/sys/fs/selinux/status";
const O_ACCMODE: u64 = 3;

/// `openat` of a file served here rather than as a `/sys` node; None for
/// other paths.
pub fn open(guest: &str, flags: u64) -> Option<i64> {
    if let Some(name) = own_attr(guest) {
        let value = attr_value(name);
        return Some(if flags & O_ACCMODE != 0 {
            super::control::transaction(
                guest,
                &value,
                flags,
                Some(super::knob::Knob::SelinuxAttr(
                    super::process::getpid() as i32,
                    name.into(),
                )),
            )
        } else {
            super::control::snapshot(guest, &value, flags)
        });
    }
    match guest.strip_prefix(MOUNT)? {
        "/status" => {
            // struct selinux_kernel_status: version 1, sequence 0 (stable),
            // enforcing 0, policyload 0, deny_unknown 0.
            let mut page = vec![0u8; PAGE];
            page[0..4].copy_from_slice(&1u32.to_le_bytes());
            Some(super::control::snapshot(guest, &page, flags))
        }
        "/access" => Some(super::control::transaction(
            guest,
            b"",
            flags,
            Some(super::knob::Knob::SelinuxAccess),
        )),
        // With no policy loaded every context is valid.
        "/context" => Some(super::control::transaction(
            guest,
            b"",
            flags,
            Some(super::knob::Knob::SelinuxContext),
        )),
        _ => None,
    }
}

/// A class: its name and permissions, in value order (value = index + 1).
struct Class {
    name: String,
    perms: Vec<String>,
}

/// The classes in `classorder` order (index = position + 1), from the
/// policy's `common`, `class`, `classcommon` and `classorder` statements.
fn parse(cil: &str) -> Vec<Class> {
    use std::collections::HashMap;
    let mut commons: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut own: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut inherits: HashMap<&str, &str> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for line in cil.lines() {
        let words = |s: &'static str| {
            let rest = line.strip_prefix(s)?;
            Some(
                rest.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<&str>>(),
            )
        };
        if let Some(w) = words("(common ") {
            if let Some((n, p)) = w.split_first() {
                commons.insert(n, p.to_vec());
            }
        } else if let Some(w) = words("(classcommon ") {
            if let [c, common] = w[..] {
                inherits.insert(c, common);
            }
        } else if let Some(w) = words("(classorder ") {
            order.extend(w.into_iter().filter(|&c| c != "unordered"));
        } else if let Some(w) = words("(class ")
            && let Some((n, p)) = w.split_first()
        {
            own.insert(n, p.to_vec());
        }
    }
    order
        .into_iter()
        .map(|name| {
            let common = inherits.get(name).and_then(|c| commons.get(c));
            let perms = common
                .into_iter()
                .flatten()
                .chain(own.get(name).into_iter().flatten())
                .map(|p| p.to_string())
                .collect();
            Class {
                name: name.to_string(),
                perms,
            }
        })
        .collect()
}

fn classes() -> &'static [Class] {
    static CLASSES: OnceLock<Vec<Class>> = OnceLock::new();
    CLASSES.get_or_init(|| {
        let (host, _) = crate::vfs::lookup(POLICY);
        std::fs::read_to_string(host).map_or(Vec::new(), |s| parse(&s))
    })
}

fn names<'a>(list: impl Iterator<Item = &'a str>, ty: u8) -> Vec<Entry> {
    list.map(|n| Entry::new(1, ty, n)).collect()
}

/// The node at `rest`, the path below `/sys/fs/selinux` ("" for the mount).
pub fn node(rest: &str, listed: bool) -> Option<Node> {
    let rest = rest.trim_start_matches('/');
    Some(match rest {
        "" | "class" if !listed => Node::Dir(Vec::new()),
        "" => Node::Dir(
            [
                ("access", dir::DT_REG),
                ("class", dir::DT_DIR),
                ("deny_unknown", dir::DT_REG),
                ("enforce", dir::DT_REG),
                ("policyvers", dir::DT_REG),
                ("status", dir::DT_REG),
            ]
            .iter()
            .map(|(n, t)| Entry::new(1, *t, *n))
            .collect(),
        ),
        "enforce" | "deny_unknown" => Node::File(b"0".to_vec()),
        "policyvers" => Node::File(POLICY_VERSION.to_vec()),
        "status" | "access" => Node::File(Vec::new()),
        "class" => Node::Dir(names(
            classes().iter().map(|c| c.name.as_str()),
            dir::DT_DIR,
        )),
        _ => {
            let c = rest.strip_prefix("class/")?;
            let (name, tail) = c.split_once('/').unwrap_or((c, ""));
            let (i, c) = classes().iter().enumerate().find(|(_, c)| c.name == name)?;
            match tail {
                "" | "perms" if !listed => Node::Dir(Vec::new()),
                "" => Node::Dir(vec![
                    Entry::new(1, dir::DT_REG, "index"),
                    Entry::new(1, dir::DT_DIR, "perms"),
                ]),
                "index" => Node::File((i + 1).to_string().into_bytes()),
                "perms" => Node::Dir(names(c.perms.iter().map(|p| p.as_str()), dir::DT_REG)),
                _ => {
                    let p = tail.strip_prefix("perms/")?;
                    let v = c.perms.iter().position(|x| x == p)?;
                    Node::File((v + 1).to_string().into_bytes())
                }
            }
        }
    })
}

/// Fork: the written attributes (a task's `exec`, `fscreate`, ...
/// contexts are inherited).
pub(super) fn fork_save(w: &mut super::fork_state::Writer) {
    let v = WRITTEN.lock().unwrap();
    w.seq(v.iter(), |w, (name, value)| {
        w.str(name);
        w.bytes(value);
    });
}

pub(super) fn fork_restore(r: &mut super::fork_state::Reader) {
    let v = r.seq(|r| (r.str(), r.bytes()));
    let mut written = WRITTEN.lock().unwrap();
    for (name, value) in v {
        if let Some(n) = ATTRS.into_iter().find(|a| *a == name) {
            written.push((n, value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libvintf's runtime check needs `kernel-sepolicy-version` 30 or
    /// newer from the Android 16 framework matrix.
    #[test]
    fn status_maps_only_the_read_only_payload() {
        use super::super::{fdtab, mem};
        if fdtab::isolated_kernel_test(
            "sys::selinuxfs::tests::status_maps_only_the_read_only_payload",
        ) {
            return;
        }
        let _view = crate::vfs::test_view();
        let fd = super::open(super::STATUS, 0).unwrap();
        fdtab::publish_guest(fd as i32).unwrap();
        assert!(fd >= 0);
        let at = mem::mmap([0, 4096, 1, 1, fd as u64, 0]);
        assert!(at > 0, "{at}");
        assert_eq!(unsafe { (at as *const u32).read() }, 1);
        assert!(mem::mprotect([at as u64, 16384, 3, 0, 0, 0]) < 0);
        assert!(mem::mmap([0, 4096, 1, 1, fd as u64, 16384]) < 0);
        fdtab::on_close(fd as i32);
        unsafe {
            libc::close(fd as i32);
        }
        assert_eq!(
            mem::munmap(
                &unsafe { std::mem::zeroed() },
                [at as u64, 16384, 0, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn policyvers_is_a_current_kernels() {
        let Some(Node::File(v)) = node("policyvers", true) else {
            panic!("no policyvers");
        };
        let v: u32 = std::str::from_utf8(&v).unwrap().parse().unwrap();
        assert!(v >= 30, "{v}");
        let Some(Node::Dir(root)) = node("", true) else {
            panic!("no root");
        };
        assert!(root.iter().any(|e| e.name == b"policyvers"));
    }

    #[test]
    fn classes_are_numbered_as_the_kernel_loads_them() {
        let cil = "(common file (ioctl read write ))\n\
            (class file (execute_no_trans entrypoint ))\n\
            (class service_manager (add find list ))\n\
            (classcommon file file)\n\
            (classorder (security file service_manager ))\n\
            (class security (compute_av ))\n";
        let c = parse(cil);
        let names: Vec<&str> = c.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["security", "file", "service_manager"]);
        assert_eq!(
            c[1].perms,
            ["ioctl", "read", "write", "execute_no_trans", "entrypoint"]
        );
        assert_eq!(c[2].perms, ["add", "find", "list"]);
    }
}
