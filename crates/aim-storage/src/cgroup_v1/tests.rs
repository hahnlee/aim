use super::*;

fn root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aim-cgroup-v1-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn lists_parse_and_print_as_bitmap_lists() {
    assert_eq!(parse_list("0-3,6", 32), Ok(vec![0, 1, 2, 3, 6]));
    assert_eq!(parse_list("0-7:2/4", 32), Ok(vec![0, 1, 4, 5]));
    assert_eq!(parse_list("3-1", 32), Err(EINVAL));
    assert_eq!(parse_list("40", 32), Err(ERANGE));
    assert_eq!(parse_list("", 32), Ok(vec![]));
    assert_eq!(format_list(&[0, 1, 2, 3, 6, 8, 9]), "0-3,6,8-9");
}

#[test]
fn integers_parse_as_kstrtoull() {
    assert_eq!(parse_int("12\n", false), Ok(12));
    assert_eq!(parse_int("0x10", false), Ok(16));
    assert_eq!(parse_int("010", false), Ok(8));
    assert_eq!(parse_int("-1", false), Err(EINVAL));
    assert_eq!(parse_int("-1", true), Ok(-1));
    assert_eq!(parse_int("1 ", false), Err(EINVAL));
    assert_eq!(parse_int("99999999999999999999", false), Err(ERANGE));
}

#[test]
fn files_follow_their_placement_and_access() {
    let root_files = files(Controller::Cpu, true);
    assert!(root_files.iter().any(|(n, ..)| n == "release_agent"));
    assert!(!root_files.iter().any(|(n, ..)| n == "cpu.uclamp.min"));
    let child = files(Controller::Cpu, false);
    assert!(
        child
            .iter()
            .any(|(n, _, m)| n == "cpu.uclamp.min" && *m == 0o644)
    );
    assert!(!child.iter().any(|(n, ..)| n == "cgroup.sane_behavior"));
    assert_eq!(file(Controller::Cpuset, false, "cpus"), Some(File::Cpus));
    assert_eq!(file(Controller::Cpuset, false, "cpuset.cpus"), None);
    assert!(
        files(Controller::Blkio, false)
            .iter()
            .any(|(n, _, m)| n == "blkio.reset_stats" && *m == 0o200)
    );
}

#[test]
fn uclamp_values_round_as_the_kernel_prints_them() {
    assert_eq!(uclamp_value("max").unwrap(), "max\n");
    assert_eq!(uclamp_value("1").unwrap(), "1.00\n");
    assert_eq!(uclamp_value("12.345").unwrap(), "12.35\n");
    assert_eq!(uclamp_value("99.99").unwrap(), "max\n");
    assert_eq!(uclamp_value("100.01"), Err(ERANGE));
    assert_eq!(uclamp_value("x"), Err(EINVAL));
}

#[test]
fn cpusets_validate_against_parent_children_and_tasks() {
    let top = root("cpuset");
    populate(Controller::Cpuset, &top, None).unwrap();
    let online = crate::kernfs::read_to_string(top.join("cpus")).unwrap();
    let a = top.join("a");
    fs::create_dir(&a).unwrap();
    populate(Controller::Cpuset, &a, Some(&top)).unwrap();
    assert_eq!(crate::kernfs::read_to_string(a.join("cpus")).unwrap(), "\n");
    let w = |dir: &Path, f, v: &str, populated| write(f, dir, &top, v.as_bytes(), 0, populated);
    assert_eq!(w(&top, File::Cpus, "0", false), Err(EACCES));
    w(&a, File::Mems, "0", false).unwrap();
    w(&a, File::Cpus, "0", true).unwrap();
    assert_eq!(w(&a, File::Cpus, "", true), Err(ENOSPC));
    assert_eq!(
        crate::kernfs::read_to_string(a.join("effective_cpus")).unwrap(),
        "0\n"
    );
    assert_eq!(w(&a, File::Mems, "1", false), Err(ERANGE));
    // A child must stay within its parent, the parent cover its children.
    let b = a.join("b");
    fs::create_dir(&b).unwrap();
    populate(Controller::Cpuset, &b, Some(&a)).unwrap();
    w(&b, File::Cpus, "0", false).unwrap();
    if online.trim() != "0" {
        assert_eq!(w(&b, File::Cpus, "1", false), Err(EACCES));
    }
    assert_eq!(w(&a, File::Cpus, "", false), Err(EBUSY));
    // clone_children copies the parent's masks into a new child.
    w(&a, File::CloneChildren, "1", false).unwrap();
    let c = a.join("c");
    fs::create_dir(&c).unwrap();
    populate(Controller::Cpuset, &c, Some(&a)).unwrap();
    assert_eq!(
        crate::kernfs::read_to_string(c.join("cpus")).unwrap(),
        "0\n"
    );
    assert_eq!(
        crate::kernfs::read_to_string(c.join("cgroup.clone_children")).unwrap(),
        "1\n"
    );
    fs::remove_dir_all(&top).unwrap();
}

