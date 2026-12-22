//! Device boot order for the pinned, flattened APEX image (ADR 0012).
use super::repo;
use crate::graph::{Action, Dep, Node};
use crate::{hash, log::Log};
use std::fs;

const INPUT: &str = "system/etc/init/hw/init.rc";
const SHA256: &str = "133923deca1bb776b83856eba406441849fb1903f8aa2f96940183ae976e205d";
const SELF_TEST: &str =
    "service boringssl_self_test_apex64 /apex/com.android.conscrypt/bin/boringssl_self_test64\n";
const SNAPSHOT: &str = "    exec_start apexd-snapshotde\n";
const RESTORED: &str = "    restorecon --recursive --skip-ce /data\n";
const APEX: &str = "\n    perform_apex_config\n";
const LOAD: &str = "    exec_start bpfloader\n";
const WAIT: &str =
    "    wait_for_prop bpf.progs_loaded 1\n    wait_for_prop init.svc.bpfloader stopped\n";

pub fn node() -> Node {
    Node {
        name: "init-rc".into(),
        deps: vec![Dep::on("image")],
        inputs: vec![
            repo("image/original.lock"),
            aim_paths::original_image().join(INPUT),
        ],
        outputs: vec![aim_paths::out().join("init-rc/init.rc")],
        tools: Vec::new(),
        recipe: 13,
        action: Action::InitRc,
        boot: true,
    }
}

fn generate(original: &str) -> Result<String, String> {
    if hash::sha256(original.as_bytes()) != SHA256 {
        return Err(format!(
            "{INPUT}: pinned original changed (expected {SHA256})"
        ));
    }
    // Move the DE readiness step with its comment. The original oneshot
    // retains reboot_on_failure, and netd still waits for successful exit.
    let start = original
        .find("    # Allow apexd to snapshot")
        .ok_or("missing DE snapshot")?;
    let end = start
        + original[start..]
            .find(SNAPSHOT)
            .ok_or("missing snapshot command")?
        + SNAPSHOT.len();
    let block = &original[start..end];
    // The mirrors do not bind /data/media. Keep the original relabel and
    // casefold request together, before vold can create user media directories.
    let start = original
        .find("    # Set the casefold flag")
        .ok_or("missing media setup")?;
    let end = original[start..]
        .find("\n\n")
        .ok_or("missing end of media setup")?;
    let media = &original[start..start + end + 2];
    // The system flag oneshot reads /metadata and APEXes, not the
    // mirrors. Keep every bind before user 0 setup and the socket service.
    let start = original
        .find("    # A tmpfs directory, which will contain all apps")
        .ok_or("missing data mirrors")?;
    let end = original[start..]
        .find("    mkdir /data/cache ")
        .ok_or("missing end of data mirrors")?;
    let mirrors = &original[start..start + end];
    // Mainline flags live in /metadata/aconfig, SDK versions in the
    // flattened APEXes and user storage under /data. Join the flag
    // writer before its socket service, and all three before restorecon.
    // On-device signing takes the classpaths, generated from immutable jars
    // and build properties, and the dalvik.vm properties the pinned art_boot
    // copies from persistent ones loaded before APEX activation. Its own and
    // keystore's directories exist by then. It shares nothing with the flag
    // writers, SDK derivation, media or user 0, so it runs beside them, and
    // the wait for its key stays where it was.
    let start = original
        .find("    # Define and export *CLASSPATH variables")
        .ok_or("missing classpath export")?;
    let end = original
        .find("    # Wait for odsign to be done with the key.")
        .ok_or("missing odsign key wait")?;
    let signing = &original[start..end];
    Ok(original
        .replacen(signing, "", 1)
        .replacen(media, "", 1)
        .replacen(mirrors, "", 1)
        .replacen(
            "    exec_start system_aconfigd_mainline_init\n",
            &[
                "    start system_aconfigd_mainline_init\n",
                "    start derive_classpath\n",
                "    start art_boot\n",
                mirrors,
                signing,
                "    wait_for_prop init.svc.system_aconfigd_mainline_init stopped\n",
            ]
            .concat(),
            1,
        )
        .replacen(
            "    exec_start derive_classpath\n",
            "    wait_for_prop init.svc.derive_classpath stopped\n",
            1,
        )
        .replacen(
            "    exec - system system -- /system/bin/vdc checkpoint markBootAttempt\n",
            "    aim_vold markBootAttempt\n",
            1,
        )
        .replacen(
            "    exec - system system -- /system/bin/vdc checkpoint prepareCheckpoint\n",
            "    aim_vold prepareCheckpoint\n",
            1,
        )
        .replacen(
            "    exec - system system -- /system/bin/vdc keymaster earlyBootEnded\n",
            "    aim_vold earlyBootEnded\n",
            1,
        )
        .replacen(
            "    exec_start mainline_aconfigd_init\n",
            &[
                "    start mainline_aconfigd_init\n",
                "    start derive_sdk\n",
                media,
                "    init_user0\n",
                "    wait_for_prop init.svc.mainline_aconfigd_init stopped\n",
            ]
            .concat(),
            1,
        )
        .replacen(
            "    exec_start derive_sdk\n\n    init_user0\n",
            "    wait_for_prop init.svc.derive_sdk stopped\n",
            1,
        )
        .replacen(
            "    exec_start art_boot\n",
            "    wait_for_prop init.svc.art_boot stopped\n",
            1,
        )
        // The pinned loaders read system and APEX objects and pin them
        // in bpffs. They need the APEX service override, not user DE data.
        .replacen(APEX, &format!("{APEX}    start bpfloader\n"), 1)
        .replacen(block, "", 1)
        .replacen(RESTORED, &format!("{RESTORED}\n{block}"), 1)
        // snapshotde publishes apexd.status=ready on this 64-bit image.
        // Join at the original Conscrypt self-test trigger.
        .replacen(
            "    start odsign\n",
            "    start odsign\n    start boringssl_self_test_apex64\n",
            1,
        )
        .replacen(
            SELF_TEST,
            &format!("{SELF_TEST}    disabled\n    oneshot\n"),
            1,
        )
        // update_verifier_main exits immediately without a boot slot.
        // Keep both adjacent zygote-start actions unconditional.
        .replacen(
            "    exec_start update_verifier\n",
            "on zygote-start && property:ro.boot.slot_suffix=*\n    exec_start update_verifier\n\non zygote-start\n",
            1,
        )
        .replacen(LOAD, WAIT, 1))
}

