//! Deleted files that a filesystem's own records still describe.
//!
//! Everything read here may be damaged or hostile, so parsers treat missing
//! bytes as zeros, bound every loop, and skip what makes no sense. They only
//! fail on device errors and cancellation.

mod apfs;
mod exfat;
mod fat32;
mod hfs;
mod ntfs;

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::{Confidence, Control, Extent, FoundFile, Result, carve::Reader};

/// Deleted files from every volume in the source, and where those volumes keep
/// the files that still exist. Leaves the reader's window changed.
pub(crate) fn deleted_files(
    reader: &mut Reader,
    control: &mut Control,
) -> Result<(Vec<FoundFile>, Vec<UsedSpace>)> {
    let mut files = Vec::new();
    let mut used = Vec::new();
    for (start, end) in volumes(reader)? {
        reader.set_window(start, end);
        let head = reader.bytes(0, 4096)?;
        let mut volume = Volume {
            reader,
            start,
            used: None,
        };
        files.extend(if head.get(3..11) == Some(b"NTFS    ") {
            ntfs::deleted_files(&mut volume, &head)?
        } else if head.get(3..11) == Some(b"EXFAT   ") {
            exfat::deleted_files(&mut volume, &head)?
        } else if head.get(32..36) == Some(b"NXSB") {
            apfs::deleted_files(&mut volume, &head, control)?
        } else if matches!(head.get(1024..1026), Some(b"H+" | b"HX")) {
            hfs::deleted_files(&mut volume, &head[1024..])?
        } else {
            fat32::deleted_files(&mut volume, &head)?
        });
        if let Some(map) = volume.used {
            used.push(UsedSpace { start, end, map });
        }
    }
    Ok((files, used))
}

/// Which parts of a volume belong to something that still exists.
pub(crate) struct UsedSpace {
    start: u64,
    end: u64,
    map: UsedMap,
}

/// Positions are relative to the volume.
enum UsedMap {
    /// One bit for each `unit` bytes from `first` on.
    Bits {
        pieces: Vec<Piece>,
        first: u64,
        unit: u64,
        msb_first: bool,
    },
    Fat(Clusters),
    /// End of each used piece, by start.
    Pieces(BTreeMap<u64, u64>),
}

impl UsedSpace {
    /// Whether the byte at `offset` in the source is in use. Leaves the
    /// reader's window changed.
    pub fn contains(&self, reader: &mut Reader, offset: u64) -> Result<bool> {
        if !(self.start..self.end).contains(&offset) {
            return Ok(false);
        }
        reader.set_window(self.start, self.end);
        let mut volume = Volume {
            reader,
            start: self.start,
            used: None,
        };
        let pos = offset - self.start;
        match &self.map {
            UsedMap::Bits {
                pieces,
                first,
                unit,
                msb_first,
            } => match pos.checked_sub(*first) {
                Some(pos) => volume.bit(pieces, pos / unit, *msb_first),
                None => Ok(false),
            },
            UsedMap::Fat(clusters) => match pos.checked_sub(clusters.heap) {
                Some(pos) => fat32::in_use(clusters, &mut volume, pos / clusters.size + 2),
                None => Ok(false),
            },
            UsedMap::Pieces(used) => {
                let before = used.range(..=pos).next_back();
                Ok(before.is_some_and(|(_, end)| pos < *end))
            }
        }
    }
}