#[test]
fn cpu_and_blkio_values_check_as_the_kernel() {
    let top = root("cpu");
    populate(Controller::Cpu, &top, None).unwrap();
    let g = top.join("g");
    fs::create_dir(&g).unwrap();
    populate(Controller::Cpu, &g, Some(&top)).unwrap();
    let w = |dir: &Path, f, v: &str| write(f, dir, &top, v.as_bytes(), 0, false);
    assert_eq!(w(&top, File::Shares, "512"), Err(EINVAL));
    w(&g, File::Shares, "1").unwrap();
    assert_eq!(
        crate::kernfs::read_to_string(g.join("cpu.shares")).unwrap(),
        "2\n"
    );
    assert_eq!(w(&g, File::Idle, "2"), Err(EINVAL));
    assert_eq!(w(&g, File::UclampLatencySensitive, "2"), Err(EINVAL));
    w(&g, File::UclampMin, "1").unwrap();
    assert_eq!(
        crate::kernfs::read_to_string(g.join("cpu.uclamp.min")).unwrap(),
        "1.00\n"
    );
    let blk = root("blkio");
    populate(Controller::Blkio, &blk, None).unwrap();
    let w = |f, v: &str, off| write(f, &blk, &blk, v.as_bytes(), off, false);
    w(File::PrioClass, "idle\n", 0).unwrap();
    assert_eq!(
        crate::kernfs::read_to_string(blk.join("blkio.prio.class")).unwrap(),
        "idle\n"
    );
    assert_eq!(w(File::PrioClass, "idle", 4), Err(EIO));
    assert_eq!(w(File::PrioClass, "fast", 0), Err(EINVAL));
    fs::remove_dir_all(&top).unwrap();
    fs::remove_dir_all(&blk).unwrap();
}

#[test]
fn membership_round_trips_and_names_groups() {
    let m = Membership {
        processes: vec![(100, (1, 2), "/background".into())],
        threads: vec![(131172, (1, 2), "/top-app/x".into())],
    };
    assert_eq!(Membership::parse(&m.text()), m);
    assert!(m.names("/background"));
    assert!(m.names("/top-app"));
    assert!(!m.names("/top"));
    assert!(m.names("/"));
    assert_eq!(group_path(Path::new("/r/a/b"), Path::new("/r")), "/a/b");
}

#[test]
fn thread_group_finds_the_first_entry_of_that_start() {
    let text = "P\t7\t1\t2\t/process\n\
                T\t7\t1\t2\n\
                T\t8\t1\t3\t/old\n\
                T\t8\t1\t2\t/top-app\n\
                T\t8\t1\t2\t/later\n";
    assert_eq!(Membership::thread_group(text, 8, (1, 2)), Some("/top-app"));
    assert_eq!(Membership::thread_group(text, 8, (1, 3)), Some("/old"));
    // A process entry and a malformed line are no thread's.
    assert_eq!(Membership::thread_group(text, 7, (1, 2)), None);
    assert!(!Membership::has_thread(text, 7));
    assert!(Membership::has_thread(text, 8));
    assert!(!Membership::has_thread("T\t8\t1\tbad\t/old", 8));
    assert_eq!(Membership::parse(text).threads.len(), 3);
}

#[test]
fn a_new_process_is_placed_in_an_existing_group_that_takes_tasks() {
    let dir = root("place");
    let cpuset = dir.join("cpuset");
    let group = cpuset.join("foreground");
    fs::create_dir_all(&group).unwrap();
    populate(Controller::Cpuset, &cpuset, None).unwrap();
    populate(Controller::Cpuset, &group, Some(&cpuset)).unwrap();
    let place = |group: &Path| place(Controller::Cpuset, &cpuset, group, (7, (1, 2)));
    let members = || Hierarchy::open(&cpuset).unwrap().membership().unwrap();

    assert_eq!(
        place(&cpuset.join("missing")).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    // A new cpuset has no cpus or mems.
    assert_eq!(place(&group).unwrap_err().raw_os_error(), Some(ENOSPC));
    assert_eq!(members(), "");
    crate::kernfs::write(group.join("cpus"), "0\n").unwrap();
    crate::kernfs::write(group.join("mems"), "0\n").unwrap();
    place(&group).unwrap();
    place(&group).unwrap();
    assert_eq!(members(), "P\t7\t1\t2\t/foreground\n");
    place(&cpuset).unwrap();
    assert_eq!(members(), "");
    fs::remove_dir_all(dir).unwrap();
}
