use std::io;

use serde::{Deserialize, Serialize};

use crate::{BlockSource, CancelToken, Confidence, Error, Result, source::read_tolerant};

/// One piece of a file's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extent {
    /// Where it is in the source. `None` is a hole that reads as zeros.
    pub offset: Option<u64>,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoundFile {
    /// Where the file starts in the source.
    pub offset: u64,
    pub size: u64,
    /// Lowercase; empty if the name has none.
    pub extension: String,
    pub confidence: Confidence,
    /// Folders and name, separated by `/`, if the filesystem still had them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Seconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    /// The pieces in order. Empty means one piece at `offset`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extents: Vec<Extent>,
    /// The contents, for small files kept inside filesystem metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<Vec<u8>>,
    /// Whether its place on the disk is in use, so it was most likely never
    /// deleted. Only known for files found by content.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub existing: bool,
}

impl FoundFile {
    /// A file in one piece, known only by its content.
    pub(crate) fn unnamed(offset: u64, size: u64, extension: &str, confidence: Confidence) -> Self {
        Self {
            offset,
            size,
            extension: extension.to_owned(),
            confidence,
            path: None,
            created: None,
            modified: None,
            extents: vec![],
            inline: None,
            existing: false,
        }
    }

    /// The file's own name, or one made from the offset.
    pub fn file_name(&self) -> String {
        let name = self.path.as_deref().and_then(|p| p.rsplit('/').next());
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            return name.to_owned();
        }
        // The list may come from a file, so keep path separators out.
        let extension: String = self
            .extension
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        format!("{:012x}.{extension}", self.offset)
    }

    /// Whether the data is one unbroken piece of the source.
    pub(crate) fn is_contiguous(&self) -> bool {
        self.inline.is_none()
            && match self.extents[..] {
                [] => true,
                [only] => only.offset.is_some(),
                _ => false,
            }
    }
}

/// The first bytes of a file, at most `limit`, for a preview. Gives up if much
/// of it cannot be read, rather than wear out a failing drive.
pub fn read_start(
    source: &dyn BlockSource,
    file: &FoundFile,
    limit: u64,
    cancel: &CancelToken,
) -> Result<Vec<u8>> {
    const CHUNK: usize = 64 << 10;
    let failed =
        |kind: io::ErrorKind| Error::io(format!("cannot read {}", file.file_name()))(kind.into());
    let contents =
        Contents::new(source, file).ok_or_else(|| failed(io::ErrorKind::InvalidInput))?;
    let mut data = vec![0; file.size.min(limit) as usize];
    let mut bad = Vec::new();
    for (i, part) in data.chunks_mut(CHUNK).enumerate() {
        read_tolerant(&contents, part, (i * CHUNK) as u64, cancel, &mut bad)?;
        if bad.iter().map(|b| b.len).sum::<u64>() >= CHUNK as u64 {
            return Err(failed(io::ErrorKind::InvalidData));
        }
    }
    Ok(data)
}

/// A file's contents as a source of their own, read through its extents.
pub(crate) struct Contents<'a> {
    source: &'a dyn BlockSource,
    file: &'a FoundFile,
    extents: Vec<Extent>,
}

impl<'a> Contents<'a> {
    /// `None` if the file does not fit in the source.
    pub fn new(source: &'a dyn BlockSource, file: &'a FoundFile) -> Option<Self> {
        let mut extents = file.extents.clone();
        if let Some(data) = &file.inline {
            extents.clear();
            if data.len() as u64 != file.size {
                return None;
            }
        } else {
            if extents.is_empty() {
                extents.push(Extent {
                    offset: Some(file.offset),
                    len: file.size,
                });
            }
            let mut covered = 0u64;
            for extent in &extents {
                covered = covered.checked_add(extent.len)?;
                if let Some(offset) = extent.offset
                    && offset.checked_add(extent.len)? > source.len()
                {
                    return None;
                }
            }
            if covered != file.size {
                return None;
            }
        }
        Some(Self {
            source,
            file,
            extents,
        })
    }

    /// The piece holding `pos`: its offset in the source, and the bytes left.
    fn locate(&self, mut pos: u64) -> Option<(Option<u64>, u64)> {
        for extent in &self.extents {
            if pos < extent.len {
                return Some((extent.offset.map(|o| o + pos), extent.len - pos));
            }
            pos -= extent.len;
        }
        None
    }
}

impl BlockSource for Contents<'_> {
    fn len(&self) -> u64 {
        self.file.size
    }

    fn sector_size(&self) -> u32 {
        self.source.sector_size()
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        if let Some(data) = &self.file.inline {
            buf.copy_from_slice(&data[offset as usize..offset as usize + buf.len()]);
            return Ok(());
        }
        let mut done = 0;
        while done < buf.len() {
            let (at, left) = self
                .locate(offset + done as u64)
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            let n = left.min((buf.len() - done) as u64) as usize;
            let part = &mut buf[done..done + n];
            match at {
                Some(at) => self.source.read_exact_at(part, at)?,
                None => part.fill(0),
            }
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::testing::MemSource;

    #[test]
    fn a_preview_survives_a_bad_sector_but_not_a_bad_area() {
        let mut source = MemSource::new(vec![7; 1 << 20]);
        let file = FoundFile::unnamed(0, 1 << 20, "jpg", Confidence::High);
        let read = |source: &MemSource| read_start(source, &file, 1 << 20, &CancelToken::default());
        source.bad_sectors = vec![3];
        let data = read(&source).unwrap();
        assert_eq!((data[3 * 512], data[4 * 512]), (0, 7));
        source.bad_sectors = (0..2048).collect();
        assert!(read(&source).is_err());
    }
}
