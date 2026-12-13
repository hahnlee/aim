use super::*;

mod boot_configuration_epoch;

#[test]
fn permission_cache_is_bound_to_nonce_mapping_identity() {
    use aim_binder_driver::{Credentials, Device, Driver};
    use std::os::fd::AsFd;
    let driver = Driver::new();
    let process = LocalProcess::open(
        &driver,
        Device::Binder,
        Credentials {
            pid: 97001,
            euid: 1000,
            security_context: None,
        },
    );
    let system = System::new(process.clone(), &[]);
    let mapped = || {
        let file = crate::nonces::tests::nonce_file(42);
        let retained = aim_binder_host::server::file_from_fd(file.as_fd()).unwrap();
        Arc::new(NonceSource {
            bridge: Arc::new(process.strong(0)),
            nonces: Nonces::map(&retained).unwrap(),
        })
    };
    let table: fn(&mut Permissions) -> &mut HashMap<(String, i32), bool> = |p| &mut p.uids;
    let key = ("permission".to_string(), 19001);
    *system.nonces.lock().unwrap() = Some(mapped());
    assert!(system.cached(table, key.clone(), || Ok(true)).unwrap());
    assert!(
        system
            .cached(table, key.clone(), || panic!(
                "unchanged owner must hit cache"
            ))
            .unwrap()
    );
    // Two system_server generations may carry equal numeric nonces.
    *system.nonces.lock().unwrap() = Some(mapped());
    assert!(!system.cached(table, key.clone(), || Ok(false)).unwrap());
    assert!(
        !system
            .cached(table, key.clone(), || panic!(
                "replacement result must be cached"
            ))
            .unwrap()
    );

    let old = mapped();
    *system.nonces.lock().unwrap() = Some(old.clone());
    let (started, waiting) = mpsc::channel();
    let (finish, released) = mpsc::channel();
    let querying = system.clone();
    let old_key = key.clone();
    let in_flight = std::thread::spawn(move || {
        querying.cached(table, old_key, || {
            started.send(()).unwrap();
            released.recv().unwrap();
            Ok(true)
        })
    });
    waiting
        .recv_timeout(std::time::Duration::from_secs(3))
        .unwrap();
    *system.nonces.lock().unwrap() = Some(mapped());
    assert!(!system.cached(table, key.clone(), || Ok(false)).unwrap());
    finish.send(()).unwrap();
    assert!(in_flight.join().unwrap().unwrap());
    assert!(
        !system
            .cached(table, key.clone(), || panic!(
                "old reply polluted replacement cache"
            ))
            .unwrap()
    );
    system.nonces.lock().unwrap().take();
    assert!(system.cached(table, key.clone(), || Ok(true)).unwrap());
    assert!(!system.cached(table, key, || Ok(false)).unwrap());
    driver.release(process.proc_handle());
}

/// `SyncNotedAppOp.writeToParcel`: the null fields' flags, mode, op,
/// then the tag and package present.
fn sync_noted(tag: Option<&str>) -> Parcel {
    let mut p = Parcel::new();
    p.write_i32(if tag.is_some() { 0x4 } else { 0 } | 0x8);
    p.write_i32(MODE_ALLOWED);
    p.write_i32(1);
    if tag.is_some() {
        p.write_string16(tag);
    }
    p.write_string16(Some("com.example"));
    p
}

#[test]
fn a_noted_op_keeps_the_tag_it_was_noted_under() {
    for tag in [Some("tag"), None] {
        let p = sync_noted(tag);
        let noted = NotedOp::read_from(&mut Reader::new(p.data(), &[])).unwrap();
        assert_eq!(noted.mode, MODE_ALLOWED);
        assert_eq!(noted.attribution_tag.as_deref(), tag);
    }
}
