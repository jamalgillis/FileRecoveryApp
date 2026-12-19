use std::{
    ffi::CString,
    fs::{self, File, FileTimes, OpenOptions},
    io::{self, Write},
    os::{darwin::fs::FileTimesExt, unix::ffi::OsStrExt, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    BlockSource, CancelToken, Control, Error, FileSource, FoundFile, Progress, Result,
    ensure_destination_allowed, found::Contents, source::read_tolerant,
};

const CHUNK: usize = 1 << 20;

#[derive(Debug)]
pub struct RecoveredFile {
    pub path: PathBuf,
    /// Bytes that could not be read and were replaced with zeros.
    pub unreadable: u64,
}

#[derive(Debug)]
pub struct FailedFile {
    pub name: String,
    pub error: Error,
}

#[derive(Debug, Default)]
pub struct RecoverReport {
    pub files: Vec<RecoveredFile>,
    pub bytes: u64,
    /// Files that could not be saved, although the ones after them were tried.
    pub failed: Vec<FailedFile>,
    /// Why the remaining files were not tried, such as a full disk.
    pub stopped: Option<Error>,
}

/// Copies each found file into `folder`, which must be on another volume than
/// the source. Files whose path is known go into matching subfolders and get
/// their dates back. Existing files are never overwritten: a number is added to
/// the name instead.
///
/// Fails only if nothing was tried. Otherwise the report says what was saved,
/// even after cancellation.
pub fn recover(
    source: &FileSource,
    found: &[FoundFile],
    folder: &Path,
    control: &mut Control,
) -> Result<RecoverReport> {
    if !source.is_connected() {
        let reason = io::Error::other("it was unplugged; scan it again");
        let context = format!("cannot read {}", source.path().display());
        return Err(Error::io(context)(reason));
    }
    ensure_destination_allowed(source, folder)?;
    fs::create_dir_all(folder).map_err(Error::io(format!("cannot create {}", folder.display())))?;

    let total = found.iter().map(|f| f.size).fold(0, u64::saturating_add);
    let mut report = RecoverReport::default();
    let mut before = 0u64;
    for file in found {
        let mut done = before;
        let result = save(
            source,
            file,
            folder,
            &mut |n| {
                done += n;
                (control.on_progress)(Progress { done, total });
            },
            &control.cancel,
        );
        before = before.saturating_add(file.size);
        match result {
            Ok(saved) => {
                report.files.push(saved);
                report.bytes += file.size;
            }
            Err(error) if concerns_one_file(&error) => report.failed.push(FailedFile {
                name: file.file_name(),
                error,
            }),
            Err(error) => {
                report.stopped = Some(error);
                break;
            }
        }
    }
    Ok(report)
}

/// Whether other files can still be saved after this error.
fn concerns_one_file(error: &Error) -> bool {
    matches!(error, Error::Io { source, .. } if is_rejected_name(source)
        || source.kind() == io::ErrorKind::FileTooLarge)
}

/// Damaged records hold names that some filesystems do not accept.
fn is_rejected_name(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EILSEQ | libc::EINVAL | libc::ENAMETOOLONG)
    ) || error.kind() == io::ErrorKind::InvalidInput
}

fn save(
    source: &FileSource,
    file: &FoundFile,
    folder: &Path,
    copied: &mut dyn FnMut(u64),
    cancel: &CancelToken,
) -> Result<RecoveredFile> {
    cancel.check()?;
    let contents = Contents::new(source, file).ok_or_else(|| {
        Error::io(format!("{} does not fit in the source", file.file_name()))(
            io::ErrorKind::InvalidInput.into(),
        )
    })?;
    // Under a name of its own until it is whole, in case we are interrupted. If
    // its folders or name are not accepted, go without them.
    let mut name = file.file_name();
    let plain = name.replace(|c: char| !c.is_ascii(), "_");
    let mut created = create_in_place(source, file, folder);
    for simpler in [name.clone(), plain] {
        if matches!(&created, Err(Error::Io { source, .. }) if is_rejected_name(source)) {
            created = create_file(folder, &partial_name(&simpler))
                .map(|(partial, out)| (folder.to_owned(), partial, out));
            name = simpler;
        }
    }
    let (parent, partial, mut out) = created?;
    let saved = copy_contents(&contents, &partial, &mut out, copied, cancel).and_then(|bad| {
        // Dates are a bonus; some filesystems refuse odd ones.
        let _ = out.set_times(times(file));
        let path = rename(&partial, &parent, &name)?;
        Ok(RecoveredFile {
            path,
            unreadable: bad,
        })
    });
    if saved.is_err() {
        let _ = fs::remove_file(&partial);
    }
    saved
}

/// Creates the folders `file` was in, and an unfinished file in the last one.
fn create_in_place(
    source: &FileSource,
    file: &FoundFile,
    folder: &Path,
) -> Result<(PathBuf, PathBuf, File)> {
    let mut parent = folder.to_owned();
    let path = file.path.as_deref().unwrap_or_default();
    let (folders, _) = path.rsplit_once('/').unwrap_or_default();
    for name in folders.split('/').filter(|n| !n.is_empty()) {
        parent = subfolder(source, &parent, name)?;
    }
    let (partial, out) = create_file(&parent, &partial_name(&file.file_name()))?;
    Ok((parent, partial, out))
}

fn partial_name(name: &str) -> String {
    format!("{name}.partial")
}

/// Gives a finished file its name, or a numbered one if that is taken.
fn rename(partial: &Path, parent: &Path, name: &str) -> Result<PathBuf> {
    let c_path = |p: &Path| CString::new(p.as_os_str().as_bytes()).expect("paths have no NUL");
    let from = c_path(partial);
    for path in candidates(parent, name) {
        let to = c_path(&path);
        // SAFETY: both are valid C strings.
        let renamed =
            unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0;
        let error = io::Error::last_os_error();
        let result = if renamed {
            Ok(())
        } else if error.raw_os_error() == Some(libc::ENOTSUP) {
            // Not all filesystems can check and rename in one step.
            match path.symlink_metadata() {
                Ok(_) => continue,
                Err(_) => fs::rename(partial, &path),
            }
        } else {
            Err(error)
        };
        match result {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io(format!("cannot write {}", path.display()))(e)),
        }
    }
    unreachable!("candidates never end")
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

/// Returns how many bytes could not be read.
fn copy_contents(
    contents: &Contents,
    path: &Path,
    out: &mut File,
    copied: &mut dyn FnMut(u64),
    cancel: &CancelToken,
) -> Result<u64> {
    let mut bad = Vec::new();
    let mut buf = vec![0; CHUNK];
    let mut pos = 0;
    while pos < contents.len() {
        let n = (contents.len() - pos).min(CHUNK as u64) as usize;
        read_tolerant(contents, &mut buf[..n], pos, cancel, &mut bad)?;
        out.write_all(&buf[..n])
            .map_err(Error::io(format!("cannot write {}", path.display())))?;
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
