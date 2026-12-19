//! A full scan: what the filesystem remembers, then signature carving.

use std::collections::HashMap;

use crate::{
    BadRange, BlockSource, Confidence, Control, FoundFile, Progress, Result, Signature,
    carve::{self, Reader},
    found::Contents,
    fs,
};

#[derive(Debug, Default)]
pub struct ScanReport {
    pub files: Vec<FoundFile>,
    /// Unreadable spans, scanned as if they were zeros.
    pub bad: Vec<BadRange>,
}

/// Finds files in `source`, calling `on_found` as they turn up. Deleted files
/// the filesystem still describes come first, with their names. Carved files
/// follow, leaving out those that start where a named one does and marking those
/// that still exist.
pub fn scan(
    source: &dyn BlockSource,
    signatures: &[Signature],
    on_found: &mut dyn FnMut(&FoundFile),
    control: &mut Control,
) -> Result<ScanReport> {
    let mut reader = Reader::new(source, control.cancel.clone());
    let mut files: Vec<FoundFile> = Vec::new();
    // The same data can have several old names, after a rename for example.
    let mut seen: HashMap<(u64, u64), usize> = HashMap::new();
    // Some filesystems need a pass over the whole source of their own.
    let mut passes = 1;
    let (deleted, used) = fs::deleted_files(
        &mut reader,
        &mut Control {
            cancel: control.cancel.clone(),
            on_progress: &mut |Progress { done, total }| {
                passes = 2;
                (control.on_progress)(Progress {
                    done,
                    total: total * 2,
                });
            },
        },
    )?;
    for mut file in deleted {
        file.confidence = check_contents(source, &file, signatures, control)?;
        match seen.get(&(file.offset, file.size)) {
            Some(&i) => {
                let rank = |f: &FoundFile| (f.confidence, !is_in_trash(f));
                if rank(&file) > rank(&files[i]) {
                    files[i] = file;
                }
            }
            None => {
                seen.insert((file.offset, file.size), files.len());
                files.push(file);
            }
        }
    }
    files.iter().for_each(&mut *on_found);
    let mut control = Control {
        cancel: control.cancel.clone(),
        on_progress: &mut |Progress { done, total }| {
            (control.on_progress)(Progress {
                done: total * (passes - 1) + done,
                total: total * passes,
            });
        },
    };
    carve::carve(
        &mut reader,
        signatures,
        &used,
        &mut files,
        on_found,
        &mut control,
    )?;
    Ok(ScanReport {
        files,
        bad: reader.into_bad_ranges(),
    })
}

fn is_in_trash(file: &FoundFile) -> bool {
    let path = file.path.as_deref().unwrap_or_default();
    path.split('/')
        .any(|p| p == ".Trashes" || p == ".Trash" || p.eq_ignore_ascii_case("$RECYCLE.BIN"))
}

/// Adjusts the filesystem's opinion of a file by looking at its data.
fn check_contents(
    source: &dyn BlockSource,
    file: &FoundFile,
    signatures: &[Signature],
    control: &Control,
) -> Result<Confidence> {
    if file.inline.is_some() {
        return Ok(file.confidence);
    }
    let Some(contents) = Contents::new(source, file) else {
        return Ok(Confidence::Low);
    };
    let mut reader = Reader::new(&contents, control.cancel.clone());
    // Erased by TRIM, or never written.
    if reader.bytes(0, 4096)?.iter().all(|b| *b == 0) {
        return Ok(Confidence::Low);
    }
    let mut head = [0; 16];
    reader.read(0, &mut head)?;
    for signature in signatures {
        if !carve::starts_like(signature, &head) {
            continue;
        }
        reader.set_window(0, file.size.min(signature.max_size));
        let Some(carved) = (signature.carve)(&mut reader)? else {
            continue;
        };
        let whole = carved.confidence == Confidence::High && carved.size == file.size;
        if !whole && !fits_name(carved.extension, &file.extension) {
            // Another file has taken its place.
            return Ok(Confidence::Low);
        }
        let damaged = carved.confidence == Confidence::Low || reader.has_bad_bytes(0, file.size);
        return Ok(if damaged {
            Confidence::Low
        } else if whole {
            Confidence::High
        } else {
            file.confidence
        });
    }
    // These always start with their signature, so this is something else.
    Ok(match file.extension.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "pdf" | "docx" | "xlsx" | "pptx" => Confidence::Low,
        _ => file.confidence,
    })
}

/// Whether a file with this content could have this extension.
fn fits_name(content: &str, extension: &str) -> bool {
    match content {
        "jpg" => matches!(extension, "jpg" | "jpeg" | "jpe" | "jfif" | "mpo" | "thm"),
        "pdf" => matches!(extension, "pdf" | "ai"),
        "png" | "gif" | "mp3" => extension == content,
        // Many formats are built on ZIP and MP4, so only rule out others.
        _ => {
            let other = matches!(
                extension,
                "jpg" | "jpeg" | "png" | "gif" | "pdf" | "mp3" | "txt"
            );
            let zip = |e: &str| matches!(e, "zip" | "docx" | "xlsx" | "pptx");
            let video = |e: &str| matches!(e, "mp4" | "mov" | "m4a" | "m4v");
            !other && !(zip(content) && video(extension)) && !(video(content) && zip(extension))
        }
    }
}
