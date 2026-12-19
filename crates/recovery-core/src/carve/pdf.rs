use super::{Carved, Confidence, Reader, SECTOR};
use crate::Result;

const EOF: &[u8] = b"%%EOF";

/// A PDF can hold several `%%EOF` markers, one per saved revision. Each follows
/// a `startxref` offset from the start of the file, which shows whether the
/// marker belongs to this file.
pub(super) fn carve(r: &mut Reader) -> Result<Option<Carved>> {
    let Some([b'0'..=b'9', b'.', b'0'..=b'9']) = r.array(5)? else {
        return Ok(None);
    };
    let found = |size, confidence| {
        Some(Carved {
            size,
            extension: "pdf",
            confidence,
        })
    };
    let mut revision = None;
    let mut guess = None;
    let mut pos = 1;
    while let Some(at) = r.find(EOF, pos, u64::MAX)? {
        // A damaged file must not swallow the next one.
        if another_pdf_starts(r, pos, at)? {
            break;
        }
        pos = at + EOF.len() as u64;
        let (end, continues) = after_marker(r, pos)?;
        match (has_valid_xref(r, at)?, continues) {
            (true, false) => return Ok(found(end, Confidence::High)),
            (true, true) => revision = found(end, Confidence::Medium),
            (false, false) => guess = guess.or(found(end, Confidence::Low)),
            (false, true) => {}
        }
    }
    Ok(revision.or(guess))
}

fn another_pdf_starts(r: &mut Reader, from: u64, to: u64) -> Result<bool> {
    let mut pos = from;
    while let Some(at) = r.find(b"%PDF-", pos, to)? {
        if at.is_multiple_of(SECTOR) {
            return Ok(true);
        }
        pos = at + 1;
    }
    Ok(false)
}

/// The end of the file if it stops at this marker, and whether another object
/// follows instead (a linearized file or a later revision).
fn after_marker(r: &mut Reader, pos: u64) -> Result<(u64, bool)> {
    let mut tail = [0; 16];
    let n = r.read(pos, &mut tail)?;
    let tail = &tail[..n];
    let newline = match tail {
        [b'\r', b'\n', ..] => 2,
        [b'\r' | b'\n', ..] => 1,
        _ => 0,
    };
    let next = tail.iter().find(|b| !b.is_ascii_whitespace());
    let continues = next.is_some_and(u8::is_ascii_digit);
    Ok((pos + newline, continues))
}

fn has_valid_xref(r: &mut Reader, eof: u64) -> Result<bool> {
    let mut before = [0; 64];
    let from = eof.saturating_sub(64);
    let n = r.read(from, &mut before[..(eof - from) as usize])?;
    let Some(i) = memchr::memmem::rfind(&before[..n], b"startxref") else {
        return Ok(false);
    };
    let Some(offset) = std::str::from_utf8(&before[i + 9..n])
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|offset| *offset < eof)
    else {
        return Ok(false);
    };
    // Either a classic table or a cross-reference stream ("12 0 obj").
    let mut target = [0; 32];
    let n = r.read(offset, &mut target)?;
    let target = target[..n].trim_ascii_start();
    Ok(target.starts_with(b"xref")
        || (target.first().is_some_and(u8::is_ascii_digit)
            && memchr::memmem::find(target, b" obj").is_some()))
}
