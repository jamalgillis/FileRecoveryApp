use super::{Carved, Confidence, GIB, MIB, Reader};
use crate::Result;

const ENTRY: &[u8; 4] = b"PK\x03\x04";
const DIRECTORY: &[u8; 4] = b"PK\x01\x02";
const END: &[u8; 4] = b"PK\x05\x06";
const END64: &[u8; 4] = b"PK\x06\x06";
const LOCATOR64: &[u8; 4] = b"PK\x06\x07";

/// Furthest the end record is looked for after the last entry.
const MAX_DIRECTORY: u64 = 256 * MIB;
/// Furthest the end of an entry that does not state its size is looked for.
const MAX_STREAMED: u64 = GIB;

/// Steps over the entries, then looks for an end record that points back at a
/// directory in the right place.
pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let mut pos = 0;
    let mut extension = "zip";
    let mut office = false;
    while let Some(entry) = r.array::<30>(pos)? {
        if !entry.starts_with(ENTRY) {
            break;
        }
        let Some((end, name)) = entry_end(r, pos, &entry)? else {
            break;
        };
        office |= name == b"[Content_Types].xml";
        for (folder, ext) in [("word/", "docx"), ("xl/", "xlsx"), ("ppt/", "pptx")] {
            if name.starts_with(folder.as_bytes()) {
                extension = ext;
            }
        }
        pos = end;
    }
    if pos == 0 {
        return Ok(None);
    }
    if !office {
        extension = "zip";
    }
    let clean = matches!(r.array(pos)?, Some(sig) if &sig == DIRECTORY);
    Ok(Some(match find_end(r, pos)? {
        Some(size) => Carved {
            size,
            extension,
            confidence: if clean {
                Confidence::High
            } else {
                Confidence::Medium
            },
        },
        // The directory is gone; repair tools can still use the entries.
        None => Carved {
            size: pos,
            extension,
            confidence: Confidence::Low,
        },
    }))
}

fn u16_at(b: &[u8], at: usize) -> u64 {
    u64::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn u32_at(b: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u32_at(b, at) | u32_at(b, at + 4) << 32
}

/// Where the entry at `pos` ends, and its name.
fn entry_end(r: &mut Reader, pos: u64, entry: &[u8; 30]) -> Result<Option<(u64, Vec<u8>)>> {
    const STREAMED: u64 = 1 << 3;
    let name_len = u16_at(entry, 26);
    let extra_len = u16_at(entry, 28);
    let mut name = vec![0; name_len as usize];
    let mut extra = vec![0; extra_len as usize];
    if name_len == 0
        || r.read(pos + 30, &mut name)? < name.len()
        || r.read(pos + 30 + name_len, &mut extra)? < extra.len()
    {
        return Ok(None);
    }
    let data = pos + 30 + name_len + extra_len;
    let mut size = u32_at(entry, 18);
    if size == u64::from(u32::MAX) {
        match zip64_size(&extra) {
            Some(n) => size = n,
            None => return Ok(None),
        }
    }
    let end = if u16_at(entry, 6) & STREAMED == 0 {
        data.checked_add(size)
    } else {
        streamed_end(r, data)?
    };
    Ok(end.filter(|end| *end <= r.len()).map(|end| (end, name)))
}

/// The compressed size, which follows the plain size in the zip64 extra field.
fn zip64_size(mut extra: &[u8]) -> Option<u64> {
    while extra.len() >= 4 {
        let body = extra.get(4..4 + u16_at(extra, 2) as usize)?;
        if u16_at(extra, 0) == 1 {
            return (body.len() >= 16).then(|| u64_at(body, 8));
        }
        extra = &extra[4 + body.len()..];
    }
    None
}

/// A streamed entry is followed by its sizes, then by the next record. That
/// point is recognised by the stated size matching the distance covered.
fn streamed_end(r: &mut Reader, data: u64) -> Result<Option<u64>> {
    let limit = data + MAX_STREAMED;
    let mut pos = data;
    while let Some(at) = r.find(b"PK", pos, limit)? {
        pos = at + 1;
        let Some(sig) = r.array::<4>(at)? else {
            break;
        };
        if &sig != ENTRY && &sig != DIRECTORY {
            continue;
        }
        // Sizes are 4 or (zip64) 8 bytes; the descriptor's own signature,
        // between the data and the checksum, is optional.
        for (sizes, wide) in [(8, false), (16, true)] {
            let Some(from) = at.checked_sub(sizes).filter(|from| *from >= data + 4) else {
                continue;
            };
            let Some(bytes) = r.array::<8>(from)? else {
                continue;
            };
            let size = if wide {
                u64_at(&bytes, 0)
            } else {
                u32_at(&bytes, 0)
            };
            let covered = from - 4 - data;
            if size == covered || size.checked_add(4) == Some(covered) {
                return Ok(Some(at));
            }
        }
    }
    Ok(None)
}

/// The archive's size, from the first end record that fits.
fn find_end(r: &mut Reader, from: u64) -> Result<Option<u64>> {
    let mut pos = from;
    while let Some(at) = r.find(END, pos, from + MAX_DIRECTORY)? {
        pos = at + 1;
        let Some(end) = r.array::<22>(at)? else {
            break;
        };
        let mut directory_len = u32_at(&end, 12);
        let mut directory = u32_at(&end, 16);
        let mut directory_end = at;
        if let Some(locator_at) = at.checked_sub(20)
            && let Some(locator) = r.array::<20>(locator_at)?
            && locator.starts_with(LOCATOR64)
        {
            let end64_at = u64_at(&locator, 8);
            let Some(end64) = r.array::<56>(end64_at)?.filter(|e| e.starts_with(END64)) else {
                continue;
            };
            directory_len = u64_at(&end64, 40);
            directory = u64_at(&end64, 48);
            directory_end = end64_at;
        }
        let size = at + 22 + u16_at(&end, 20);
        if directory.checked_add(directory_len) == Some(directory_end)
            && r.array(directory)?.as_ref() == Some(DIRECTORY)
            && size <= r.len()
        {
            return Ok(Some(size));
        }
    }
    Ok(None)
}