/// The start and end of each partition, or the whole source if it has none.
fn volumes(reader: &mut Reader) -> Result<Vec<(u64, u64)>> {
    let total = reader.source_len();
    reader.set_window(0, total);
    let head = reader.bytes(0, 512)?;
    let mut found = Vec::new();
    let add = |found: &mut Vec<_>, start: u64, len: u64| {
        let end = start.saturating_add(len).min(total);
        if start > 0 && start < end && !found.contains(&(start, end)) {
            found.push((start, end));
        }
    };
    // An image does not say how large its disk's sectors were.
    for sector in [512, 4096] {
        let header = reader.bytes(sector, 92)?;
        if header.get(..8) != Some(b"EFI PART") {
            continue;
        }
        let (table, count, size) = (le64(&header, 72), le32(&header, 80), le32(&header, 84));
        for i in 0..u64::from(count.min(1024)) {
            let at = table
                .saturating_mul(sector)
                .saturating_add(i * u64::from(size));
            let entry = reader.bytes(at, 48)?;
            if entry.iter().take(16).any(|b| *b != 0) {
                let (first, last) = (le64(&entry, 32), le64(&entry, 40));
                let sectors = last.saturating_sub(first).saturating_add(1);
                let (start, len) = (first.saturating_mul(sector), sectors.saturating_mul(sector));
                add(&mut found, start, len);
            }
        }
    }
    // Most boot sectors end like a partition table.
    let is_volume = matches!(head.get(3..11), Some(b"NTFS    " | b"EXFAT   "))
        || fat32::layout(&head, total).is_some();
    if found.is_empty() && !is_volume && head.get(510..) == Some(&[0x55, 0xaa]) {
        // Sector sizes are unknown here too. What is at the wrong place will
        // not look like a volume.
        for sector in [512, 4096] {
            for (first, sectors) in mbr_partitions(reader, &head, sector)? {
                add(&mut found, first * sector, sectors * sector);
            }
        }
    }
    if found.is_empty() {
        found.push((0, total));
    }
    Ok(found)
}

/// First sector and length of each partition in a master boot record.
fn mbr_partitions(reader: &mut Reader, head: &[u8], sector: u64) -> Result<Vec<(u64, u64)>> {
    let mut found = Vec::new();
    for i in 0..4 {
        let entry = &head[446 + i * 16..462 + i * 16];
        let (kind, first) = (entry[4], u64::from(le32(entry, 8)));
        if !matches!(kind, 0x05 | 0x0f | 0x85) {
            if kind != 0 {
                found.push((first, le32(entry, 12).into()));
            }
            continue;
        }
        // An extended partition is a linked list of more tables.
        let mut table = first;
        for _ in 0..128 {
            let data = reader.bytes(table * sector, 512)?;
            if data.get(510..) != Some(&[0x55, 0xaa]) {
                break;
            }
            if data[450] != 0 {
                let start = table + u64::from(le32(&data, 454));
                found.push((start, le32(&data, 458).into()));
            }
            let next = u64::from(le32(&data, 470));
            if next == 0 {
                break;
            }
            table = first + next;
        }
    }
    Ok(found)
}

/// One volume. Positions are relative to its start.
struct Volume<'r, 'a> {
    reader: &'r mut Reader<'a>,
    start: u64,
    /// Set by the filesystem's parser, if it can tell.
    used: Option<UsedMap>,
}

impl Volume<'_, '_> {
    fn len(&self) -> u64 {
        self.reader.len()
    }

    fn bytes(&mut self, pos: u64, len: u64) -> Result<Vec<u8>> {
        self.reader.bytes(pos, len)
    }

    /// Reads `len` bytes of a metadata file laid out as `pieces`.
    fn bytes_in(&mut self, pieces: &[Piece], mut pos: u64, len: u64) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for piece in pieces {
            let left = len - out.len() as u64;
            if left == 0 {
                break;
            }
            if pos >= piece.len {
                pos -= piece.len;
                continue;
            }
            let n = left.min(piece.len - pos);
            match piece.pos {
                Some(at) => out.extend(self.bytes(at.saturating_add(pos), n)?),
                None => out.resize(out.len() + n as usize, 0),
            }
            pos = 0;
        }
        Ok(out)
    }

    /// Whether bit `index` is set in a bitmap laid out as `pieces`.
    fn bit(&mut self, pieces: &[Piece], mut index: u64, msb_first: bool) -> Result<bool> {
        for piece in pieces {
            if index / 8 >= piece.len {
                index -= piece.len * 8;
                continue;
            }
            let Some(pos) = piece.pos else {
                return Ok(false);
            };
            let mut byte = [0];
            self.reader.read(pos.saturating_add(index / 8), &mut byte)?;
            let bit = if msb_first { 7 - index % 8 } else { index % 8 };
            return Ok(byte[0] >> bit & 1 == 1);
        }
        Ok(false)
    }

    /// `None` if there is nothing to recover. A file whose pieces do not add
    /// up to its size is cut short.
    fn found(&self, file: Deleted) -> Option<FoundFile> {
        let mut extents: Vec<Extent> = Vec::new();
        let mut covered = 0;
        let mut confidence = file.confidence;
        for piece in &file.pieces {
            let len = piece.len.min(file.size - covered);
            // Damaged records can claim holes of any size.
            if len == 0 || covered + len > self.len() {
                break;
            }
            if piece
                .pos
                .is_some_and(|p| p.checked_add(len).is_none_or(|end| end > self.len()))
            {
                break;
            }
            let offset = piece.pos.map(|p| p + self.start);
            match extents.last_mut() {
                Some(last)
                    if last.offset.is_none() == offset.is_none()
                        && last.offset.map(|o| o + last.len) == offset =>
                {
                    last.len += len;
                }
                _ => extents.push(Extent { offset, len }),
            }
            covered += len;
        }
        if covered < file.size {
            confidence = Confidence::Low;
        }
        let offset = extents.iter().find_map(|e| e.offset)?;
        if extents.len() == 1 {
            extents.clear();
        }
        Some(FoundFile {
            offset,
            size: covered,
            extents,
            ..named(file.path, file.created, file.modified, confidence)
        })
    }
}

