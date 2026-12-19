//! FAT32. Deleting a file replaces the first byte of its directory entries and
//! clears its cluster chain, so the name, size and first cluster survive, and
//! the rest of its clusters are assumed to follow.

use std::collections::HashSet;

use super::*;

const IN_USE_MASK: u32 = 0x0fff_ffff;
const ENTRY: usize = 32;
const DIRECTORY: u8 = 0x10;
const UPPER_HALF: u64 = 0x1_0000;
const LONG_NAME: u8 = 0x0f;
/// The format's own limit on a folder.
const MAX_FOLDER: u64 = 65536 * ENTRY as u64;

pub(super) fn deleted_files(volume: &mut Volume, boot: &[u8]) -> Result<Vec<FoundFile>> {
    let Some((clusters, root)) = layout(boot, volume.len()) else {
        return Ok(vec![]);
    };
    let in_use = |volume: &mut Volume, cluster| in_use(&clusters, volume, cluster);

    let mut files: Vec<Deleted> = Vec::new();
    // Windows erases the upper half of a deleted entry's cluster number; macOS
    // does not.
    let mut doubtful = Vec::new();
    let mut live = HashSet::new();
    let mut folders = FolderQueue::new((root, Vec::<String>::new()));
    let mut seen = HashSet::new();
    while let Some(((first, path), deleted)) = folders.pop() {
        if !seen.insert(first) {
            continue;
        }
        let limit = clusters.needed(MAX_FOLDER);
        let chain = if !deleted {
            clusters.chain(volume, first, limit, IN_USE_MASK)?
        } else if in_use(volume, first)? {
            continue;
        } else {
            let mut chain = Vec::new();
            for cluster in first..first + limit {
                if !clusters.contains(cluster) || in_use(volume, cluster)? {
                    break;
                }
                let start = clusters.piece(cluster).pos.unwrap_or(0);
                let data = volume.bytes(start, clusters.size)?;
                let belongs = if cluster == first {
                    // A folder starts with an entry for itself.
                    data.starts_with(b".          ") && first_cluster(&data) == first
                } else {
                    is_entry(&data)
                };
                if !belongs {
                    break;
                }
                chain.push(cluster);
                if data.as_chunks::<ENTRY>().0.iter().any(|e| e[0] == 0) {
                    break;
                }
            }
            chain
        };
        let mut data = Vec::new();
        for piece in clusters.pieces(&chain) {
            data.extend(volume.bytes(piece.pos.unwrap_or(0), piece.len)?);
        }

        for entry in entries(&data) {
            let gone = deleted || entry.deleted;
            let mut path = path.clone();
            path.push(entry.name);
            if entry.attributes & DIRECTORY != 0 {
                if clusters.contains(entry.cluster) {
                    folders.push((entry.cluster, path), gone);
                }
                continue;
            }
            if entry.size == 0 || !clusters.contains(entry.cluster) {
                continue;
            }
            if !gone {
                live.insert((clusters.piece(entry.cluster).pos, entry.size));
                continue;
            }
            let (found, confidence) =
                clusters.guess(entry.cluster, clusters.needed(entry.size), |c| {
                    in_use(volume, c)
                })?;
            if entry.cluster < UPPER_HALF {
                doubtful.push((files.len(), entry.cluster));
            }
            files.push(Deleted {
                path,
                size: entry.size,
                created: entry.created,
                modified: entry.modified,
                pieces: clusters.pieces(&found),
                confidence,
            });
        }
    }
    // Large volumes have many places to check, so stop when it takes too long.
    let mut checks = 10_000;
    for (i, cluster) in doubtful {
        let mut other = cluster + UPPER_HALF;
        while clusters.contains(other) {
            let start = clusters.piece(other).pos.unwrap_or(0);
            if checks == 0
                || !in_use(volume, other)? && volume.bytes(start, 512)?.iter().any(|b| *b != 0)
            {
                // The file may be there instead.
                files[i].confidence = Confidence::Low;
                break;
            }
            checks -= 1;
            other += UPPER_HALF;
        }
    }
    // The old name of a file that was only moved or renamed.
    files.retain(|f| {
        f.pieces
            .first()
            .is_some_and(|p| !live.contains(&(p.pos, f.size)))
    });
    volume.used = Some(UsedMap::Fat(clusters));
    Ok(files.into_iter().filter_map(|f| volume.found(f)).collect())
}

pub(super) fn in_use(clusters: &Clusters, volume: &mut Volume, cluster: u64) -> Result<bool> {
    Ok(clusters.contains(cluster) && clusters.fat_entry(volume, cluster)? & IN_USE_MASK != 0)
}

