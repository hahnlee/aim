//! An AIM program binary carries ANGLE's opaque payload plus the guest's
//! external sampler names. Their uniform locations can change when reloaded.
const MAGIC: &[u8; 8] = b"AIMGPB\0\x01";
const FIXED: usize = MAGIC.len() + 4;

pub fn header(names: &[String]) -> Vec<u8> {
    let count = names.iter().map(|name| name.len() + 1).sum::<usize>();
    let mut data = Vec::with_capacity(FIXED + count);
    data.extend_from_slice(MAGIC);
    data.extend_from_slice(&(count as u32).to_le_bytes());
    for name in names {
        data.extend_from_slice(name.as_bytes());
        data.push(0);
    }
    data
}

pub fn header_len(names: &[String]) -> usize {
    FIXED + names.iter().map(|name| name.len() + 1).sum::<usize>()
}

pub fn decode(bytes: &[u8]) -> Option<(Vec<String>, &[u8])> {
    let bytes = bytes.strip_prefix(MAGIC)?;
    let (length, rest) = bytes.split_at_checked(4)?;
    let metadata_len = u32::from_le_bytes(length.try_into().ok()?) as usize;
    let (metadata, payload) = rest.split_at_checked(metadata_len)?;
    if payload.is_empty() {
        return None;
    }
    let mut names = Vec::new();
    if !metadata.is_empty() {
        for name in metadata.strip_suffix(&[0])?.split(|&b| b == 0) {
            if name.is_empty()
                || !name
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"_[].".contains(b))
            {
                return None;
            }
            names.push(std::str::from_utf8(name).ok()?.to_owned());
        }
    }
    Some((names, payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_one_and_array_names_round_trip_without_touching_driver_bytes() {
        for names in [
            vec![],
            vec!["a".into()],
            vec!["tex".into(), "image_2[0]".into()],
        ] {
            let mut binary = header(&names);
            assert_eq!(binary.len(), header_len(&names));
            binary.extend_from_slice(&[0, 0xff, 7, 0]);
            let (decoded, payload) = decode(&binary).unwrap();
            assert_eq!(decoded, names);
            assert_eq!(payload, &[0, 0xff, 7, 0]);
        }
    }
    #[test]
    fn unsupported_versions_undecorated_payload_and_truncation_are_cache_misses() {
        let rec = header(&["uTex".into()]);
        assert!(decode(b"original ANGLE program binary").is_none());
        for len in 0..=rec.len() {
            assert!(decode(&rec[..len]).is_none());
        }
        let mut future = rec.clone();
        future[7] = 2;
        future.push(1);
        assert!(decode(&future).is_none());
        let mut truncated = rec.clone();
        truncated[8..12].copy_from_slice(&300u32.to_le_bytes());
        assert!(decode(&truncated).is_none());
        let mut invalid = rec.clone();
        invalid[rec.len() - 1] = b'q';
        invalid.push(3);
        assert!(decode(&invalid).is_none());
    }
}