/// A `FoundFile` with only the parts that come from its name and dates.
fn named(
    path: Vec<String>,
    created: Option<i64>,
    modified: Option<i64>,
    confidence: Confidence,
) -> FoundFile {
    let extension = match path.last().and_then(|n| n.rsplit_once('.')) {
        Some((stem, extension)) if !stem.is_empty() => extension.to_lowercase(),
        _ => String::new(),
    };
    let path: Vec<_> = path.iter().map(|p| clean_name(p)).collect();
    FoundFile {
        path: Some(path.join("/")),
        created,
        modified,
        ..FoundFile::unnamed(0, 0, &clean_name(&extension), confidence)
    }
}

struct Deleted {
    path: Vec<String>,
    size: u64,
    created: Option<i64>,
    modified: Option<i64>,
    pieces: Vec<Piece>,
    confidence: Confidence,
}

/// Part of a file. `pos` is relative to the volume; `None` is a hole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    pos: Option<u64>,
    len: u64,
}

/// Keeps names printable and free of path separators.
fn clean_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c == '/' || c.is_control() || is_bidi_control(c) {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// Characters that can make a name display as another one.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Follows parent links from a file up to `root`. `parent_of` gives a folder's
/// name and its own parent; a missing folder becomes "Unknown folder".
fn path_to<K: Copy + Eq + std::hash::Hash>(
    name: String,
    mut parent: K,
    root: impl Fn(K) -> bool,
    parent_of: impl Fn(K) -> Option<(String, K)>,
) -> Vec<String> {
    let mut path = vec![name];
    let mut seen = HashSet::new();
    while !root(parent) {
        match parent_of(parent).filter(|_| seen.insert(parent) && seen.len() < 256) {
            Some((name, next)) => {
                path.push(name);
                parent = next;
            }
            None => {
                path.push("Unknown folder".into());
                break;
            }
        }
    }
    path.reverse();
    path
}

/// Folders still to be read. Moving or renaming a folder leaves a deleted entry
/// for the same data, so those only get their turn when every folder that still
/// exists has been read.
struct FolderQueue<T> {
    live: Vec<T>,
    deleted: Vec<T>,
}

impl<T> FolderQueue<T> {
    fn new(root: T) -> Self {
        Self {
            live: vec![root],
            deleted: vec![],
        }
    }

    fn push(&mut self, folder: T, deleted: bool) {
        if deleted {
            self.deleted.push(folder);
        } else {
            self.live.push(folder);
        }
    }

    /// The next folder, and whether it is deleted.
    fn pop(&mut self) -> Option<(T, bool)> {
        let live = self.live.pop().map(|f| (f, false));
        live.or_else(|| self.deleted.pop().map(|f| (f, true)))
    }
}

/// Folder names by ID, for [`path_to`].
type Folders<K> = HashMap<K, (String, K)>;

/// The clusters of a FAT or exFAT volume.
struct Clusters {
    heap: u64,
    size: u64,
    count: u64,
    fat: u64,
}

impl Clusters {
    fn contains(&self, cluster: u64) -> bool {
        (2..self.count + 2).contains(&cluster)
    }

    fn piece(&self, cluster: u64) -> Piece {
        Piece {
            pos: Some(self.heap + (cluster - 2) * self.size),
            len: self.size,
        }
    }

    fn needed(&self, size: u64) -> u64 {
        size.div_ceil(self.size)
    }

    fn fat_entry(&self, volume: &mut Volume, cluster: u64) -> Result<u32> {
        let entry = volume.reader.array(self.fat + cluster * 4)?;
        Ok(entry.map_or(0, u32::from_le_bytes))
    }

    /// Follows the FAT from `first`, for at most `limit` clusters.
    fn chain(&self, volume: &mut Volume, first: u64, limit: u64, mask: u32) -> Result<Vec<u64>> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut next = first;
        while (chain.len() as u64) < limit && self.contains(next) && seen.insert(next) {
            chain.push(next);
            next = u64::from(self.fat_entry(volume, next)? & mask);
        }
        Ok(chain)
    }

    /// Guesses where a file was after its chain is lost: from `first` onwards,
    /// skipping clusters that belong to other files.
    fn guess(
        &self,
        first: u64,
        needed: u64,
        mut in_use: impl FnMut(u64) -> Result<bool>,
    ) -> Result<(Vec<u64>, Confidence)> {
        let mut confidence = Confidence::Medium;
        let mut clusters = Vec::new();
        let mut next = first;
        while (clusters.len() as u64) < needed && self.contains(next) {
            if in_use(next)? {
                confidence = Confidence::Low;
                if next == first {
                    // Already overwritten; there is nothing better to offer.
                    clusters.extend((first..first + needed).filter(|c| self.contains(*c)));
                    break;
                }
            } else {
                clusters.push(next);
            }
            next += 1;
        }
        Ok((clusters, confidence))
    }

    fn pieces(&self, clusters: &[u64]) -> Vec<Piece> {
        clusters.iter().map(|c| self.piece(*c)).collect()
    }
}

