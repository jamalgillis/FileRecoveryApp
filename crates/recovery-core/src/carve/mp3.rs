use super::{Carved, Confidence, Reader, SECTOR};
use crate::Result;

pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let mut pos = 0;
    let tagged = matches!(r.array(0)?, Some([b'I', b'D', b'3']));
    if tagged {
        let Some(tag) = r.array::<10>(0)? else {
            return Ok(None);
        };
        let size = &tag[6..];
        if !(2..=4).contains(&tag[3]) || size.iter().any(|b| b & 0x80 != 0) {
            return Ok(None);
        }
        pos = 10 + size.iter().fold(0, |n, b| n << 7 | u64::from(*b));
        if tag[5] & 0x10 != 0 {
            pos += 10; // footer
        }
    }

    // A frame header is only 11 fixed bits, so what counts is a run of frames
    // that each end exactly where the next one starts.
    let mut frames = 0;
    let mut format = None;
    while let Some(header) = r.array(pos)? {
        let Some((frame_format, len)) = frame(header) else {
            break;
        };
        if *format.get_or_insert(frame_format) != frame_format || pos + len > r.len() {
            break;
        }
        frames += 1;
        pos += len;
    }
    let confidence = match (tagged, frames) {
        (_, 32..) | (true, 4..) => Confidence::Medium,
        (_, 8..) => Confidence::Low,
        (true, 1..) => Confidence::Low,
        _ => return Ok(None),
    };
    if r.array(pos)? == Some(*b"TAG") && pos + 128 <= r.len() {
        pos += 128; // ID3v1
    }
    // MP3 has no end marker. Systems zero the rest of a file's last sector, so
    // anything else there suggests the file continues in another place.
    let mut rest = vec![0; (pos.next_multiple_of(SECTOR) - pos) as usize];
    r.read(pos, &mut rest)?;
    let ends_here = rest.iter().all(|b| *b == 0);
    let confidence = if confidence == Confidence::Medium && ends_here {
        Confidence::High
    } else {
        confidence
    };
    Ok(Some(Carved {
        size: pos,
        extension: "mp3",
        confidence,
    }))
}

/// The bits that stay the same through a file, and the frame length, for an
/// MPEG audio layer III header.
fn frame([a, b, c, _]: [u8; 4]) -> Option<([u8; 2], u64)> {
    const V1: [u64; 14] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const V2: [u64; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    if a != 0xff || b & 0xe0 != 0xe0 || b & 0x06 != 0x02 {
        return None;
    }
    let (rates, divisor, samples) = match b >> 3 & 3 {
        3 => (&V1, 1, 144),
        2 => (&V2, 2, 72),
        0 => (&V2, 4, 72),
        _ => return None,
    };
    let bitrate = rates.get(usize::from(c >> 4).checked_sub(1)?)? * 1000;
    let sample_rate = [44100, 48000, 32000].get(usize::from(c >> 2 & 3))? / divisor;
    let padding = u64::from(c >> 1 & 1);
    Some(([b, c & 0x0c], samples * bitrate / sample_rate + padding))
}
