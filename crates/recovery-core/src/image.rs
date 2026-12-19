use std::{fs::OpenOptions, io::Write, path::Path};

use crate::{
    BadRange, BlockSource, Control, Error, FileSource, Progress, Result,
    ensure_destination_allowed, source::read_tolerant,
};

const CHUNK: usize = 1 << 20;

#[derive(Debug)]
pub struct ImageReport {
    pub bytes: u64,
    /// Unreadable spans, written to the image as zeros.
    pub bad: Vec<BadRange>,
}

/// Copies `source` to a new file at `output`, which must be on another volume.
/// If this fails or is cancelled, the partial image is left in place.
pub fn create_image(
    source: &FileSource,
    output: &Path,
    control: &mut Control,
) -> Result<ImageReport> {
    ensure_destination_allowed(source, output)?;
    let context = || format!("cannot write {}", output.display());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(Error::io(context()))?;
    let report = copy(source, &mut file, &context(), control)?;
    file.sync_all().map_err(Error::io(context()))?;
    Ok(report)
}

fn copy(
    source: &dyn BlockSource,
    out: &mut dyn Write,
    context: &str,
    control: &mut Control,
) -> Result<ImageReport> {
    let total = source.len();
    let mut bad = Vec::new();
    let mut buf = vec![0; CHUNK];
    let mut done = 0;
    while done < total {
        let n = (total - done).min(CHUNK as u64) as usize;
        read_tolerant(source, &mut buf[..n], done, &control.cancel, &mut bad)?;
        out.write_all(&buf[..n]).map_err(Error::io(context))?;
        done += n as u64;
        (control.on_progress)(Progress { done, total });
    }
    Ok(ImageReport { bytes: done, bad })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancelToken, source::testing::MemSource};

    fn data() -> Vec<u8> {
        (0..CHUNK * 2 + 700).map(|i| (i % 251) as u8 + 1).collect()
    }

    fn run(source: &MemSource, out: &mut Vec<u8>) -> Result<ImageReport> {
        copy(
            source,
            out,
            "test",
            &mut Control {
                cancel: CancelToken::default(),
                on_progress: &mut |_| {},
            },
        )
    }

    #[test]
    fn bad_sectors_are_zeroed_and_logged_and_the_rest_is_kept() {
        let mut source = MemSource::new(data());
        let last = (CHUNK * 2 / 512 + 1) as u64; // the short sector at the end
        source.bad_sectors = vec![3, 4, 2048, last];
        let mut out = vec![];
        let report = run(&source, &mut out).unwrap();

        let mut expected = data();
        for s in [3usize, 4, 2048] {
            expected[s * 512..(s + 1) * 512].fill(0);
        }
        expected[last as usize * 512..].fill(0);
        assert!(out == expected);
        let bad = |offset, len| BadRange { offset, len };
        assert_eq!(
            report.bad,
            [
                bad(1536, 1024),
                bad(2048 * 512, 512),
                bad(last * 512, 700 - 512)
            ]
        );
    }

    #[test]
    fn an_unplugged_device_stops_the_copy() {
        let mut source = MemSource::new(data());
        source.bad_sectors = vec![3];
        source.errno = libc::ENXIO;
        assert!(matches!(run(&source, &mut vec![]), Err(Error::Io { .. })));
    }

    #[test]
    fn cancelling_from_the_progress_callback_stops_the_copy() {
        let cancel = CancelToken::default();
        let mut out = vec![];
        let result = copy(
            &MemSource::new(data()),
            &mut out,
            "test",
            &mut Control {
                cancel: cancel.clone(),
                on_progress: &mut |_| cancel.cancel(),
            },
        );
        assert!(matches!(result, Err(Error::Cancelled)));
        assert_eq!(out.len(), CHUNK);
    }
}
