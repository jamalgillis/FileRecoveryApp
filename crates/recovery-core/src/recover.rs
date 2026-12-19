use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, Write},
    os::{darwin::fs::FileTimesExt, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    BlockSource, Control, Error, FileSource, FoundFile, Progress, Result,
    ensure_destination_allowed, found::Contents, source::read_tolerant,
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
/// the source. Files whose path is known go into matching subfolders and get
/// their dates back. Existing files are never overwritten: a number is added to
/// the name instead.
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
        let mut parent = folder.to_owned();
        let path = file.path.as_deref().unwrap_or_default();
        let (folders, _) = path.rsplit_once('/').unwrap_or_default();
        for name in folders.split('/').filter(|n| !n.is_empty()) {
            parent = subfolder(source, &parent, name)?;
        }
        let (path, mut out) = create_file(&parent, &file.file_name())?;
        let context = format!("cannot write {}", path.display());
        let mut base = report.bytes;
        let copied = copy_contents(
            source,
            file,
            &mut out,
            &context,
            &mut |n| {
                base += n;
                (control.on_progress)(Progress { done: base, total });
            },
            &control.cancel,
        );
        match copied {
            Ok(unreadable) => {
                // Dates are a bonus; some filesystems refuse odd ones.
                let _ = out.set_times(times(file));
                report.files.push(RecoveredFile { path, unreadable });
            }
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

/// A folder called `name` in `parent`, created if needed. A link there must not
/// lead back to the source.
fn subfolder(source: &FileSource, parent: &Path, name: &str) -> Result<PathBuf> {
    for path in candidates(parent, name) {
        let context = || format!("cannot create {}", path.display());
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io(context())(e)),
        }
        if path.is_dir() {
            let volume = |p: &Path| p.metadata().map(|m| m.dev()).map_err(Error::io(context()));
            if volume(&path)? != volume(parent)? {
                ensure_destination_allowed(source, &path)?;
            }
            return Ok(path);
        }
        // Something else has the name.
    }
    unreachable!("candidates never end")
}

fn create_file(parent: &Path, name: &str) -> Result<(PathBuf, File)> {
    for path in candidates(parent, name) {
        let mut options = OpenOptions::new();
        match options.write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io(format!("cannot write {}", path.display()))(e)),
        }
    }
    unreachable!("candidates never end")
}

/// Paths to try for `name`: as it is, then numbered. The name may come from a
/// damaged disk or an edited list, so it is made safe first.
fn candidates(parent: &Path, name: &str) -> impl Iterator<Item = PathBuf> {
    const MAX_STEM: usize = 200;
    const MAX_EXTENSION: usize = 30;
    let name = name.replace(['/', '\0'], "_");
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 && name.len() - dot <= MAX_EXTENSION => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let stem = match stem {
        "" | "." | ".." => "_",
        _ => &stem[..stem.floor_char_boundary(MAX_STEM)],
    };
    let (stem, extension) = (stem.to_owned(), extension.to_owned());
    let parent = parent.to_owned();
    (1u64..).map(move |n| {
        parent.join(match n {
            1 => format!("{stem}{extension}"),
            _ => format!("{stem} {n}{extension}"),
        })
    })
}

fn times(file: &FoundFile) -> FileTimes {
    let time = |seconds: i64| {
        let distance = Duration::from_secs(seconds.unsigned_abs());
        if seconds < 0 {
            SystemTime::UNIX_EPOCH.checked_sub(distance)
        } else {
            SystemTime::UNIX_EPOCH.checked_add(distance)
        }
    };
    let mut times = FileTimes::new();
    if let Some(modified) = file.modified.and_then(time) {
        times = times.set_modified(modified);
    }
    if let Some(created) = file.created.and_then(time) {
        times = times.set_created(created);
    }
    times
}

fn copy_contents(
    source: &dyn BlockSource,
    file: &FoundFile,
    out: &mut dyn Write,
    context: &str,
    copied: &mut dyn FnMut(u64),
    cancel: &crate::CancelToken,
) -> Result<u64> {
    let contents = Contents::new(source, file).ok_or_else(|| {
        Error::io(format!("{} does not fit in the source", file.file_name()))(
            io::ErrorKind::InvalidInput.into(),
        )
    })?;
    let mut bad = Vec::new();
    let mut buf = vec![0; CHUNK];
    let mut pos = 0;
    while pos < file.size {
        let n = (file.size - pos).min(CHUNK as u64) as usize;
        read_tolerant(&contents, &mut buf[..n], pos, cancel, &mut bad)?;
        out.write_all(&buf[..n]).map_err(Error::io(context))?;
        pos += n as u64;
        copied(n as u64);
    }
    Ok(bad.iter().map(|b| b.len).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_a_disk_cannot_leave_the_folder() {
        let first = |name: &str| candidates(Path::new("/out"), name).next().unwrap();
        assert_eq!(first(".."), Path::new("/out/_."));
        assert_eq!(first("."), Path::new("/out/_"));
        assert_eq!(first(""), Path::new("/out/_"));
        assert_eq!(first("../../a.jpg"), Path::new("/out/.._.._a.jpg"));
        let long = first(&"é".repeat(255));
        assert!(long.file_name().unwrap().len() <= 255);
        let second = candidates(Path::new("/out"), "a.tar.gz").nth(1);
        assert_eq!(second.unwrap(), Path::new("/out/a.tar 2.gz"));
    }
}