pub fn run(log: &mut Log) -> Result<(), String> {
    let input = aim_paths::original_image().join(INPUT);
    let original = fs::read_to_string(&input).map_err(|e| format!("{}: {e}", input.display()))?;
    let output = aim_paths::out().join("init-rc/init.rc");
    fs::create_dir_all(output.parent().unwrap()).map_err(|e| e.to_string())?;
    fs::write(output, generate(&original)?).map_err(|e| e.to_string())?;
    log.line("init: overlap mainline flags and SDK derivation with media setup and user storage, all of them with classpath generation, ART flags and odsign, BPF loading with post-APEX setup, Conscrypt self-test with odsign");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_boot_joins_flags_sdk_and_bpf_before_their_consumers() {
        let original = fs::read_to_string(aim_paths::original_image().join(INPUT)).unwrap();
        let generated = generate(&original).unwrap();
        let mut rest = generated.as_str();
        for step in [
            "    wait_for_prop keystore.module_hash.sent true",
            APEX,
            "    start bpfloader\n",
            "    start system_aconfigd_mainline_init\n",
            "    start derive_classpath\n",
            "    start art_boot\n",
            "    mount tmpfs tmpfs /data_mirror ",
            "    mount none /data/user /data_mirror/data_ce/null bind rec\n",
            "    mount none /data/misc/profiles/ref /data_mirror/ref_profiles bind rec\n",
            "    wait_for_prop init.svc.derive_classpath stopped\n",
            "    load_exports /data/system/environ/classpath\n",
            "    wait_for_prop init.svc.art_boot stopped\n",
            "    start odsign\n",
            "    start boringssl_self_test_apex64\n",
            "    wait_for_prop init.svc.system_aconfigd_mainline_init stopped\n",
            "    start system_aconfigd_socket_service\n",
            "    start mainline_aconfigd_init\n",
            "    start derive_sdk\n",
            "    restorecon /data/media\n",
            "    exec - media_rw media_rw -- /system/bin/chattr +F /data/media\n",
            "    init_user0\n",
            "    wait_for_prop init.svc.mainline_aconfigd_init stopped\n",
            "    start mainline_aconfigd_socket_service\n",
            "    wait_for_prop init.svc.derive_sdk stopped\n",
            RESTORED,
            SNAPSHOT,
            "    wait_for_prop odsign.key.done 1\n",
            "on load-bpf-programs\n",
            WAIT,
            "    start netd\n",
            "on zygote-start\n    wait_for_prop odsign.verification.done 1\n",
            "on zygote-start && property:ro.boot.slot_suffix=*\n    exec_start update_verifier\n",
            "on zygote-start\n    start statsd\n",
            "    start zygote\n",
        ] {
            rest = rest
                .split_once(step)
                .unwrap_or_else(|| panic!("missing or out of order: {step}"))
                .1;
        }
        assert!(generated.contains(&format!(
            "{SELF_TEST}    disabled\n    oneshot\n    reboot_on_failure reboot,boringssl-self-check-failed\n"
        )));
        let checks =
            fs::read_to_string(repo("image/system/etc/init/hw/init.boringssl.zygote64.rc"))
                .unwrap();
        assert!(checks.contains("    exec_start boringssl_self_test64\n"));
        assert!(checks.contains("    wait_for_prop init.svc.boringssl_self_test_apex64 stopped\n"));
        assert!(!checks.contains("exec_start boringssl_self_test_apex64"));
        assert!(!generated.contains("/system/bin/vdc "));
        let calls: Vec<_> = generated
            .lines()
            .filter_map(|l| l.trim().strip_prefix("aim_vold "))
            .collect();
        assert_eq!(
            calls,
            ["markBootAttempt", "prepareCheckpoint", "earlyBootEnded"]
        );
        assert!(!generated.contains("exec_start derive_classpath"));
        assert_eq!(generated.matches("    start odsign\n").count(), 1);
        assert_eq!(generated.matches("chattr +F /data/media").count(), 1);
        assert_eq!(generated.matches(SNAPSHOT).count(), 1);
        assert_eq!(generated.matches("    start bpfloader\n").count(), 1);
        assert_eq!(generated.matches("    init_user0\n").count(), 1);
        assert_eq!(
            generated
                .matches("    mount tmpfs tmpfs /data_mirror ")
                .count(),
            1
        );
        assert!(!generated.contains("exec_start system_aconfigd_mainline_init"));
        assert!(!generated.contains("exec_start mainline_aconfigd_init"));
        assert!(!generated.contains("exec_start derive_sdk"));
        assert!(!generated.contains("exec_start art_boot"));
        assert_eq!(generated.matches("    start art_boot\n").count(), 1);
        assert!(!generated.contains(LOAD));
        assert!(generate(&original.replace(LOAD, "")).is_err());
    }
}
