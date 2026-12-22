//! The profile an app ships in its APK (`assets/dexopt/baseline.prof`), in
//! the format this ART reads.
//!
//! The asset is version `010`, the one androidx's ProfileInstaller
//! transcodes on the device the first time the app runs, for the next
//! background dexopt to compile. The layouts are ART's
//! (`libprofile/profile/profile_compilation_info.cc`) of either version.

use aim_apps::apk::Files;
use std::io::Read;
use std::path::Path;

const ASSET: &str = "assets/dexopt/baseline.prof";
/// `kFlagHot | kFlagStartup | kFlagPostStartup`, all that version `010` has.
const METHOD_FLAGS: u16 = 0b111;
const DEX_FILES: u32 = 0;
const CLASSES: u32 = 2;
const METHODS: u32 = 3;
/// `type_ids_size` in a dex file's header.
const TYPE_IDS_SIZE: usize = 64;

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (bytes, rest) = self
            .0
            .split_at_checked(len)
            .ok_or("truncated baseline profile")?;
        self.0 = rest;
        Ok(bytes)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
}

/// The profile of the APK at `path`, if it ships one.
pub fn embedded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let error = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let apk = Files::open(path).map_err(|e| error(&e))?;
    let Some(asset) = apk.file_if_present(ASSET).map_err(|e| error(&e))? else {
        return Ok(None);
    };
    let name = path.file_name().unwrap().to_string_lossy();
    transcode(&asset, &name, |dex| {
        let dex = apk.file(dex).map_err(|e| e.to_string())?;
        let count = dex.get(TYPE_IDS_SIZE..).ok_or("truncated dex file")?;
        Input(count).u32()
    })
    .map(Some)
    .map_err(|e| error(&e))
}

