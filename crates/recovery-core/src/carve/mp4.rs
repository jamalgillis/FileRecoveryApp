use super::{Carved, Confidence, Reader};
use crate::Result;

/// Follows the top-level boxes of an MP4 or QuickTime file.
pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let mut extension = "mov";
    let mut pos = 0;
    let (mut has_index, mut has_media, mut cut_off) = (false, false, false);
    while let Some([a, b, c, d, kind @ ..]) = r.array::<8>(pos)? {
        let mut size = u64::from(u32::from_be_bytes([a, b, c, d]));
        let mut header = 8;
        if size == 1 {
            size = r.array(pos + 8)?.map_or(0, u64::from_be_bytes);
            header = 16;
        }
        // Size 0 means "to the end of the file", which carving cannot know.
        if size < header {
            break;
        }
        match &kind {
            b"ftyp" if pos == 0 => {
                let Some(brand) = r.array::<4>(8)? else {
                    return Ok(None);
                };
                extension = match &brand {
                    b"qt  " => "mov",
                    b"M4A " | b"M4B " => "m4a",
                    // Still images share this container but are another format.
                    b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif" => return Ok(None),
                    _ => "mp4",
                };
            }
            b"moov" if !has_index => {
                if !matches!(
                    r.array::<4>(pos + header + 4)?.as_ref(),
                    Some(b"mvhd" | b"cmov")
                ) {
                    break;
                }
                has_index = true;
            }
            b"mdat" | b"moof" => has_media = true,
            b"free" | b"skip" | b"wide" | b"uuid" | b"udta" | b"meta" | b"pnot" | b"sidx"
            | b"ssix" | b"styp" | b"prft" | b"emsg" | b"mfra" | b"pdin" => {}
            // Not a box, or the start of the next file.
            _ => break,
        }
        match pos.checked_add(size) {
            Some(end) if end <= r.len() => pos = end,
            _ => {
                pos = r.len();
                cut_off = true;
                break;
            }
        }
    }
    let confidence = match (has_index, has_media) {
        (true, true) if !cut_off => Confidence::High,
        // Media without its index, or an index whose media is elsewhere. Only
        // believable with an `ftyp` box in front.
        _ if (has_index || has_media) && matches!(r.array(4)?, Some([b'f', b't', b'y', b'p'])) => {
            Confidence::Low
        }
        _ => return Ok(None),
    };
    Ok(Some(Carved {
        size: pos,
        extension,
        confidence,
    }))
}
