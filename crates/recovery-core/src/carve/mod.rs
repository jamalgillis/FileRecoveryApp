//! Signature carving: finds files by their content, ignoring the filesystem.
//!
//! Carving cannot tell deleted files from live ones, and it assumes a file's
//! bytes are contiguous. Files are looked for at sector boundaries, which is
//! where filesystems put them.

mod gif;
mod jpeg;
mod mp3;
mod mp4;
mod pdf;
mod png;
mod reader;
mod zip;

use serde::{Deserialize, Serialize};

use crate::{BadRange, BlockSource, Control, Progress, Result};
pub use reader::Reader;

/// How sure we are that a result is one whole, undamaged file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    /// The start was recognised, but the data is damaged or the end is a guess.
    Low,
    /// The structure mostly checks out.
    Medium,
    /// The structure was followed from start to end.
    High,
}

/// What a carver made of the data at a signature match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Carved {
    pub size: u64,
    pub extension: &'static str,
    pub confidence: Confidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundFile {
    pub offset: u64,
    pub size: u64,
    pub extension: String,
    pub confidence: Confidence,
}

impl FoundFile {
    /// Carved files have no name of their own, so use the offset.
    pub fn file_name(&self) -> String {
        // The list may come from a file, so keep path separators out.
        let extension: String = self
            .extension
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        format!("{:012x}.{extension}", self.offset)
    }
}

/// A file format to look for. Add one to the list passed to [`scan`] to support
/// another format.
pub struct Signature {
    pub name: &'static str,
    /// Any of these byte strings marks a possible start, at the given distance
    /// from the beginning of the file. Must fit in the first 16 bytes.
    pub magics: &'static [(usize, &'static [u8])],
    /// Upper limit on the file size.
    pub max_size: u64,
    /// Validates the candidate and finds its end. `None` means a false match.
    pub carve: fn(&mut Reader) -> Result<Option<Carved>>,
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

pub fn default_signatures() -> Vec<Signature> {
    vec![
        Signature {
            name: "jpeg",
            magics: &[(0, b"\xff\xd8\xff")],
            max_size: 256 * MIB,
            carve: jpeg::carve,
        },
        Signature {
            name: "png",
            magics: &[(0, b"\x89PNG\r\n\x1a\n")],
            max_size: GIB,
            carve: png::carve,
        },
        Signature {
            name: "gif",
            magics: &[(0, b"GIF87a"), (0, b"GIF89a")],
            max_size: 256 * MIB,
            carve: gif::carve,
        },
        Signature {
            name: "pdf",
            magics: &[(0, b"%PDF-")],
            max_size: GIB,
            carve: pdf::carve,
        },
        Signature {
            name: "zip",
            magics: &[(0, b"PK\x03\x04")],
            max_size: 64 * GIB,
            carve: zip::carve,
        },
        Signature {
            name: "mp4",
            // Old QuickTime files have no `ftyp` box.
            magics: &[(4, b"ftyp"), (4, b"moov"), (4, b"mdat"), (4, b"wide")],
            max_size: 1024 * GIB,
            carve: mp4::carve,
        },
        Signature {
            name: "mp3",
            magics: &[
                (0, b"ID3"),
                (0, b"\xff\xfb"),
                (0, b"\xff\xfa"),
                (0, b"\xff\xf3"),
                (0, b"\xff\xf2"),
                (0, b"\xff\xe3"),
                (0, b"\xff\xe2"),
            ],
            max_size: GIB,
            carve: mp3::carve,
        },
    ]
}

#[derive(Debug, Default)]
pub struct ScanReport {
    pub files: Vec<FoundFile>,
    /// Unreadable spans, scanned as if they were zeros.
    pub bad: Vec<BadRange>,
}

const SECTOR: u64 = 512;
const PROGRESS_STEP: u64 = 4 * MIB;

/// Looks for every signature in `source`, calling `on_found` as files turn up.
pub fn scan(
    source: &dyn BlockSource,
    signatures: &[Signature],
    on_found: &mut dyn FnMut(&FoundFile),
    control: &mut Control,
) -> Result<ScanReport> {
    let total = source.len();
    let mut reader = Reader::new(source, control.cancel.clone());
    let mut files = Vec::new();
    let mut pos = 0;
    let mut next_progress = 0;
    while pos < total {
        if pos >= next_progress {
            (control.on_progress)(Progress { done: pos, total });
            next_progress = pos + PROGRESS_STEP;
        }
        let mut next = pos + SECTOR;
        reader.set_window(pos, total);
        let mut head = [0; 16];
        reader.read(0, &mut head)?;
        for signature in signatures {
            if !signature
                .magics
                .iter()
                .any(|(at, magic)| head[*at..].starts_with(magic))
            {
                continue;
            }
            reader.set_window(pos, total.min(pos.saturating_add(signature.max_size)));
            let Some(carved) = (signature.carve)(&mut reader)? else {
                continue;
            };
            let file = FoundFile {
                offset: pos,
                size: carved.size,
                extension: carved.extension.to_owned(),
                confidence: if reader.has_bad_bytes(pos, carved.size) {
                    Confidence::Low
                } else {
                    carved.confidence
                },
            };
            on_found(&file);
            // Whatever is inside a complete file belongs to it. A damaged one
            // may have run into other files, so keep looking there.
            if file.confidence == Confidence::High {
                next = (pos + file.size).next_multiple_of(SECTOR);
            }
            files.push(file);
            break;
        }
        pos = next;
    }
    (control.on_progress)(Progress { done: total, total });
    Ok(ScanReport {
        files,
        bad: reader.into_bad_ranges(),
    })
}

#[cfg(test)]
mod tests;
