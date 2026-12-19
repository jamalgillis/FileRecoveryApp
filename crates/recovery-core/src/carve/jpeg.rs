use super::{Carved, Confidence, Reader};
use crate::Result;

const SOS: u8 = 0xda;
const EOI: u8 = 0xd9;

pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let mut pos = 2;
    let (mut has_frame, mut has_scan) = (false, false);
    let whole = loop {
        let Some([0xff, marker]) = r.array(pos)? else {
            break false;
        };
        match marker {
            // Fill byte before a marker.
            0xff => {
                pos += 1;
                continue;
            }
            EOI => {
                pos += 2;
                break has_frame && has_scan;
            }
            0xc0..=0xcf | 0xda..=0xef | 0xfe => {}
            _ => break false,
        }
        let Some(len) = r.array(pos + 2)?.map(u16::from_be_bytes) else {
            break false;
        };
        if len < 2 || pos + 2 + u64::from(len) > r.len() {
            break false;
        }
        // C4, C8 and CC are not frame headers.
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            has_frame = true;
        }
        pos += 2 + u64::from(len);
        if marker == SOS {
            has_scan = true;
            pos = skip_image_data(r, pos)?;
        }
    };
    // Without any image data there is nothing to show.
    Ok((has_frame && has_scan).then_some(Carved {
        size: pos,
        extension: "jpg",
        confidence: if whole {
            Confidence::High
        } else {
            Confidence::Low
        },
    }))
}

/// Position of the first marker that is not part of the compressed data.
fn skip_image_data(r: &mut Reader, mut pos: u64) -> Result<u64> {
    loop {
        let chunk = r.chunk(pos)?;
        if chunk.is_empty() {
            return Ok(pos);
        }
        match memchr::memchr(0xff, chunk) {
            None => pos += chunk.len() as u64,
            Some(i) => {
                pos += i as u64;
                match r.array(pos)? {
                    // Escaped FF, or a restart marker.
                    Some([_, 0x00 | 0xd0..=0xd7]) => pos += 2,
                    Some(_) => return Ok(pos),
                    None => return Ok(pos + 1),
                }
            }
        }
    }
}
