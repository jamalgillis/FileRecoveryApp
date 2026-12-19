use super::{Carved, Confidence, Reader};
use crate::Result;

pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let Some(header) = r.array::<13>(0)? else {
        return Ok(None);
    };
    let mut pos = 13 + color_table(header[10]);
    let mut has_image = false;
    let whole = loop {
        match r.array(pos)? {
            // Extension: label, then data blocks.
            Some([0x21]) => pos += 2,
            // Image: position, flags, colors, code size, then data blocks.
            Some([0x2c]) => {
                let Some(image) = r.array::<11>(pos)? else {
                    break false;
                };
                if !(2..=8).contains(
                    &r.array(pos + 10 + color_table(image[9]))?
                        .map_or(0, |[b]| b),
                ) {
                    break false;
                }
                has_image = true;
                pos += 11 + color_table(image[9]);
            }
            Some([0x3b]) => {
                pos += 1;
                break true;
            }
            _ => break false,
        }
        while let Some([len]) = r.array(pos)? {
            pos += 1 + u64::from(len);
            if len == 0 {
                break;
            }
        }
    };
    Ok(has_image.then_some(Carved {
        size: pos.min(r.len()),
        extension: "gif",
        confidence: if whole {
            Confidence::High
        } else {
            Confidence::Low
        },
    }))
}

fn color_table(flags: u8) -> u64 {
    if flags & 0x80 == 0 {
        0
    } else {
        3 << ((flags & 7) + 1)
    }
}
