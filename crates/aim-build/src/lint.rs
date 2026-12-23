//! `cargo aim lint`: checks over the repository's own source files.

use std::path::Path;
use std::process::Command;

/// The most lines a source file may have. A longer one is split by topic
/// into child modules.
const MAX_LINES: usize = 1000;

const EXTENSIONS: [&str; 10] = ["rs", "c", "h", "cpp", "m", "S", "java", "aidl", "py", "sh"];

/// The length of `text` if it is over the limit. A generated file, which
/// says `@generated` in its first line, has none.
fn over_limit(text: &str) -> Option<usize> {
    if text.lines().next()?.contains("@generated") {
        return None;
    }
    Some(text.lines().count()).filter(|&lines| lines > MAX_LINES)
}

/// Fails if a source file of the checkout at `root`, tracked or new, is too
/// long.
pub fn lengths(root: &Path) -> Result<(), String> {
    let out = Command::new("git")
        .args(["ls-files", "-z", "--cached", "--others"])
        .arg("--exclude-standard")
        .current_dir(root)
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let files = String::from_utf8(out.stdout).map_err(|e| format!("git ls-files: {e}"))?;
    let mut long = Vec::new();
    for file in files.split_terminator('\0') {
        let extension = Path::new(file).extension().and_then(|e| e.to_str());
        if !extension.is_some_and(|e| EXTENSIONS.contains(&e)) {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            // Tracked, but deleted in the working tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{file}: {e}")),
        };
        if let Some(lines) = over_limit(&text) {
            long.push(format!("\n  {file}: {lines}"));
        }
    }
    if long.is_empty() {
        return Ok(());
    }
    Err(format!(
        "source files over {MAX_LINES} lines, to split by topic:{}",
        long.concat()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_long_file_that_is_not_generated_is_over_the_limit() {
        let lines = "x\n".repeat(MAX_LINES);
        assert_eq!(over_limit(""), None);
        assert_eq!(over_limit(&lines), None);
        assert_eq!(over_limit(&format!("{lines}x\n")), Some(MAX_LINES + 1));
        assert_eq!(over_limit(&format!("// @generated\n{lines}")), None);
    }
}