/// `asset` for the APK named `apk`; `type_ids` counts a dex file's types,
/// which version `010` does not record.
fn transcode(
    asset: &[u8],
    apk: &str,
    type_ids: impl Fn(&str) -> Result<u32, String>,
) -> Result<Vec<u8>, String> {
    let mut input = Input(asset);
    if input.bytes(8)? != b"pro\x00010\0" {
        return Err("a baseline profile of an unknown version".into());
    }
    let count = input.u8()?;
    let size = input.u32()? as usize;
    let compressed = input.u32()? as usize;
    let mut body = Vec::new();
    flate2::read::ZlibDecoder::new(input.bytes(compressed)?)
        .take(size as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|e| e.to_string())?;
    if body.len() != size {
        return Err("a baseline profile of another size than its header's".into());
    }

    let mut body = Input(&body);
    let mut dexes = u16::from(count).to_le_bytes().to_vec();
    let mut lines = Vec::new();
    for _ in 0..count {
        let key_len = body.u16()?;
        let classes = body.u16()?;
        let hot_size = body.u32()? as usize;
        let checksum = body.u32()?;
        let method_ids = body.u32()?;
        let dex = std::str::from_utf8(body.bytes(key_len.into())?).map_err(|e| e.to_string())?;
        let key = match dex {
            "classes.dex" => apk.to_owned(),
            _ => format!("{apk}!{dex}"),
        };
        dexes.extend(checksum.to_le_bytes());
        dexes.extend(type_ids(dex)?.to_le_bytes());
        dexes.extend(method_ids.to_le_bytes());
        dexes.extend((key.len() as u16).to_le_bytes());
        dexes.extend(key.as_bytes());
        lines.push((classes, hot_size, method_ids as usize));
    }
    let (mut classes, mut methods) = (Vec::new(), Vec::new());
    for (index, (class_count, hot_size, method_ids)) in lines.into_iter().enumerate() {
        let index = (index as u16).to_le_bytes();
        // Either version has the same encoding of a method, its inline
        // caches aside, which a profile made at build time has none of.
        let hot = body.bytes(hot_size)?;
        let (hot_methods, rest) = hot.as_chunks::<4>();
        if !rest.is_empty() || hot_methods.iter().any(|method| method[2..] != [0, 0]) {
            return Err("a baseline profile with inline caches".into());
        }
        classes.extend(index);
        classes.extend(class_count.to_le_bytes());
        classes.extend(body.bytes(usize::from(class_count) * 2)?);
        let bitmap = body.bytes((method_ids * 2).div_ceil(8))?;
        methods.extend(index);
        methods.extend(((2 + bitmap.len() + hot.len()) as u32).to_le_bytes());
        methods.extend(METHOD_FLAGS.to_le_bytes());
        methods.extend(bitmap);
        methods.extend(hot);
    }
    if !body.0.is_empty() {
        return Err("a baseline profile with trailing data".into());
    }

    let sections = [(DEX_FILES, dexes), (CLASSES, classes), (METHODS, methods)];
    let mut out = b"pro\x00015\0".to_vec();
    out.extend((sections.len() as u32).to_le_bytes());
    let mut offset = out.len() + sections.len() * 16;
    for (kind, data) in &sections {
        // An inflated size of 0: stored plain.
        for field in [*kind, offset as u32, data.len() as u32, 0] {
            out.extend(field.to_le_bytes());
        }
        offset += data.len();
    }
    out.extend(sections.into_iter().flat_map(|(_, data)| data));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn asset(hot: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for (key, classes) in [("classes.dex", 1u16), ("classes2.dex", 0)] {
            let hot = if classes == 1 { hot } else { &[] };
            body.extend((key.len() as u16).to_le_bytes());
            body.extend(classes.to_le_bytes());
            body.extend((hot.len() as u32).to_le_bytes());
            body.extend(0x1234_5678u32.to_le_bytes());
            body.extend(5u32.to_le_bytes());
            body.extend(key.as_bytes());
        }
        body.extend(hot);
        body.extend([9, 0]); // the class
        body.extend([0b0010_0001, 0b10]); // methods 0 at startup, 0 and 4 after
        body.extend([0, 0]);
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
        zlib.write_all(&body).unwrap();
        let zlib = zlib.finish().unwrap();
        let mut out = b"pro\x00010\0\x02".to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend((zlib.len() as u32).to_le_bytes());
        out.extend(zlib);
        out
    }

    #[test]
    fn sections_follow_the_dex_files() {
        let out = transcode(&asset(&[3, 0, 0, 0]), "A.apk", |_| Ok(7)).unwrap();
        let word = |at: usize| u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
        assert_eq!(&out[..8], b"pro\x00015\0");
        assert_eq!(word(8), 3);
        let section = |i: usize| {
            let at = 12 + i * 16;
            assert_eq!(word(at + 12), 0);
            let start = word(at + 4) as usize;
            (word(at), &out[start..start + word(at + 8) as usize])
        };
        let mut dexes = vec![2, 0];
        for key in ["A.apk", "A.apk!classes2.dex"] {
            dexes.extend([0x78, 0x56, 0x34, 0x12, 7, 0, 0, 0, 5, 0, 0, 0]);
            dexes.extend([key.len() as u8, 0]);
            dexes.extend(key.as_bytes());
        }
        assert_eq!(section(0), (DEX_FILES, &dexes[..]));
        assert_eq!(section(1), (CLASSES, &[0, 0, 1, 0, 9, 0, 1, 0, 0, 0][..]));
        let methods = [
            0,
            0,
            8,
            0,
            0,
            0,
            7,
            0,
            0b0010_0001,
            0b10,
            3,
            0,
            0,
            0, // classes.dex
            1,
            0,
            4,
            0,
            0,
            0,
            7,
            0,
            0,
            0,
        ];
        assert_eq!(section(2), (METHODS, &methods[..]));
        let end = word(12 + 2 * 16 + 4) as usize + methods.len();
        assert_eq!(out.len(), end);
    }

    #[test]
    fn what_it_cannot_carry_over_is_an_error() {
        let read = |asset: &[u8]| transcode(asset, "A.apk", |_| Ok(7));
        assert!(read(&asset(&[3, 0, 1, 0])).is_err());
        assert!(read(b"pro\x00015\0").is_err());
        let whole = asset(&[]);
        assert!(read(&whole[..whole.len() - 1]).is_err());
    }
}