/// The clusters and the root folder's first one, if this is FAT32.
pub(super) fn layout(boot: &[u8], len: u64) -> Option<(Clusters, u64)> {
    let sector = u64::from(le16(boot, 11));
    let per_cluster = u64::from(*boot.get(13)?);
    let reserved = u64::from(le16(boot, 14));
    let fats = u64::from(*boot.get(16)?);
    let fat_sectors = u64::from(le32(boot, 36));
    let valid = matches!(boot[0], 0xeb | 0xe9)
        && boot.get(510..512) == Some(&[0x55, 0xaa])
        && matches!(sector, 512 | 1024 | 2048 | 4096)
        && per_cluster.is_power_of_two()
        && reserved > 0
        && matches!(fats, 1 | 2)
        && fat_sectors > 0
        // Zero in FAT32 only.
        && le16(boot, 17) == 0
        && le16(boot, 22) == 0;
    if !valid {
        return None;
    }
    let heap = (reserved + fats * fat_sectors) * sector;
    let end = (u64::from(le32(boot, 32)) * sector).min(len);
    let size = per_cluster * sector;
    let clusters = Clusters {
        heap,
        size,
        count: (end.checked_sub(heap)? / size).min(fat_sectors * sector / 4),
        fat: reserved * sector,
    };
    let root = u64::from(le32(boot, 44));
    clusters.contains(root).then_some((clusters, root))
}

struct Entry {
    name: String,
    deleted: bool,
    attributes: u8,
    cluster: u64,
    size: u64,
    created: Option<i64>,
    modified: Option<i64>,
}

/// Whether a cluster of a folder could start like this.
fn is_entry(data: &[u8]) -> bool {
    let Some(entry) = data.first_chunk::<ENTRY>() else {
        return false;
    };
    let attributes = entry[11];
    if attributes == LONG_NAME {
        return entry[12] == 0 && le16(entry, 26) == 0;
    }
    entry[..11].iter().all(|b| *b >= 0x20)
        && entry[0] != b'.'
        && attributes != 0
        && attributes & 0xc0 == 0
}

fn first_cluster(entry: &[u8]) -> u64 {
    u64::from(le16(entry, 20)) << 16 | u64::from(le16(entry, 26))
}

fn entries(folder: &[u8]) -> Vec<Entry> {
    let mut found = Vec::new();
    // Pieces of the long name of the entry that follows, last piece first.
    let mut long: Vec<&[u8]> = Vec::new();
    for entry in folder.as_chunks::<ENTRY>().0 {
        let attributes = entry[11];
        if entry[0] == 0 {
            break;
        }
        if attributes & 0x3f == LONG_NAME {
            long.push(entry);
            continue;
        }
        let long = std::mem::take(&mut long);
        let deleted = entry[0] == 0xe5;
        // Volume labels, `.` and `..`, and garbage.
        if attributes & 0xc8 != 0 || entry[0] == b'.' {
            continue;
        }
        found.push(Entry {
            name: long_name(&long, entry).unwrap_or_else(|| short_name(entry)),
            deleted,
            attributes,
            cluster: first_cluster(entry),
            size: le32(entry, 28).into(),
            created: dos_time(le16(entry, 16), le16(entry, 14), None),
            modified: dos_time(le16(entry, 24), le16(entry, 22), None),
        });
    }
    found
}

/// Joins the long name pieces that belong to the short entry after them.
fn long_name(pieces: &[&[u8]], short: &[u8]) -> Option<String> {
    let sum = pieces.last()?[13];
    let matches = |first: u8| {
        let rest = short[1..11].iter();
        let start = std::iter::once(&first);
        sum == start
            .chain(rest)
            .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b))
    };
    // Deleting erased the first character, but only one gives the right sum.
    let belongs = if short[0] == 0xe5 {
        (b'!'..=0xff)
            .filter(|c| !c.is_ascii_lowercase())
            .any(matches)
    } else {
        matches(short[0])
    };
    if !belongs {
        return None;
    }
    let mut units = Vec::new();
    let piece_units = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for piece in pieces.iter().rev().take_while(|p| p[13] == sum) {
        units.extend(piece_units.map(|at| le16(piece, at)));
        if units.contains(&0) {
            break;
        }
    }
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    (end > 0).then(|| String::from_utf16_lossy(&units[..end]))
}

fn short_name(entry: &[u8]) -> String {
    let part = |bytes: &[u8], lower: bool| {
        let text: String = bytes
            .iter()
            .map(|b| match b {
                // Includes the marker that replaced a deleted first character.
                0x80.. => '_',
                b if lower => b.to_ascii_lowercase().into(),
                b => char::from(*b),
            })
            .collect();
        text.trim_end().to_owned()
    };
    let stem = part(&entry[..8], entry[12] & 0x08 != 0);
    let extension = part(&entry[8..11], entry[12] & 0x10 != 0);
    if extension.is_empty() {
        stem
    } else {
        format!("{stem}.{extension}")
    }
}
