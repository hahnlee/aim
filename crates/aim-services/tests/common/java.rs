//! Java fixture sources and the device services' production classes.
#![allow(dead_code)] // Each test binary uses its own part of this module.

use std::fs;
use std::path::{Path, PathBuf};

pub fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(sources(&path));
        } else if path.extension().is_some_and(|e| e == "java") {
            files.push(path);
        }
    }
    files
}

/// Compile the complete checked-in device service sources and generated own
/// interfaces for oracle compilation and its vendor implementation dex.
/// Original API stubs remain compile-only and are never returned as inputs.
pub fn production_classes(dir: &Path, jdk: &Path, stubs: &Path) -> PathBuf {
    let input = aim_paths::root().join("java/device-services");
    let generated = dir.join("production-aidl");
    let classes = dir.join("production-classes");
    fs::create_dir_all(&generated).unwrap();
    fs::create_dir_all(&classes).unwrap();
    fn aidls(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                aidls(&path, files)
            } else if path
                .extension()
                .is_some_and(|extension| extension == "aidl")
            {
                files.push(path);
            }
        }
    }
    let mut interfaces = Vec::new();
    aidls(&input.join("aidl"), &mut interfaces);
    interfaces.sort();
    super::runtime::run(
        std::process::Command::new(
            aim_paths::fetched().join("java/build-tools-36.0.0/android-16/aidl"),
        )
        .args(["--lang=java", "--min_sdk_version", "36"])
        .arg(format!("-I{}", input.join("aidl").display()))
        .arg("-o")
        .arg(&generated)
        .args(interfaces),
    );
    let mut files = sources(&input.join("src"));
    files.extend(sources(&generated));
    files.sort();
    super::runtime::run(
        std::process::Command::new(jdk.join("bin/javac"))
            .args(["--release", "17", "-d"])
            .arg(&classes)
            .arg("-classpath")
            .arg(stubs)
            .args(files),
    );
    classes
}
