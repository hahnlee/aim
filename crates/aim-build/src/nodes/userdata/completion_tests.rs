use super::*;
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        // Tests run at once, and the clock has microseconds here.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "aim-capture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn write(&self, name: &str, value: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
    }
    fn permissions(&self) {
        for file in PERMISSIONS {
            let value = if file.contains("roles.xml") {
                "<roles version='1' packagesHash='actual-hash'/>"
            } else if file.contains("runtime-permissions.xml") {
                "<runtime-permissions version='0'/>"
            } else {
                "<access/>"
            };
            self.write(file, value);
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
#[test]
fn permission_capture_does_not_freeze_completed_files_before_boot() {
    let source = Fixture::new();
    let captured = Fixture::new();
    source.permissions();
    assert!(
        !take_permissions_after_boot(&source.0, &captured.0, None, Duration::ZERO).unwrap()
    );
    assert!(!captured.0.join(PERMISSIONS[6]).exists());
    // The original role owner changes its completed state before boot ends.
    for file in [PERMISSIONS[6], PERMISSIONS[7]] {
        source.write(file, "<roles version='1' packagesHash='post-boot-hash'><role name='android.app.role.HOME'><holder name='settled.home'/></role></roles>");
    }
    assert!(
        take_permissions_after_boot(
            &source.0,
            &captured.0,
            Some(Duration::from_secs(1)),
            Duration::ZERO
        )
        .unwrap()
    );
    for file in PERMISSIONS {
        assert_eq!(
            fs::read(captured.0.join(file)).unwrap(),
            fs::read(source.0.join(file)).unwrap()
        );
    }
}

#[test]
fn capture_waits_for_complete_settings_in_both_copies() {
    let source = Fixture::new();
    let capture = Fixture::new();
    let files = [
        PACKAGES,
        "data/system/packages.xml.reservecopy",
        "data/system/users/0/package-restrictions.xml",
        "data/system/users/0/package-restrictions.xml.reservecopy",
        "data/system/packages.list",
    ];
    source.write(files[0], "<packages/>");
    source.write(files[1], "<packages/>");
    source.write(
        files[4],
        "android 1000 0 /data/system default:system 0 none 0\n",
    );
    for content in ["", "<package-restrictions>"] {
        source.write(files[2], content);
        source.write(files[3], content);
        assert!(
            !take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap(),
            "matching unfinished files must not freeze the constructor snapshot"
        );
        assert!(!capture.0.join(files[0]).exists());
    }
    source.write(files[2], "<package-restrictions/>");
    assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
    source.write(files[3], "<package-restrictions/>");
    assert!(take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
    assert_eq!(
        fs::read(capture.0.join(files[2])).unwrap(),
        b"<package-restrictions/>"
    );
}

#[test]
fn capture_rejects_atomic_write_and_preserves_constructor_bytes() {
    let source = Fixture::new();
    let capture = Fixture::new();
    let files = [PACKAGES, "data/system/packages.xml.reservecopy"];
    for name in files {
        source.write(
            name,
            "<packages><version fingerprint='constructor'/></packages>",
        );
    }
    source.write(WRITING[0], "previous");
    assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
    fs::remove_file(source.0.join(WRITING[0])).unwrap();
    assert!(take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
    let immutable = fs::read(capture.0.join(PACKAGES)).unwrap();
    for name in files {
        source.write(name, "<packages><package name='later-app'/></packages>");
    }
    assert_eq!(fs::read(capture.0.join(PACKAGES)).unwrap(), immutable);
    source.write("data/system/packages.xml.reservecopy", "incomplete reserve");
    assert!(!take(&source.0, &capture.0, &files, &WRITING, Duration::ZERO).unwrap());
}
