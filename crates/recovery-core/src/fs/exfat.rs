//! exFAT. Deleting a file only clears the "in use" bit of its directory
//! entries and frees its clusters in the bitmap. The entries keep a checksum,
//! and say whether the file was in one piece.

use std::collections::HashSet;

use super::*;

const ENTRY: usize = 32;
const IN_USE: u8 = 0x80;
const DIRECTORY: u16 = 0x10;
/// The format's own limit on a folder.
const MAX_FOLDER: u64 = 256 << 20;

pub(super) fn deleted_files(volume: &mut Volume, boot: &[u8]) -> Result<Vec<FoundFile>> {
    let Some((clusters, root)) = layout(boot, volume.len()) else {
        return Ok(vec![]);
    };
    let limit = clusters.needed(MAX_FOLDER);
    let chain = clusters.chain(volume, root, limit, u32::MAX)?;
    let root_data = read_all(volume, &clusters.pieces(&chain))?;
    let mut bitmap = Vec::new();
    for entry in root_data.as_chunks::<ENTRY>().0 {
        if entry[0] == 0x81 {
            let first = u64::from(le32(entry, 20));
            let needed = clusters.needed(le64(entry, 24)).min(clusters.count);
            let chain = clusters.chain(volume, first, needed, u32::MAX)?;
            bitmap = clusters.pieces(&chain);
            break;
        }
    }
    let in_use = |volume: &mut Volume, cluster: u64| volume.bit(&bitmap, cluster - 2, false);

    let mut files = Vec::new();
    let mut live = HashSet::new();
    let mut seen = HashSet::new();
    let root_pieces = clusters.pieces(&chain);
    let mut folders = FolderQueue::new((root, root_pieces, Vec::<String>::new()));
    while let Some(((first, pieces, path), deleted)) = folders.pop() {
        if !seen.insert(first) {
            continue;
        }
        for entry in entries(&read_all(volume, &pieces)?) {
            let gone = deleted || entry.deleted;
            let is_folder = entry.attributes & DIRECTORY != 0;
            let needed = clusters.needed(entry.size);
            if entry.size == 0 || needed > clusters.count || !clusters.contains(entry.cluster) {
                continue;
            }
            let (found, confidence) = if entry.contiguous {
                let mut confidence = Confidence::Medium;
                let all: Vec<_> = (entry.cluster..entry.cluster + needed)
                    .take_while(|c| clusters.contains(*c))
                    .collect();
                if gone {
                    for cluster in &all {
                        if in_use(volume, *cluster)? {
                            confidence = Confidence::Low;
                            break;
                        }
                    }
                }
                (all, confidence)
            } else {
                let chain = clusters.chain(volume, entry.cluster, needed, u32::MAX)?;
                let mut intact = chain.len() as u64 == needed;
                if gone {
                    for cluster in &chain {
                        intact &= !in_use(volume, *cluster)?;
                    }
                }
                if intact || !gone {
                    (chain, Confidence::Medium)
                } else {
                    clusters.guess(entry.cluster, needed, |c| in_use(volume, c))?
                }
            };
            let pieces = clusters.pieces(&found);
            let mut path = path.clone();
            path.push(entry.name);
            if is_folder {
                // Entries have checksums, so a reused folder yields nothing.
                if entry.size <= MAX_FOLDER {
                    folders.push((entry.cluster, pieces, path), gone);
                }
            } else if gone {
                files.push(Deleted {
                    path,
                    size: entry.size,
                    created: entry.created,
                    modified: entry.modified,
                    pieces: written_part(&pieces, entry.valid, entry.size),
                    confidence,
                });
            } else {
                live.insert((clusters.piece(entry.cluster).pos, entry.size));
            }
        }
    }
    // The old name of a file that was only moved or renamed.
    files.retain(|f| {
        f.pieces
            .first()
            .is_some_and(|p| !live.contains(&(p.pos, f.size)))
    });
    volume.used = Some(UsedMap::Bits {
        pieces: bitmap,
        first: clusters.heap,
        unit: clusters.size,
        msb_first: false,
    });
    Ok(files.into_iter().filter_map(|f| volume.found(f)).collect())
}

