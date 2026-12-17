// Corrupt an existing fixture's committed copy while its owner is stopped.
pub fn overwrite(table: &std::path::Path, pid: i32, text: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(table.join(".mount-namespaces"))?;
    file.lock()?;
    for offset in (0..file.metadata()?.len()).step_by(4096) {
        let mut word = [0; 8];
        file.read_exact_at(&mut word, offset)?;
        let active = u64::from_ne_bytes(word);
        if !(1..=2).contains(&active) {
            continue;
        }
        let at = offset + 8 + (active - 1) * 2044;
        let mut key = [0; 4];
        file.read_exact_at(&mut key, at)?;
        if key == pid.to_le_bytes() {
            let text = text.as_ref();
            assert!(text.len() <= 2036);
            file.write_all_at(&(text.len() as u32).to_le_bytes(), at + 4)?;
            return file.write_all_at(text, at + 8);
        }
    }
    Err(std::io::ErrorKind::NotFound.into())
}
