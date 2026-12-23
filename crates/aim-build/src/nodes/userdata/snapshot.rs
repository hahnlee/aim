//! What a finished template must hold.

use super::*;

/// Copies `files` from the data volume at `dir` into `dest` once every
/// one of them is written, none is being written (`writing`) and none has
/// changed for `quiet`; whether it did.
pub(super) fn take(
    dir: &Path,
    dest: &Path,
    files: &[&str],
    writing: &[&str],
    quiet: Duration,
) -> Result<bool, String> {
    let written = || snapshot(dir, files, writing);
    let Some(before) = written()? else {
        return Ok(false);
    };
    let newest = before
        .iter()
        .map(|file| file.modified)
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if newest.elapsed().unwrap_or_default() < quiet {
        return Ok(false);
    }
    let _ = force_remove(dest);
    fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let paths: Vec<&Path> = files.iter().map(Path::new).collect();
    // A write that began meanwhile fails the copy or changes a file: the
    // next poll takes the files again.
    let copied = copy::copy_paths(dir, dest, &paths).is_ok();
    if !copied || written()?.as_ref() != Some(&before) {
        return Ok(false);
    }
    let Some(after) = snapshot(dest, files, &[])? else {
        return Ok(false);
    };
    Ok(before.iter().zip(after).all(|(a, b)| a.bytes == b.bytes))
}

#[derive(PartialEq)]
struct CaptureFile {
    device: u64,
    inode: u64,
    modified: SystemTime,
    bytes: Vec<u8>,
}

fn snapshot(
    dir: &Path,
    files: &[&str],
    writing: &[&str],
) -> Result<Option<Vec<CaptureFile>>, String> {
    use std::os::unix::fs::MetadataExt;
    let in_progress = || {
        writing.iter().any(|file| dir.join(file).exists())
            || files
                .iter()
                .filter(|file| !file.ends_with(".reservecopy"))
                .any(|file| {
                    dir.join(format!("{file}.backup")).exists()
                        || dir.join(format!("{file}.new")).exists()
                })
    };
    if in_progress() {
        return Ok(None);
    }
    let mut result = Vec::new();
    for file in files {
        let path = dir.join(file);
        let input = match fs::File::open(&path) {
            Ok(input) => input,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let before = input.metadata().map_err(|error| error.to_string())?;
        let mut input = input;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut input, &mut bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let after = fs::metadata(&path).map_err(|error| error.to_string())?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.modified().ok() != after.modified().ok()
            || before.len() != after.len()
        {
            return Ok(None);
        }
        // ResilientAtomicFile creates both files before serializing either.
        // Matching metadata and matching empty/partial copies are not a commit.
        let primary = file.strip_suffix(".reservecopy").unwrap_or(file);
        if bytes.is_empty()
            || (primary.ends_with(".xml") || primary.ends_with(".abx"))
                && aim_android_xml::read(&bytes).is_err()
        {
            return Ok(None);
        }
        result.push(CaptureFile {
            device: after.dev(),
            inode: after.ino(),
            modified: after.modified().map_err(|error| error.to_string())?,
            bytes,
        });
    }
    if in_progress() {
        return Ok(None);
    }
    // Each ResilientAtomicFile's successful write completes both copies.
    for (index, file) in files.iter().enumerate() {
        if let Some(primary) = file.strip_suffix(".reservecopy") {
            if let Some(primary) = files.iter().position(|file| *file == primary) {
                if result[index].bytes != result[primary].bytes {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(result))
}

// A completed permission write can precede BOOT_COMPLETED and later role work.
// Freeze only after the same boot's actual completion has been observed (#1219).
pub(super) fn take_permissions_after_boot(
    dir: &Path,
    permissions: &Path,
    completed: Option<Duration>,
    quiet: Duration,
) -> Result<bool, String> {
    if completed.is_none() {
        return Ok(false);
    }
    take(dir, permissions, &PERMISSIONS, &[], quiet)
}

/// The build boot's volume at `volume` and the settings taken from it hold
/// what a template may ship: settings of the image's fingerprint (that of
/// the boot's one parser cache) that list only the image's packages
/// (the stubs' decompressed copies in `/data/app`, which update a system
/// package, and no package an installer added) and no verifier identity.
/// Returns the stubs' directories.
pub(super) fn check(
    volume: &Path,
    settings: &Path,
    image: &Path,
    admission: &stubs::Admission,
) -> Result<Vec<PathBuf>, String> {
    let cache = volume.join(data::PARSER_CACHE);
    let caches: Vec<String> = fs::read_dir(&cache)
        .map_err(|e| format!("{}: {e}", cache.display()))?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", cache.display()))?;
    let [fingerprint] = &caches[..] else {
        return Err(format!(
            "{}: {} caches, not one",
            cache.display(),
            caches.len()
        ));
    };
    let path = settings.join(PACKAGES);
    let root = fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| aim_android_xml::read(&b))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let problem = |what: String| Err(format!("{}: {what}", path.display()));
    let top = |name: &'static str| root.children().filter(move |e| e.name == name);
    let recorded = top("version")
        .find(|v| v.attr("volumeUuid").is_none())
        .and_then(|v| v.string("fingerprint"));
    if recorded.as_deref() != Some(fingerprint.as_str()) {
        return problem(format!(
            "fingerprint {recorded:?}, the cache's {fingerprint}"
        ));
    }
    if top("verifier").next().is_some() {
        return problem("a verifier identity".into());
    }
    let updated: Vec<_> = top("updated-package")
        .filter_map(|p| p.string("name"))
        .collect();
    let mut stubs = Vec::new();
    for package in top("package") {
        let (Some(name), Some(code)) = (package.string("name"), package.string("codePath")) else {
            return problem("a package without a name or code path".into());
        };
        let Some(dir) = code.strip_prefix("/data/app/") else {
            continue;
        };
        if !updated.contains(&name) {
            return problem(format!("{name} in {code}, which no system package is"));
        }
        let dir = Path::new("data/app").join(dir.split_once('/').map_or(dir, |(d, _)| d));
        if !volume.join(&dir).is_dir() {
            return problem(format!("{name}: no {}", dir.display()));
        }
        stubs.push(dir);
    }
    stubs::validate(image, volume, settings, &root, admission)?;
    Ok(stubs)
}
