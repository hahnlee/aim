//! Readers that accept init's bootstrap service link as well as live records.
//! Brokers requiring a regular file must retain their no-follow checks.
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

/// Keep the shared lock through parsing and any process incarnation check.
pub fn with_entry<T>(path: &Path, inspect: impl FnOnce(&str) -> T) -> io::Result<T> {
    let file = File::open(path)?;
    file.lock_shared()?;
    let mut text = String::new();
    (&file).read_to_string(&mut text)?;
    Ok(inspect(&text))
}
