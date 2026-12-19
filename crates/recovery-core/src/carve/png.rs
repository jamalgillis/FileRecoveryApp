use super::{Carved, Confidence, Reader};
use crate::Result;

pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let mut pos = 8;
    let mut has_data = false;
    let whole = loop {
        let Some([a, b, c, d, kind @ ..]) = r.array::<8>(pos)? else {
            break false;
        };
        let len = u64::from(u32::from_be_bytes([a, b, c, d]));
        if pos == 8 && (&kind != b"IHDR" || len != 13) {
            return Ok(None);
        }
        let end = pos + 8 + len;
        if end + 4 > r.len() || !kind.iter().all(u8::is_ascii_alphabetic) {
            break false;
        }
        let mut crc = crc32fast::Hasher::new();
        let mut at = pos + 4;
        while at < end {
            let chunk = r.chunk(at)?;
            let n = chunk.len().min((end - at) as usize);
            crc.update(&chunk[..n]);
            at += n as u64;
        }
        has_data |= &kind == b"IDAT";
        // Keep a chunk that fails its checksum: viewers may show part of it.
        pos = end + 4;
        if r.array(end)? != Some(crc.finalize().to_be_bytes()) {
            break false;
        }
        if &kind == b"IEND" {
            break true;
        }
    };
    Ok(has_data.then_some(Carved {
        size: pos,
        extension: "png",
        confidence: if whole {
            Confidence::High
        } else {
            Confidence::Low
        },
    }))
}
