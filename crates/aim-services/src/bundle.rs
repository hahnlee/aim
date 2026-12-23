//! `Bundle` in its parcel form (`BaseBundle.writeToParcelInner`,
//! `Parcel.writeArrayMapInternal` and `writeValue` at the pinned tag), for
//! the few values native services exchange with the original ones: strings,
//! string arrays and lists, ints, int and long arrays and booleans, a
//! parcelable or a serializable written by the caller and a
//! `MemoryIntArray`; a length-prefixed value read (a parcelable, a map, a
//! serializable) is kept as its bytes for the caller to read.

use std::collections::HashMap;

use aim_binder_host::parcel::{BAD_VALUE, Parcel, Reader, Result};

/// `BaseBundle.BUNDLE_MAGIC` and `BUNDLE_MAGIC_NATIVE`.
pub const MAGIC: i32 = 0x4C44_4E42;
pub const MAGIC_NATIVE: i32 = 0x4C44_4E44;

/// `String.hashCode`, which orders an `ArrayMap`'s keys.
pub(crate) fn java_hash(s: &str) -> i32 {
    s.encode_utf16()
        .fold(0i32, |h, c| h.wrapping_mul(31).wrapping_add(c as i32))
}

/// The order an `ArraySet` or `ArrayMap` keeps its keys in: by hash,
/// then as added.
pub(crate) fn array_order<T>(mut items: Vec<T>, key: impl Fn(&T) -> &str) -> Vec<T> {
    items.sort_by_key(|i| java_hash(key(i)));
    items
}

/// `Parcel.VAL_*`.
const VAL_NULL: i32 = -1;
const VAL_STRING: i32 = 0;
const VAL_INTEGER: i32 = 1;
const VAL_MAP: i32 = 2;
const VAL_PARCELABLE: i32 = 4;
const VAL_LONG: i32 = 6;
const VAL_FLOAT: i32 = 7;
const VAL_BOOLEAN: i32 = 9;
const VAL_LIST: i32 = 11;
const VAL_SPARSEARRAY: i32 = 12;
const VAL_STRINGARRAY: i32 = 14;
const VAL_PARCELABLEARRAY: i32 = 16;
const VAL_OBJECTARRAY: i32 = 17;
const VAL_INTARRAY: i32 = 18;
const VAL_LONGARRAY: i32 = 19;
const VAL_SERIALIZABLE: i32 = 21;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    String(Option<String>),
    Int(i32),
    Long(i64),
    Float(f32),
    Bool(bool),
    /// A `String[]` (`writeStringArray`).
    StringArray(Vec<Option<String>>),
    /// An `int[]` (`writeIntArray`).
    IntArray(Vec<i32>),
    /// A `long[]` (`writeLongArray`).
    LongArray(Vec<i64>),
    /// A length-prefixed value (`Parcel.isLengthPrefixed`): its type and
    /// where its bytes are in the parcel read.
    Lazy {
        kind: i32,
        start: usize,
        len: usize,
    },
}

impl Value {
    fn write(&self, p: &mut Parcel) {
        match self {
            Value::Null => p.write_i32(VAL_NULL),
            Value::String(s) => {
                p.write_i32(VAL_STRING);
                p.write_string16(s.as_deref());
            }
            Value::Int(v) => {
                p.write_i32(VAL_INTEGER);
                p.write_i32(*v);
            }
            Value::Long(v) => {
                p.write_i32(VAL_LONG);
                p.write_i64(*v);
            }
            Value::Float(v) => {
                p.write_i32(VAL_FLOAT);
                p.write_f32(*v);
            }
            Value::Bool(v) => {
                p.write_i32(VAL_BOOLEAN);
                p.write_bool(*v);
            }
            Value::StringArray(items) => {
                p.write_i32(VAL_STRINGARRAY);
                p.write_i32(items.len() as i32);
                for item in items {
                    p.write_string16(item.as_deref());
                }
            }
            Value::IntArray(items) => {
                p.write_i32(VAL_INTARRAY);
                p.write_i32(items.len() as i32);
                for item in items {
                    p.write_i32(*item);
                }
            }
            Value::LongArray(items) => {
                p.write_i32(VAL_LONGARRAY);
                p.write_i32(items.len() as i32);
                for item in items {
                    p.write_i64(*item);
                }
            }
            Value::Lazy { .. } => unreachable!("lazy values are only read"),
        }
    }
}

/// `Parcel.isLengthPrefixed`: a value of `kind` follows its length.
pub(crate) fn is_length_prefixed(kind: i32) -> bool {
    matches!(
        kind,
        VAL_MAP
            | VAL_PARCELABLE
            | VAL_LIST
            | VAL_SPARSEARRAY
            | VAL_PARCELABLEARRAY
            | VAL_OBJECTARRAY
            | VAL_SERIALIZABLE
    )
}

/// `writeBundle` of a bundle with `entries`, in the order its `ArrayMap`
/// keeps them: by key hash, then as put.
pub fn write(p: &mut Parcel, entries: &[(&str, Value)]) {
    let entries: Vec<(Option<&str>, Value)> =
        entries.iter().map(|(k, v)| (Some(*k), v.clone())).collect();
    write_nullable(p, &entries);
}

