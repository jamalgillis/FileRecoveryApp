use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    BlockSource, Control, Error, FileSource, FoundFile, Progress, Result,
    ensure_destination_allowed, source::read_tolerant,
};

const CHUNK: usize = 1 << 20;

#[derive(Debug)]
pub struct RecoveredFile {
    pub path: PathBuf,
    /// Bytes that could not be read and were replaced with zeros.
    pub unreadable: u64,
}

#[derive(Debug, Default)]
pub struct RecoverReport {
    pub files: Vec<RecoveredFile>,
    pub bytes: u64,
}

/// Copies each found file into `folder`, which must be on another volume than
/// the source. Existing files are never overwritten.
pub fn recover(
    source: &FileSource,
    found: &[FoundFile],
    folder: &Path,
    control: &mut Control,
) -> Result<RecoverReport> {
    ensure_destination_allowed(source, folder)?;
    fs::create_dir_all(folder).map_err(Error::io(format!("cannot create {}", folder.display())))?;

    let total = found.iter().map(|f| f.size).fold(0, u64::saturating_add);
    let mut report = RecoverReport::default();
    for file in found {
        let path = folder.join(file.file_name());
        let context = || format!("cannot write {}", path.display());
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(Error::io(context()))?;
        let mut base = report.bytes;
        let copied = copy_range(
            source,
            file,
            &mut out,
            &context(),
            &mut |n| {
                base += n;
                (control.on_progress)(Progress { done: base, total });
            },
            &control.cancel,
        );
        match copied {
            Ok(unreadable) => report.files.push(RecoveredFile { path, unreadable }),
            Err(e) => {
                // Do not leave a truncated file that looks recovered.
                let _ = fs::remove_file(&path);
                return Err(e);
            }
        }
        report.bytes = base;
    }
    Ok(report)
}

fn copy_range(
    source: &dyn BlockSource,
    file: &FoundFile,
    out: &mut dyn Write,
    context: &str,
    copied: &mut dyn FnMut(u64),
    cancel: &crate::CancelToken,
) -> Result<u64> {
    let end = file
        .offset
        .checked_add(file.size)
        .filter(|end| *end <= source.len())
        .ok_or_else(|| {
            Error::io(format!("{} does not fit in the source", file.file_name()))(
                std::io::ErrorKind::InvalidInput.into(),
            )
        })?;
    let mut bad = Vec::new();
    let mut buf = vec![0; CHUNK];
    let mut pos = file.offset;
    while pos < end {
        let n = (end - pos).min(CHUNK as u64) as usize;
        read_tolerant(source, &mut buf[..n], pos, cancel, &mut bad)?;
        out.write_all(&buf[..n]).map_err(Error::io(context))?;
        pos += n as u64;
        copied(n as u64);
    }
    Ok(bad.iter().map(|b| b.len).sum())
}