fn read_all(volume: &mut Volume, pieces: &[Piece]) -> Result<Vec<u8>> {
    volume.bytes_in(pieces, 0, pieces.iter().map(|p| p.len).sum())
}

/// A file can be larger than what was written to it; the rest reads as zeros.
pub(super) fn written_part(pieces: &[Piece], written: u64, size: u64) -> Vec<Piece> {
    if written >= size {
        return pieces.to_vec();
    }
    let mut left = written;
    let mut out = Vec::new();
    for piece in pieces {
        let len = piece.len.min(left);
        if len == 0 {
            break;
        }
        out.push(Piece { len, ..*piece });
        left -= len;
    }
    if left == 0 {
        out.push(Piece {
            pos: None,
            len: size - written,
        });
    }
    out
}

fn layout(boot: &[u8], len: u64) -> Option<(Clusters, u64)> {
    let (sector_shift, cluster_shift) = (*boot.get(108)?, *boot.get(109)?);
    if !(9..=12).contains(&sector_shift) || sector_shift + cluster_shift.min(64) > 25 {
        return None;
    }
    let size = 1 << (sector_shift + cluster_shift);
    let heap = u64::from(le32(boot, 88)) << sector_shift;
    let clusters = Clusters {
        heap,
        size,
        count: u64::from(le32(boot, 92)).min(len.checked_sub(heap)? / size),
        fat: u64::from(le32(boot, 80)) << sector_shift,
    };
    let root = u64::from(le32(boot, 96));
    clusters.contains(root).then_some((clusters, root))
}

struct Entry {
    name: String,
    deleted: bool,
    attributes: u16,
    contiguous: bool,
    cluster: u64,
    size: u64,
    valid: u64,
    created: Option<i64>,
    modified: Option<i64>,
}

fn entries(folder: &[u8]) -> Vec<Entry> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(file) = folder.get(at..at + ENTRY) {
        let start = at;
        at += ENTRY;
        if file[0] | IN_USE != 0x85 {
            continue;
        }
        let deleted = file[0] & IN_USE == 0;
        let len = (usize::from(file[1]) + 1) * ENTRY;
        let Some(set) = folder.get(start..start + len) else {
            continue;
        };
        let parts = || set.as_chunks::<ENTRY>().0.iter();
        if len < 3 * ENTRY
            || parts().any(|e| (e[0] & IN_USE == 0) != deleted)
            || checksum(set) != le16(file, 2)
        {
            continue;
        }
        let stream = &set[ENTRY..2 * ENTRY];
        if stream[0] | IN_USE != 0xc0 {
            continue;
        }
        at = start + len;
        let mut name: Vec<u16> = parts()
            .skip(2)
            .filter(|e| e[0] | IN_USE == 0xc1)
            .flat_map(|e| (2..ENTRY).step_by(2).map(|i| le16(e, i)))
            .collect();
        name.truncate(stream[3].into());
        let time = |at: usize, fine: Option<usize>, zone: usize| {
            // Quarter hours in seven bits, if the top bit is set.
            let zone = file[zone];
            let offset = (zone & 0x80 != 0).then(|| i64::from((zone << 1) as i8 >> 1) * 900);
            let fine = fine.map_or(0, |i| i64::from(file[i]) / 100);
            Some(dos_time(le16(file, at + 2), le16(file, at), offset)? + fine)
        };
        found.push(Entry {
            name: String::from_utf16_lossy(&name),
            deleted,
            attributes: le16(file, 4),
            contiguous: stream[1] & 2 != 0,
            cluster: le32(stream, 20).into(),
            size: le64(stream, 24),
            valid: le64(stream, 8),
            created: time(8, Some(20), 22),
            modified: time(12, Some(21), 23),
        });
    }
    found
}

/// The set's checksum from when it was in use, skipping the checksum itself.
fn checksum(set: &[u8]) -> u16 {
    set.iter().enumerate().fold(0u16, |sum, (i, b)| {
        if i == 2 || i == 3 {
            return sum;
        }
        let b = if i % ENTRY == 0 { b | IN_USE } else { *b };
        sum.rotate_right(1).wrapping_add(b.into())
    })
}
