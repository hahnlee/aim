use super::*;
use crate::paths::{Layout, MapEntry, MapKind};
use aim_storage::mount_namespace::Namespace;
type InvocationRecord = (String, Vec<String>, Vec<String>);
struct RecordingLauncher {
    apexdata: std::path::PathBuf,
    namespace: Rc<RefCell<Namespace>>,
    seen: Rc<RefCell<Vec<InvocationRecord>>>,
    pending: Vec<(u32, Exit)>,
    exit: Rc<RefCell<Exit>>,
}
impl Launcher for RecordingLauncher {
    fn launch(&mut self, spec: &LaunchSpec) -> Result<u32, String> {
        let owner = self.namespace.borrow();
        let state = owner.read().map_err(|e| e.to_string())?;
        let map = crate::paths::PathMap::parse_file_text(&state.base)?;
        let directory = map.resolve("/apex", true)?.host;
        let mut inventory = std::fs::read_dir(directory)
            .map_err(|e| e.to_string())?
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        inventory.sort();
        let mut seen = self.seen.borrow_mut();
        if seen.len() == 1 {
            assert!(!self.apexdata.join("optional").exists());
        }
        seen.push((owner.id().to_owned(), inventory, spec.argv.clone()));
        let pid = 1000 + seen.len() as u32;
        self.pending.push((pid, *self.exit.borrow()));
        // A second service can exit in the same waitpid sweep.
        self.pending.push((pid + 100, Exit::Code(3)));
        Ok(pid)
    }
    fn kill_group(&mut self, _pid: u32, _signal: i32) {
        panic!("fixture helper must finish rather than time out");
    }
    fn reap(&mut self) -> Vec<(u32, Exit)> {
        if self.seen.borrow().len() == 2 {
            assert!(self.apexdata.join("optional").is_dir());
        }
        std::mem::take(&mut self.pending)
    }
}
#[test]
fn nonbootstrap_apex_config_invokes_selected_full_namespace_after_bootstrap_and_reports_failure() {
    let directory =
        std::env::temp_dir().join(format!("aim-apex-linkerconfig-{}", std::process::id()));
    std::fs::create_dir_all(directory.join("image")).unwrap();
    let layout = Layout::new(
        directory.join("image"),
        directory.join("data"),
        Some(directory.join("run")),
    );
    layout.prepare().unwrap();
    let bootstrap_dir = directory.join("bootstrap-view");
    let full_dir = directory.join("full-view");
    for (view, names) in [
        (&bootstrap_dir, vec!["com.android.runtime"]),
        (&full_dir, vec!["com.android.runtime", "optional"]),
    ] {
        for name in names {
            let package = view.join(name);
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("apex_manifest.pb"), b"fixture inventory entry").unwrap();
            if name == "com.android.runtime" {
                std::fs::create_dir(package.join("bin")).unwrap();
                std::fs::write(
                    package.join("bin/linkerconfig"),
                    b"recording-launcher input",
                )
                .unwrap();
            }
        }
    }
    let base = layout.path_map();
    let mut first = base.clone();
    first.add(MapEntry {
        guest: "/apex".into(),
        host: bootstrap_dir,
        kind: MapKind::ReadOnly,
    });
    let mut second = base;
    second.add(MapEntry {
        guest: "/apex".into(),
        host: full_dir,
        kind: MapKind::ReadOnly,
    });
    let bootstrap = Namespace::open(&layout.runtime, "bootstrap").unwrap();
    bootstrap.initialize(&first.to_file_text()).unwrap();
    let default = Namespace::open(&layout.runtime, "default").unwrap();
    default.initialize(&second.to_file_text()).unwrap();
    let selected = Rc::new(RefCell::new(bootstrap));
    let seen = Rc::new(RefCell::new(Vec::new()));
    let exit = Rc::new(RefCell::new(Exit::Code(0)));
    let apexdata = layout.data.join("data/misc/apexdata");
    std::fs::create_dir_all(&apexdata).unwrap();
    let launcher = RecordingLauncher {
        apexdata,
        namespace: selected.clone(),
        seen: seen.clone(),
        pending: vec![],
        exit: exit.clone(),
    };
    let info =
        aim_android_init::props::info::build_trie(&[], "u:object_r:default_prop:s0", "string")
            .unwrap();
    let props = Rc::new(RefCell::new(crate::props::heap_properties(info).unwrap()));
    let planner = Planner {
        layout: layout.clone(),
        map: first.clone(),
        ids: aim_android_init::rc::IdResolver::builtin(),
        vendor_api_level: 36,
        env: vec![],
        rlimits: vec![],
        task_profiles: Default::default(),
        boot_epoch: Instant::now(),
    };
    let fs = FsOps::new(first, layout.runtime.clone(), true);
    let mut executor = GuestExecutor::new(props, Box::new(launcher), planner, fs, None);
    let exits = Arc::new(AtomicBool::new(false));
    executor.child_exits = Some(exits.clone());
    executor.perform_apex_config(true).unwrap();
    assert_eq!(executor.deferred_exits, [(1101, Exit::Code(3))]);
    let later = Instant::now() + Duration::from_secs(60);
    executor.next_reap = later;
    executor.poll_processes();
    assert_eq!(executor.next_reap, later);
    assert!(executor.deferred_exits.is_empty());
    // A queued wake must bypass the safety timer, then be consumed.
    exits.store(true, Ordering::Relaxed);
    executor.poll_processes();
    assert!(executor.next_reap < later);
    assert_eq!(
        executor
            .log
            .iter()
            .filter(|line| line.contains("untracked process 1101 "))
            .count(),
        1
    );
    assert!(!exits.load(Ordering::Relaxed));
    assert_eq!(executor.launches.len(), 1);
    *selected.borrow_mut() = default;
    executor.fs.map = second.clone();
    executor.planner.map = second;
    executor.perform_apex_config(false).unwrap();
    assert_eq!(executor.launches.len(), 2);
    assert_eq!(seen.borrow()[0].0, "bootstrap");
    assert_eq!(seen.borrow()[0].1, ["com.android.runtime"]);
    assert_eq!(seen.borrow()[1].0, "default");
    assert_eq!(seen.borrow()[1].1, ["com.android.runtime", "optional"]);
    for (_, _, argv) in seen.borrow().iter() {
        assert_eq!(
            argv.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "/apex/com.android.runtime/bin/linkerconfig",
                "--target",
                "/linkerconfig"
            ]
        );
    }
    *exit.borrow_mut() = Exit::Code(7);
    assert!(
        executor
            .perform_apex_config(false)
            .unwrap_err()
            .contains("linkerconfig exited with status 7")
    );
    assert_eq!(executor.launches.len(), 3);
    assert!(
        !executor.current.iter().any(
            |effect| matches!(effect,Effect::NoOp(reason)if reason.contains("APEXes are those"))
        )
    );
    std::fs::remove_dir_all(directory).unwrap();
}
