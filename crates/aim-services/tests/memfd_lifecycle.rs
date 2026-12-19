//! Memfds never create host backing names, including across shutdown (#1008).
mod common {
    pub mod runtime;
}
use common::runtime::{Boot, Data, run};
use std::{fs, process::Command, time::Duration};

fn ready(boot: &Boot) {
    run(boot.start_command().args(["start", "--headless"]));
    boot.wait_ready(Duration::from_secs(300))
        .expect("memfd_lifecycle oracle boot readiness");
}

#[test]
#[ignore = "requires derived image, rebuilt aimctl/guest-init/linux-run and pinned NDK"]
fn memfds_leave_no_backing_names() {
    let Some(clang) = aim_paths::ndk_clang(35) else {
        aim_paths::skip("pinned NDK missing");
        return;
    };
    let parent = std::env::temp_dir().join(format!("mf-{}", std::process::id()));
    fs::create_dir(&parent).unwrap();
    let data = Data(parent);
    let source = data.0.join("memfd.c");
    fs::write(&source, "#define _GNU_SOURCE\n#include <sys/mman.h>\n#include <unistd.h>\n#include <stdio.h>\nint main(void){int f=memfd_create(\"aim-lifecycle-probe\",0); if(f<0)return 1; if(write(f,\"probe\",5)!=5)return 2; char p[64],b[6]={0}; snprintf(p,sizeof(p),\"/proc/self/fd/%d\",f); FILE*r=fopen(p,\"r\"); if(!r||fread(b,1,5,r)!=5)return 3; fclose(r); puts(\"ready\"); fflush(stdout); pause(); return 0;}\n").unwrap();
    let program = data.0.join("memfd-probe");
    run(Command::new(clang)
        .args(["-O1", "-Wall", "-Werror", "-o"])
        .arg(&program)
        .arg(&source));
    let boot = Boot::new(
        aim_paths::root().join("target/release/aimctl"),
        data.0.join("g"),
    );
    let names = || {
        let dir = std::env::temp_dir().join("aim-memfd");
        match fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|e| e.unwrap().file_name())
                .collect::<std::collections::HashSet<_>>(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => panic!("{e}"),
        }
    };
    let before = names();
    ready(&boot);
    fs::copy(&program, boot.data.join("data/local/tmp/memfd-probe")).unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(
        boot.client(0)
            .arg("/data/local/tmp/memfd-probe")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    use std::io::{BufRead, BufReader};
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    assert!(names().is_subset(&before));
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    run(boot.command().arg("stop"));
    assert!(names().is_subset(&before));
}
