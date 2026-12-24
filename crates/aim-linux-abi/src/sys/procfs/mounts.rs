//! `mounts`, `mountinfo` and the block devices they name.

use super::nodes::BLOCK_MOUNTS;
use super::*;

/// Android's AID_READPROC.
pub(super) const READPROC: u32 = 3009;
/// The options of `/proc` itself (`proc_show_options`), as Android's
/// first-stage init, whose part guest-init has, mounts it.
pub(super) const PROC_OPTIONS: &str = ",gid=3009,hidepid=invisible";

/// The mount table: the read-only image at `/` and the path map's areas.
/// Each is `(source, target, fstype, options)`.
pub(super) fn mount_table(points: Vec<vfs::MountPoint>) -> Vec<(String, String, String, String)> {
    let blocks = block_hosts(&points);
    points
        .into_iter()
        .filter_map(|mp| mount_entry(mp, &blocks))
        .collect()
}

/// The hosts of the block areas, with their guest paths.
fn block_hosts(points: &[vfs::MountPoint]) -> Vec<(std::path::PathBuf, String)> {
    points
        .iter()
        .filter(|mp| {
            mp.area == vfs::Area::Writable
                && mp.source.is_none()
                && BLOCK_MOUNTS.contains(&mp.guest.as_str())
        })
        .map(|mp| (mp.host.clone(), mp.guest.clone()))
        .collect()
}

fn mount_entry(
    mp: vfs::MountPoint,
    blocks: &[(std::path::PathBuf, String)],
) -> Option<(String, String, String, String)> {
    let guest = mp.guest;
    // A cgroup v1 hierarchy: a `cgroup` filesystem with its controller
    // (`cgroup1_show_options`).
    if let Some(c) = mp
        .fstype
        .as_deref()
        .and_then(aim_storage::cgroup_v1::Controller::from_map_kind)
    {
        let options = format!("rw,nosuid,nodev,noexec,relatime,{}", c.mount_options());
        return Some(("none".into(), guest, "cgroup".into(), options));
    }
    // A kernel filesystem of the path map (cgroup2, bpf) or a mount the
    // process made.
    if let (Some(source), Some(fstype)) = (mp.source, mp.fstype) {
        let options = if mp.area == vfs::Area::Image {
            "ro,relatime"
        } else {
            "rw,nosuid,nodev,noexec,relatime"
        };
        return Some((source, guest, fstype, options.to_string()));
    }
    // A bind of a block area's directory (the `/data_mirror` binds of
    // `/data`) is that filesystem, as `show_vfsmnt` shows a bind mount's
    // superblock: its device, type and options.
    let block = blocks
        .iter()
        .find(|(host, _)| mp.area == vfs::Area::Writable && mp.host.starts_with(host))
        .map(|(_, block)| block.as_str());
    let (source, fstype, options) = match (mp.area, guest.as_str(), block) {
        (vfs::Area::Image, _, _) => ("/dev/root".into(), "erofs", "ro,relatime"),
        (vfs::Area::Kernfs, "/proc", _) => ("proc".into(), "proc", "rw,relatime"),
        (vfs::Area::Kernfs, "/sys", _) => {
            ("sysfs".into(), "sysfs", "rw,nosuid,nodev,noexec,relatime")
        }
        (vfs::Area::Writable, _, Some(block)) => (
            format!("/dev/block/by-name{block}"),
            "ext4",
            "rw,nosuid,nodev,noatime",
        ),
        (vfs::Area::Writable, _, None) => ("tmpfs".into(), "tmpfs", "rw,nosuid,relatime"),
        _ => return None,
    };
    Some((source, guest, fstype.to_string(), options.to_string()))
}

/// What a filesystem adds to the options of its mount.
fn superblock_options(fstype: &str) -> &'static str {
    if fstype == "proc" { PROC_OPTIONS } else { "" }
}

/// `/proc/<pid>/mounts`, as fstab(5) lines.
pub(super) fn mounts(points: Vec<vfs::MountPoint>) -> String {
    mount_table(points)
        .into_iter()
        .map(|(source, target, fstype, options)| {
            let own = superblock_options(&fstype);
            format!("{source} {target} {fstype} {options}{own} 0 0\n")
        })
        .collect()
}

/// The actual mount objects of the target process, including cloned IDs.
pub(super) fn mountinfo(points: Vec<vfs::MountPoint>) -> String {
    use std::os::unix::fs::MetadataExt;
    let blocks = block_hosts(&points);
    points.into_iter().filter_map(|point|{
        let id=point.id;let parent=point.parent;let root=point.root.clone();
        let mut propagation=String::new();if point.shared!=0{propagation.push_str(&format!(" shared:{}",point.shared));}if point.master!=0{propagation.push_str(&format!(" master:{}",point.master));}
        let device=std::fs::metadata(&point.host).map(|stat|crate::sys::regular_file::guest_device(stat.dev() as i32,point.host.as_os_str().as_encoded_bytes()) as u32 as u64).unwrap_or(0);
        mount_entry(point, &blocks).map(|(source,target,fstype,options)|{
            let rw=options.split(',').next().unwrap_or("rw");
            format!("{id} {parent} {}:{} {root} {target} {options}{propagation} - {fstype} {source} {rw}{}\n",(device>>24)&0xff,device&0xffffff,superblock_options(&fstype))
        })
    }).collect()
}

pub(super) fn process_mount_points(host_pid: i32) -> Result<Vec<vfs::MountPoint>, Errno> {
    if host_pid == pid() {
        vfs::refresh_fuse_mounts()?;
        return vfs::mount_points();
    }
    let table = crate::sys::cred::by_pid_dir().ok_or(errno::ESRCH)?;
    let process = aim_storage::process_namespace::ProcessIdentity::running(host_pid)
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    let id = aim_storage::process_namespace::mount_namespace_of(table, process)
        .map_err(|error| errno::from_darwin(error.raw_os_error().unwrap_or(libc::EIO)))?;
    vfs::namespace_mount_points(&id)
}
