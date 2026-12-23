//! Checks a parcelled `PersistableBundle` (`BaseBundle.readFromParcelInner`,
//! `Parcel.readValue`) at the pinned tag, for a service that only needs it
//! to be well formed.

use aim_binder_host::parcel::{BAD_VALUE, Reader, Result};

use crate::bundle::{MAGIC, MAGIC_NATIVE};

/// Reads a bundle; whether it has any entry.
pub fn read(reader: &mut Reader<'_>) -> Result<bool> {
    let bytes = reader.read_i32()?;
    if bytes == 0 {
        return Ok(false);
    }
    if bytes < 0 || !matches!(reader.read_i32()?, MAGIC | MAGIC_NATIVE) {
        return Err(BAD_VALUE);
    }
    if bytes as usize > reader.remaining() {
        return Err(BAD_VALUE);
    }
    let end = reader.position() + bytes as usize;
    let count = reader.read_i32()?;
    if count < 0 || count as usize > bytes as usize / 8 {
        return Err(BAD_VALUE);
    }
    for _ in 0..count {
        reader.read_string16()?;
        read_value(reader)?;
        if reader.position() > end {
            return Err(BAD_VALUE);
        }
    }
    if reader.position() != end {
        return Err(BAD_VALUE);
    }
    reader.read_bool()?; // hasIntent; no intent graph is accepted.
    Ok(count > 0)
}

/// `Parcel.VAL_*` of what `PersistableBundle.isValidType` accepts.
fn read_value(reader: &mut Reader<'_>) -> Result<()> {
    let kind = reader.read_i32()?;
    match kind {
        -1 => {}
        0 => drop(reader.read_string16()?),
        1 => drop(reader.read_i32()?),
        6 | 8 => drop(reader.read_i64()?),
        9 => drop(reader.read_bool()?),
        25 => drop(read(reader)?),
        14 | 18 | 19 | 23 | 28 => {
            let count = reader.read_i32()?;
            if count == -1 {
                return Ok(());
            }
            if count < 0 || count as usize > reader.remaining() / 4 {
                return Err(BAD_VALUE);
            }
            for _ in 0..count {
                match kind {
                    14 => drop(reader.read_string16()?),
                    18 => drop(reader.read_i32()?),
                    23 => drop(reader.read_bool()?),
                    _ => drop(reader.read_i64()?),
                }
            }
        }
        _ => return Err(BAD_VALUE),
    }
    Ok(())
}
