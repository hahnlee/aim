// Inspect or corrupt a committed receipt while the fixture owner is stopped.
pub fn snapshot(table: &std::path::Path, pid: i32) -> std::io::Result<[u8; 2044]> {
    aim_storage::process_namespace::mount_table(table, false)?
        .access(None, false, |b| {
            Ok((b[..4] == pid.to_le_bytes()).then_some(*b))
        })?
        .ok_or(std::io::ErrorKind::NotFound.into())
}
pub fn overwrite(table: &std::path::Path, pid: i32, text: impl AsRef<[u8]>) -> std::io::Result<()> {
    let mut bytes = snapshot(table, pid)?;
    let text = text.as_ref();
    assert!(text.len() <= 2036);
    bytes[4..8].copy_from_slice(&(text.len() as u32).to_le_bytes());
    bytes[8..8 + text.len()].copy_from_slice(text);
    aim_storage::process_namespace::mount_table(table, false)?
        .access(Some(&bytes), false, |b| {
            Ok((b[..4] == pid.to_le_bytes()).then_some(()))
        })?
        .ok_or(std::io::ErrorKind::NotFound.into())
}
