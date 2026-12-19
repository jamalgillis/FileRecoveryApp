//! HFS+, best effort. Deleting a file removes its record from the catalog, but
//! copies of the record tend to survive: in unused parts of the catalog and in
//! the journal, which keeps recent versions of catalog blocks.

use std::collections::HashSet;

use super::*;

const ROOT: u32 = 2;
const FIRST_USER_ID: u32 = 16;
const CATALOG_ID: u32 = 4;
const RECORD_LEN: usize = 248;
/// Seconds from 1904 to 1970.
const EPOCH: i64 = 2_082_844_800;

struct Fork {
    size: u64,
    pieces: Vec<Piece>,
}

struct File {
    parent: u32,
    name: String,
    created: u32,
    modified: u32,
    fork: Fork,
}

pub(super) fn deleted_files(volume: &mut Volume, header: &[u8]) -> Result<Vec<FoundFile>> {
    let block = u64::from(be32(header, 40));
    if !block.is_power_of_two() || block < 512 {
        return Ok(vec![]);
    }
    let bitmap = fork(header, 112, block).pieces;
    let mut catalog = fork(header, 272, block);
    if size_of_pieces(&catalog.pieces) < catalog.size {
        let overflow = fork(header, 192, block);
        add_overflow(volume, &overflow, &mut catalog, block)?;
    }

    // What still exists, so that it is not reported as deleted.
    let mut live = HashSet::new();
    let mut folders: Folders<u32> = HashMap::new();
    let complete = for_each_leaf(volume, &catalog, |node| {
        for at in record_starts(node) {
            if let Some((id, name, parent)) = parse_folder(node, at) {
                folders.insert(id, (name, parent));
            } else if let Some((id, _)) = parse_file(node, at, block, u64::MAX) {
                live.insert(id);
            }
        }
    })?;
    if !complete {
        // Without the full list, every file would look deleted.
        return Ok(vec![]);
    }

    let mut regions = catalog.pieces.clone();
    let journal = u64::from(be32(header, 12));
    if journal != 0 {
        let info = volume.bytes(journal.saturating_mul(block), 52)?;
        regions.push(Piece {
            pos: Some(be64(&info, 36)),
            len: be64(&info, 44),
        });
    }
    let mut files: HashMap<u32, File> = HashMap::new();
    let mut old_folders: Folders<u32> = HashMap::new();
    // Records never span nodes, nor the chunks here, which overlap enough.
    const CHUNK: u64 = 1 << 20;
    const OVERLAP: u64 = 1024;
    for region in regions {
        let start = region.pos.unwrap_or(0);
        let end = start.saturating_add(region.len).min(volume.len());
        let mut pos = start;
        while pos < end {
            let data = volume.bytes(pos, (end - pos).min(CHUNK + OVERLAP))?;
            for at in (0..data.len().min(CHUNK as usize)).step_by(2) {
                if let Some((id, file)) = parse_file(&data, at, block, volume.len()) {
                    if is_temporary(id, &file.name) {
                        continue;
                    }
                    // Keep the latest version, but a file is emptied before it
                    // is removed.
                    let rank = |f: &File| (f.fork.size > 0, f.modified, f.fork.size);
                    let newer = |old: &File| rank(&file) > rank(old);
                    if !live.contains(&id) && files.get(&id).is_none_or(newer) {
                        files.insert(id, file);
                    }
                } else if let Some((id, name, parent)) = parse_folder(&data, at)
                    && !is_temporary(id, &name)
                {
                    old_folders.insert(id, (name, parent));
                }
            }
            pos += CHUNK;
        }
    }

    let mut found = Vec::new();
    for file in files.into_values() {
        let mut confidence = Confidence::Medium;
        'check: for piece in &file.fork.pieces {
            let first = piece.pos.unwrap_or(0) / block;
            for i in first..first + piece.len / block {
                if volume.bit(&bitmap, i, true)? {
                    confidence = Confidence::Low;
                    break 'check;
                }
            }
        }
        let path = path_to(
            file.name,
            file.parent,
            |p| p == ROOT,
            |p| folders.get(&p).or_else(|| old_folders.get(&p)).cloned(),
        );
        found.extend(volume.found(Deleted {
            path,
            size: file.fork.size,
            created: time(file.created),
            modified: time(file.modified),
            pieces: file.fork.pieces,
            confidence,
        }));
    }
    found.sort_by_key(|f| f.offset);
    volume.used = Some(UsedMap::Bits {
        pieces: bitmap,
        first: 0,
        unit: block,
        msb_first: true,
    });
    Ok(found)
}

/// Items deleted while in use are first renamed and moved to a hidden folder.
fn is_temporary(id: u32, name: &str) -> bool {
    name.strip_prefix("temp") == Some(&id.to_string())
}

fn time(seconds: u32) -> Option<i64> {
    (seconds != 0).then(|| i64::from(seconds) - EPOCH)
}

