//! Icons and bitmaps.

use super::*;

/// `ColorStateList(Parcel)`.
pub(super) fn color_state_list(r: &mut Reader<'_>) -> Result<()> {
    for _ in 0..r.read_i32()?.max(0) {
        skip_array(r, 4)?;
    }
    skip_array(r, 4)
}

/// `Icon(Parcel)`.
pub(crate) fn icon(r: &mut Reader<'_>, files: &dyn Files) -> Result<Icon> {
    icon_typed(r, files).map(|(_, icon, _)| icon)
}

/// `Icon(Parcel)`, with its type (`Icon.TYPE_*`) and whether it has a
/// tint.
pub(crate) fn icon_typed(r: &mut Reader<'_>, files: &dyn Files) -> Result<(i32, Icon, bool)> {
    let ty = r.read_i32()?;
    let icon = match ty {
        // TYPE_BITMAP, TYPE_ADAPTIVE_BITMAP
        1 | 5 => bitmap(r, files)?.map_or(Icon::Unreadable, Icon::Image),
        // TYPE_RESOURCE: package, id, monochrome, inset scale
        2 => {
            let package = r.read_string16()?.unwrap_or_default();
            let id = r.read_i32()?;
            r.read_bool()?;
            r.read_f32()?;
            Icon::Resource { package, id }
        }
        // TYPE_DATA: its length, then `writeBlob` (the length again, then
        // the blob)
        3 => {
            r.read_i32()?;
            let len = r.read_i32()?;
            blob(r, files, len)?
                .map(|d| Icon::Image(Image::Encoded(d)))
                .unwrap_or(Icon::Unreadable)
        }
        // TYPE_URI, TYPE_URI_ADAPTIVE_BITMAP
        4 | 6 => Icon::Uri(r.read_string16()?.unwrap_or_default()),
        _ => return Err(BAD_VALUE),
    };
    let tinted = typed(r, color_state_list)?.is_some();
    r.read_i32()?; // blend mode
    Ok((ty, icon, tinted))
}

/// `Parcel.writeBlob`'s content after its length: in place, or an ashmem
/// file.
fn blob(r: &mut Reader<'_>, files: &dyn Files, len: i32) -> Result<Option<Vec<u8>>> {
    if len < 0 {
        return Ok(None);
    }
    match r.read_i32()? {
        // BLOB_INPLACE
        0 => {
            let at = r.position();
            r.skip(len as usize)?;
            let (bytes, _) = r.since(at);
            Ok(Some(bytes[..len as usize].to_vec()))
        }
        // BLOB_ASHMEM_IMMUTABLE, BLOB_ASHMEM_MUTABLE
        1 | 2 => {
            let fd = r.read_fd()?;
            Ok(files.read(fd, len as usize))
        }
        _ => Err(BAD_VALUE),
    }
}

/// `writeByteArray`: its length (-1 for null), then the bytes.
pub(super) fn byte_array(r: &mut Reader<'_>) -> Result<Option<Vec<u8>>> {
    let n = r.read_i32()?;
    if n < 0 {
        return Ok(None);
    }
    let at = r.position();
    r.skip(n as usize)?;
    Ok(Some(r.since(at).0[..n as usize].to_vec()))
}

/// `SkColorType` values a parcelled bitmap has on Android.
const ALPHA_8: i32 = 1;

const RGB_565: i32 = 2;

pub(super) const RGBA_8888: i32 = 4;

const BGRA_8888: i32 = 6;

const GRAY_8: i32 = 14;

/// `SkAlphaType`: kOpaque, kPremul.
const OPAQUE: i32 = 1;

pub(super) const PREMUL: i32 = 2;

/// `Bitmap.writeToParcel`: `Bitmap_writeToParcel`'s pixels, as RGBA if the
/// format is one the Mac takes, then its gainmap (`writeBoolean`, then
/// `writeTypedObject(Gainmap)`), read past: the Mac shows the base image,
/// as a display without HDR does.
pub(crate) fn bitmap(r: &mut Reader<'_>, files: &dyn Files) -> Result<Option<Image>> {
    bitmap_at(r, files, 0)
}

fn bitmap_at(r: &mut Reader<'_>, files: &dyn Files, depth: usize) -> Result<Option<Image>> {
    let image = native_bitmap(r, files)?;
    if r.read_i32()? != 0 {
        gainmap(r, files, depth)?;
    }
    Ok(image)
}

/// `Gainmap.writeToParcel` as `writeTypedObject` writes it: its contents
/// (`writeTypedObject(Bitmap)`), then `Gainmap_writeToParcel`'s metadata,
/// 17 floats (ratio min, max, gamma and epsilon SDR and HDR, three each,
/// and the SDR and HDR display ratios) and the base image's type.
fn gainmap(r: &mut Reader<'_>, files: &dyn Files, depth: usize) -> Result<()> {
    if depth >= 8 {
        return Err(BAD_VALUE);
    }
    if r.read_i32()? == 0 {
        return Ok(());
    }
    if r.read_i32()? != 0 {
        bitmap_at(r, files, depth + 1)?;
    }
    r.skip(18 * 4)
}

/// `Bitmap_writeToParcel`: its pixels as RGBA, if the format is one the
/// Mac takes.
fn native_bitmap(r: &mut Reader<'_>, files: &dyn Files) -> Result<Option<Image>> {
    r.read_i32()?; // mutable
    let color_type = r.read_i32()?;
    let alpha_type = r.read_i32()?;
    byte_array(r)?; // color space
    let width = r.read_i32()?;
    let height = r.read_i32()?;
    let row_bytes = r.read_i32()?;
    r.read_i32()?; // density
    r.read_i64()?; // id
    let pixels = match r.read_i32()? {
        // BlobType::IN_PLACE
        0 => byte_array(r)?,
        // BlobType::ASHMEM: its size, then a ParcelFileDescriptor
        1 => {
            let size = r.read_i32()?;
            if r.read_i32()? == 0 {
                None
            } else {
                r.read_i32()?; // no comm channel
                let fd = r.read_fd()?;
                files.read(fd, size.max(0) as usize)
            }
        }
        _ => return Err(BAD_VALUE),
    };
    let (Some(pixels), true) = (pixels, width > 0 && height > 0 && row_bytes > 0) else {
        return Ok(None);
    };
    let (w, h, stride) = (width as usize, height as usize, row_bytes as usize);
    let bpp = match color_type {
        RGBA_8888 | BGRA_8888 => 4,
        RGB_565 => 2,
        ALPHA_8 | GRAY_8 => 1,
        _ => return Ok(None),
    };
    if stride < w * bpp || pixels.len() < stride * (h - 1) + w * bpp {
        return Ok(None);
    }
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &pixels[y * stride..][..w * bpp];
        for p in row.chunks_exact(bpp) {
            rgba.extend_from_slice(&match color_type {
                RGBA_8888 => [p[0], p[1], p[2], p[3]],
                BGRA_8888 => [p[2], p[1], p[0], p[3]],
                RGB_565 => {
                    let v = u16::from_le_bytes([p[0], p[1]]);
                    let c = |bits: u16, max: u16| (u32::from(bits) * 255 / u32::from(max)) as u8;
                    [c(v >> 11, 31), c((v >> 5) & 63, 63), c(v & 31, 31), 255]
                }
                ALPHA_8 => [0, 0, 0, p[0]],
                _ => [p[0], p[0], p[0], 255],
            });
        }
    }
    Ok(Some(Image::Rgba {
        width: width as u32,
        height: height as u32,
        premultiplied: alpha_type == PREMUL || alpha_type == OPAQUE,
        pixels: rgba,
    }))
}