/// [`write`] of a bundle whose keys may be null (`ArrayMap` hashes null as
/// 0; `writeString` writes it as null).
pub fn write_nullable(p: &mut Parcel, entries: &[(Option<&str>, Value)]) {
    if entries.is_empty() {
        return p.write_i32(0);
    }
    let length_at = p.position();
    p.write_i32(-1);
    p.write_i32(MAGIC);
    let start = p.position();
    p.write_i32(entries.len() as i32);
    let mut ordered: Vec<_> = entries.iter().collect();
    ordered.sort_by_key(|(k, _)| k.map_or(0, java_hash));
    for (key, value) in ordered {
        p.write_string16(*key);
        value.write(p);
    }
    let length = (p.position() - start) as i32;
    p.set_i32_at(length_at, length);
    p.write_bool(false); // no value written is an intent
}

/// `readBundle`: its entries, or none for a null bundle.
pub fn read(r: &mut Reader<'_>) -> Result<Option<HashMap<String, Value>>> {
    let length = r.read_i32()?;
    if length < 0 {
        return Ok(None);
    }
    let mut entries = HashMap::new();
    if length == 0 {
        return Ok(Some(entries));
    }
    if !matches!(r.read_i32()?, MAGIC | MAGIC_NATIVE) {
        return Err(BAD_VALUE);
    }
    let end = r.position() + length as usize;
    for _ in 0..r.read_i32()?.max(0) {
        let key = r.read_string16()?.ok_or(BAD_VALUE)?;
        let value = match r.read_i32()? {
            VAL_NULL => Value::Null,
            VAL_STRING => Value::String(r.read_string16()?),
            VAL_INTEGER => Value::Int(r.read_i32()?),
            VAL_LONG => Value::Long(r.read_i64()?),
            VAL_FLOAT => Value::Float(r.read_f32()?),
            VAL_BOOLEAN => Value::Bool(r.read_bool()?),
            VAL_STRINGARRAY => {
                let n = r.read_i32()?;
                Value::StringArray(
                    (0..n.max(0))
                        .map(|_| r.read_string16())
                        .collect::<Result<_>>()?,
                )
            }
            VAL_INTARRAY => {
                let n = r.read_i32()?;
                Value::IntArray((0..n.max(0)).map(|_| r.read_i32()).collect::<Result<_>>()?)
            }
            VAL_LONGARRAY => {
                let n = r.read_i32()?;
                Value::LongArray((0..n.max(0)).map(|_| r.read_i64()).collect::<Result<_>>()?)
            }
            kind if is_length_prefixed(kind) => {
                let len = usize::try_from(r.read_i32()?).map_err(|_| BAD_VALUE)?;
                let start = r.position();
                r.skip(len)?;
                Value::Lazy { kind, start, len }
            }
            _ => return Err(BAD_VALUE),
        };
        entries.insert(key, value);
    }
    if r.position() != end {
        return Err(BAD_VALUE);
    }
    r.read_bool()?; // has an intent
    Ok(Some(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let entries = [
            ("value", Value::String(Some("1".into()))),
            ("_user", Value::Int(10)),
            ("_track_generation", Value::Null),
            ("flag", Value::Bool(true)),
            ("ratio", Value::Float(5.5)),
            ("names", Value::StringArray(vec![Some("a".into()), None])),
            ("uids", Value::IntArray(vec![10100, 10101])),
        ];
        let mut p = Parcel::new();
        write(&mut p, &entries);
        let mut r = Reader::new(p.data(), &[]);
        let read = read(&mut r).unwrap().unwrap();
        assert_eq!(r.remaining(), 0);
        for (key, value) in entries {
            assert_eq!(read[key], value);
        }
    }

    /// `ArrayMap.append` logs and re-sorts keys a parcel holds out of hash
    /// order, whatever order they were put in.
    #[test]
    fn keys_are_written_in_array_map_order() {
        let mut p = Parcel::new();
        write(
            &mut p,
            &[
                ("android.os.extra.CYCLE_COUNT", Value::Int(2)),
                ("seq", Value::Int(1)),
            ],
        );
        let mut r = Reader::new(p.data(), &[]);
        r.read_i32().unwrap();
        r.read_i32().unwrap();
        assert_eq!(r.read_i32().unwrap(), 2);
        assert_eq!(r.read_string16().unwrap().as_deref(), Some("seq"));
        r.read_i32().unwrap();
        r.read_i32().unwrap();
        assert_eq!(
            r.read_string16().unwrap().as_deref(),
            Some("android.os.extra.CYCLE_COUNT")
        );
    }

    #[test]
    fn keeps_lazy_values_as_bytes() {
        let mut p = Parcel::new();
        p.write_i32(0); // length, below
        p.write_i32(MAGIC);
        p.write_i32(1);
        p.write_string16(Some("value"));
        p.write_i32(VAL_SERIALIZABLE);
        p.write_i32(8);
        p.write_i64(7);
        let length = (p.position() - 8) as i32;
        p.set_i32_at(0, length);
        p.write_bool(false);
        let mut r = Reader::new(p.data(), &[]);
        let read = read(&mut r).unwrap().unwrap();
        let Value::Lazy { kind, start, len } = read["value"] else {
            panic!("not lazy");
        };
        assert_eq!((kind, len), (VAL_SERIALIZABLE, 8));
        r.set_position(start);
        assert_eq!(r.read_i64(), Ok(7));
    }
}