fn size_of_pieces(pieces: &[Piece]) -> u64 {
    pieces.iter().map(|p| p.len).sum()
}

fn extents(data: &[u8], at: usize, block: u64) -> Vec<Piece> {
    (0..8)
        .map(|i| (be32(data, at + i * 8), be32(data, at + i * 8 + 4)))
        .take_while(|(_, count)| *count != 0)
        .map(|(start, count)| Piece {
            pos: Some(u64::from(start) * block),
            len: u64::from(count) * block,
        })
        .collect()
}

fn fork(data: &[u8], at: usize, block: u64) -> Fork {
    Fork {
        size: be64(data, at),
        pieces: extents(data, at + 16, block),
    }
}

/// Adds the catalog's pieces that did not fit in the volume header.
fn add_overflow(
    volume: &mut Volume,
    overflow: &Fork,
    catalog: &mut Fork,
    block: u64,
) -> Result<()> {
    let mut more = Vec::new();
    for_each_leaf(volume, overflow, |node| {
        for at in record_starts(node) {
            // Key: length, fork (0 is data), padding, file, first block.
            if be16(node, at) == 10 && node[at + 2] == 0 && be32(node, at + 4) == CATALOG_ID {
                more.push((be32(node, at + 8), extents(node, at + 12, block)));
            }
        }
    })?;
    more.sort_by_key(|(start, _)| *start);
    for (start, pieces) in more {
        if u64::from(start) * block == size_of_pieces(&catalog.pieces) {
            catalog.pieces.extend(pieces);
        }
    }
    Ok(())
}

/// Visits a B-tree's leaf nodes in order. False if it could not reach the end.
fn for_each_leaf(volume: &mut Volume, tree: &Fork, mut visit: impl FnMut(&[u8])) -> Result<bool> {
    let header = volume.bytes_in(&tree.pieces, 0, 512)?;
    let node_size = u64::from(be16(&header, 32));
    if !node_size.is_power_of_two() || node_size < 512 {
        return Ok(false);
    }
    let mut next = be32(&header, 24);
    let mut left = size_of_pieces(&tree.pieces) / node_size;
    while next != 0 {
        let node = volume.bytes_in(&tree.pieces, u64::from(next) * node_size, node_size)?;
        if left == 0 || node.len() as u64 != node_size || node[8] != 0xff {
            return Ok(false);
        }
        visit(&node);
        left -= 1;
        next = be32(&node, 0);
    }
    Ok(true)
}

/// Offsets of a node's records, which are listed backwards from its end.
fn record_starts(node: &[u8]) -> impl Iterator<Item = usize> {
    let count = usize::from(be16(node, 10)).min(node.len() / 2 - 7);
    (1..=count)
        .map(|i| usize::from(be16(node, node.len() - i * 2)))
        .filter(|at| at + 12 <= node.len())
}

/// The parent, name and record of a catalog entry of the given type.
fn parse_entry(data: &[u8], at: usize, kind: u16) -> Option<(u32, String, &[u8])> {
    let units = usize::from(be16(data, at + 6));
    let record = at + 8 + units * 2;
    let valid = (1..=255).contains(&units)
        && usize::from(be16(data, at)) == 6 + units * 2
        && be16(data, record) == kind;
    if !valid {
        return None;
    }
    let parent = be32(data, at + 2);
    let name = utf16(data, at + 8, units, u16::from_be_bytes);
    (parent == ROOT || parent >= FIRST_USER_ID).then_some((parent, name, &data[record..]))
}

fn parse_folder(data: &[u8], at: usize) -> Option<(u32, String, u32)> {
    let (parent, name, record) = parse_entry(data, at, 1)?;
    let id = be32(record, 8);
    (record.len() >= 88 && id >= FIRST_USER_ID).then_some((id, name, parent))
}

/// A file with an ID, if its record makes sense on a volume of `len` bytes.
fn parse_file(data: &[u8], at: usize, block: u64, len: u64) -> Option<(u32, File)> {
    let (parent, name, record) = parse_entry(data, at, 2)?;
    let id = be32(record, 8);
    if record.len() < RECORD_LEN || id < FIRST_USER_ID || be32(record, 4) != 0 {
        return None;
    }
    let fork = fork(record, 88, block);
    let blocks = u64::from(be32(record, 88 + 12)) * block;
    let covered = size_of_pieces(&fork.pieces);
    let valid = fork.size <= blocks
        // Only the first eight pieces are in the record.
        && (covered == blocks || (fork.pieces.len() == 8 && covered < blocks))
        && fork.pieces.iter().all(|p| p.pos.unwrap_or(0) + p.len <= len);
    valid.then(|| {
        let file = File {
            parent,
            name,
            created: be32(record, 12),
            modified: be32(record, 16),
            fork,
        };
        (id, file)
    })
}