/// Reads a FAT date and time, which are in the local time zone of whatever
/// wrote them. `utc_offset` is in seconds, if known.
fn dos_time(date: u16, time: u16, utc_offset: Option<i64>) -> Option<i64> {
    let (day, month) = (date & 31, date >> 5 & 15);
    if day == 0 || !(1..=12).contains(&month) {
        return None;
    }
    // SAFETY: tm is plain data, and both calls only read and normalise it.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = i32::from(date >> 9) + 80;
        tm.tm_mon = i32::from(month) - 1;
        tm.tm_mday = day.into();
        tm.tm_hour = (time >> 11).into();
        tm.tm_min = (time >> 5 & 63).into();
        tm.tm_sec = i32::from(time & 31) * 2;
        tm.tm_isdst = -1;
        Some(match utc_offset {
            Some(offset) => libc::timegm(&mut tm) - offset,
            None => libc::mktime(&mut tm),
        })
    }
}

macro_rules! readers {
    ($($name:ident $type:ty, $from:ident;)*) => {$(
        /// The integer at `at`, or 0 if it is out of bounds.
        fn $name(data: &[u8], at: usize) -> $type {
            data.get(at..)
                .and_then(|d| d.first_chunk())
                .map_or(0, |b| <$type>::$from(*b))
        }
    )*};
}

readers! {
    le16 u16, from_le_bytes;
    le32 u32, from_le_bytes;
    le64 u64, from_le_bytes;
    be16 u16, from_be_bytes;
    be32 u32, from_be_bytes;
    be64 u64, from_be_bytes;
}

/// Up to `units` UTF-16 code units at `at`.
fn utf16(data: &[u8], at: usize, units: usize, unit: fn([u8; 2]) -> u16) -> String {
    let data = data.get(at..).unwrap_or_default();
    let units: Vec<u16> = data
        .as_chunks()
        .0
        .iter()
        .take(units)
        .map(|c| unit(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests;
