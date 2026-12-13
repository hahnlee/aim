//! Runtime APEX arm64 libc and its control build. The stock image remains the ABI reference.
use super::{files, repo};
use crate::fetch::Source;
use crate::graph::{Action, Dep, Node};
use crate::lockfile::Lock;
use crate::log::Log;
use crate::tools::{self, Tool};
use std::path::PathBuf;
use std::process::Command;

pub fn out() -> PathBuf {
    aim_paths::out().join("bionic")
}

pub fn node() -> Node {
    Node {
        name: "bionic".into(),
        deps: vec![Dep::on("image")],
        inputs: files("tools/bionic"),
        outputs: vec![out().join("control/libc.so"), out().join("libc.so")],
        tools: vec![Tool::Ndk, Tool::Python],
        recipe: 1,
        action: Action::Bionic,
        boot: true,
    }
}

pub fn run(log: &mut Log) -> Result<(), String> {
    let lock = Lock::read(&repo("tools/bionic/sources.lock"))?;
    let tag = lock.get("AOSP_TAG")?;
    // ART already fetches subtrees of bionic/libc. Keep the complete tree
    // separate so extracting it cannot replace another node's inputs.
    for entry in lock.array("SOURCE_TREES") {
        let source = Source::parse(entry, tag)?;
        let dest = out().join("src").join(&source.path);
        source.extract(&dest, log)?;
        let got = crate::hash::tree_hash(&dest).map_err(|e| e.to_string())?;
        if got != source.sha256 {
            return Err(format!(
                "{}: expected {}, got {got}",
                dest.display(),
                source.sha256
            ));
        }
    }
    let ndk = tools::ndk_toolchain()?;
    let archive = ndk.join("sysroot/usr/lib/aarch64-linux-android/libc.a");
    if crate::hash::sha256_file(&archive).map_err(|e| e.to_string())?
        != lock.get("NDK_LIBC_SHA256")?
    {
        return Err(format!("unexpected NDK archive {}", archive.display()));
    }
    let mut cmd = Command::new("python3");
    cmd.arg(repo("tools/bionic/build.py"))
        .arg(out())
        .arg(ndk)
        .arg(aim_paths::original_image());
    for entry in lock.array("SOURCE_FILES") {
        cmd.arg(Source::parse(entry, tag)?.file(log)?);
    }
    log.run(&mut cmd)
}
