//! APFS, best effort. Changes are never made in place, so after a deletion the
//! previous version of the file's metadata stays on the disk until that space
//! is reused. Every block is checked for such leftovers.
//!
//! Encrypted volumes are skipped: their metadata is unreadable from outside.

use std::collections::{BTreeMap, HashSet};

use super::*;
use crate::Progress;

const ROOT_FOLDER: u64 = 2;
const FIRST_USER_ID: u64 = 16;

const TYPE_ROOT: u32 = 2;
const TYPE_NODE: u32 = 3;
const SUBTYPE_OBJECT_MAP: u32 = 11;
const SUBTYPE_FILES: u32 = 14;
/// Set in the type of an object whose ID is its block number.
const PHYSICAL: u32 = 0x4000_0000;

const NODE_HEADER: usize = 56;
const TREE_INFO: usize = 40;

/// Where objects with a virtual ID are: the newest version and its block.
type Map = HashMap<u64, (u64, u64)>;

pub(super) fn deleted_files(
    volume: &mut Volume,
    head: &[u8],
    control: &mut Control,
) -> Result<Vec<FoundFile>> {
    let block = u64::from(le32(head, 36));
    if !block.is_power_of_two() || !(4096..=65536).contains(&block) {
        return Ok(vec![]);
    }
    let Some(live) = live_files(volume, head, block)? else {
        return Ok(vec![]);
    };

    // File IDs repeat between volumes that share a container, so every leaf has
    // to be matched to its volume.
    let mut old: Vec<Old> = live.volumes.iter().map(|_| Old::default()).collect();
    let mut owners = Owners::new(&live.volumes);
    let mut unmatched = Vec::new();
    let total = volume.len();
    let mut pos = 0;
    while pos + block <= total {
        if pos.is_multiple_of(4 << 20) {
            control.cancel.check()?;
            (control.on_progress)(Progress {
                done: volume.start + pos,
                total: volume.reader.source_len(),
            });
        }
        let mut kind = [0; 8];
        volume.reader.read(pos + 24, &mut kind)?;
        let (kind, subtype) = (le32(&kind, 0), le32(&kind, 4));
        if matches!(kind & 0xffff, TYPE_ROOT | TYPE_NODE)
            && matches!(subtype, SUBTYPE_FILES | SUBTYPE_OBJECT_MAP)
        {
            let node = volume.bytes(pos, block)?;
            if is_intact(&node) && is_leaf(&node) {
                if subtype == SUBTYPE_OBJECT_MAP {
                    owners.learn(entries(&node).map(|(key, _)| le64(key, 0)).collect());
                } else {
                    match owners.of(&node) {
                        Some(i) => old[i].add(&node, block),
                        None => unmatched.push(pos),
                    }
                }
            }
        }
        pos += block;
    }
    // Maps found later can tell whose the others were.
    owners.finish();
    let mut orphans = Old::default();
    for pos in unmatched {
        control.cancel.check()?;
        let node = volume.bytes(pos, block)?;
        match owners.of(&node) {
            Some(i) => old[i].add(&node, block),
            None => orphans.add(&node, block),
        }
    }

    let mut found = Vec::new();
    for (old, current) in old.iter().zip(&live.volumes) {
        let is_live = |id| current.ids.contains(&id);
        old.deleted_files(
            volume,
            &live,
            current,
            is_live,
            Confidence::Medium,
            &mut found,
        );
    }
    let is_live = |id| live.volumes.iter().any(|v| v.ids.contains(&id));
    let nothing = LiveVolume::default();
    orphans.deleted_files(
        volume,
        &live,
        &nothing,
        is_live,
        Confidence::Low,
        &mut found,
    );
    found.sort_by_key(|f| f.offset);
    volume.used = Some(UsedMap::Pieces(live.used));
    Ok(found)
}

struct Inode {
    name: String,
    parent: u64,
    /// The ID its extents are stored under.
    data: u64,
    size: u64,
    created: i64,
    modified: i64,
    is_folder: bool,
}

#[derive(Default)]
struct LiveVolume {
    /// Virtual IDs of its metadata, which are unique in the container.
    objects: Vec<u64>,
    /// IDs of its files and folders, which are not.
    ids: HashSet<u64>,
    folders: HashMap<u64, Inode>,
}

#[derive(Default)]
struct Live {
    volumes: Vec<LiveVolume>,
    /// End of each piece in use, by start.
    used: BTreeMap<u64, u64>,
}

impl Live {
    fn overlaps(&self, piece: &Piece) -> bool {
        let Some(start) = piece.pos else { return false };
        let end = start.saturating_add(piece.len);
        // Pieces in use do not overlap each other, except for clones.
        let before = self.used.range(..end).next_back();
        before.is_some_and(|(_, used_end)| *used_end > start)
    }
}

/// Which volume each metadata object belongs to.
struct Owners {
    volumes: usize,
    by_object: HashMap<u64, usize>,
    /// Contents of old object map nodes without a known object. A node only
    /// maps objects of one volume.
    unknown: Vec<Vec<u64>>,
}

impl Owners {
    fn new(volumes: &[LiveVolume]) -> Self {
        let objects = volumes.iter().enumerate();
        Self {
            volumes: volumes.len(),
            by_object: objects
                .flat_map(|(i, v)| v.objects.iter().map(move |id| (*id, i)))
                .collect(),
            unknown: Vec::new(),
        }
    }

    fn of(&self, node: &[u8]) -> Option<usize> {
        if self.volumes == 1 {
            return Some(0);
        }
        let physical = le32(node, 24) & PHYSICAL != 0;
        let owner = self.by_object.get(&le64(node, 8)).copied();
        owner.filter(|_| !physical)
    }

    fn learn(&mut self, objects: Vec<u64>) -> bool {
        if self.volumes == 1 {
            return false;
        }
        let Some(owner) = objects
            .iter()
            .find_map(|id| self.by_object.get(id).copied())
        else {
            self.unknown.push(objects);
            return false;
        };
        for id in objects {
            self.by_object.entry(id).or_insert(owner);
        }
        true
    }

    /// Goes over the unknown nodes until nothing more can be learned.
    fn finish(&mut self) {
        let mut learned = true;
        while learned {
            learned = false;
            for objects in std::mem::take(&mut self.unknown) {
                learned |= self.learn(objects);
            }
        }
    }
}

/// Everything found in old leaf nodes, with the transaction it is from.
#[derive(Default)]
struct Old {
    inodes: HashMap<u64, (u64, Inode)>,
    extents: HashMap<u64, BTreeMap<u64, (u64, Piece)>>,
}

impl Old {
    /// Adds the files that are not live any more to `found`.
    fn deleted_files(
        &self,
        volume: &Volume,
        live: &Live,
        current: &LiveVolume,
        is_live: impl Fn(u64) -> bool,
        best: Confidence,
        found: &mut Vec<FoundFile>,
    ) {
        for (id, (_, inode)) in &self.inodes {
            if inode.is_folder
                || inode.size == 0
                || *id < FIRST_USER_ID
                || is_live(*id)
                || inode.name.is_empty()
            {
                continue;
            }
            let mut confidence = best;
            let mut pieces = Vec::new();
            let mut covered = 0;
            for (at, (_, piece)) in self.extents.get(&inode.data).into_iter().flatten() {
                // Pieces of different versions can overlap or leave gaps.
                if *at != covered {
                    confidence = Confidence::Low;
                    if *at < covered {
                        continue;
                    }
                    break;
                }
                if live.overlaps(piece) {
                    confidence = Confidence::Low;
                }
                covered = covered.saturating_add(piece.len);
                pieces.push(*piece);
            }
            let path = path_to(
                inode.name.clone(),
                inode.parent,
                |p| p == ROOT_FOLDER,
                |p| {
                    let old = || self.inodes.get(&p).map(|(_, inode)| inode);
                    let folder = current.folders.get(&p).or_else(old)?;
                    Some((folder.name.clone(), folder.parent))
                },
            );
            found.extend(volume.found(Deleted {
                path,
                size: inode.size,
                created: Some(inode.created),
                modified: Some(inode.modified),
                pieces,
                confidence,
            }));
        }
    }

    fn add(&mut self, node: &[u8], block: u64) {
        let xid = le64(node, 16);
        for (key, value) in entries(node) {
            match parse(key, value, block) {
                Some(Record::Inode(id, inode)) => {
                    // A file is emptied before it is removed.
                    let better = |(old_xid, old): &(u64, Inode)| {
                        (inode.size > 0, xid) > (old.size > 0, *old_xid)
                    };
                    if self.inodes.get(&id).is_none_or(better) {
                        self.inodes.insert(id, (xid, inode));
                    }
                }
                Some(Record::Extent(id, at, piece)) => {
                    let pieces = self.extents.entry(id).or_default();
                    if pieces.get(&at).is_none_or(|(old, _)| xid > *old) {
                        pieces.insert(at, (xid, piece));
                    }
                }
                None => {}
            }
        }
    }
}

/// Reads the current state of every volume. `None` if any part of it cannot be
/// read, since its files would then look deleted.
fn live_files(volume: &mut Volume, head: &[u8], block: u64) -> Result<Option<Live>> {
    // The first block is an old copy; the current one is in a ring of them.
    let mut current = head.to_vec();
    let (base, blocks) = (le64(head, 112), u64::from(le32(head, 104) & 0x7fff_ffff));
    for i in 0..blocks.min(65536) {
        let data = read_block(volume, base.saturating_add(i), block)?;
        if data.get(32..36) == Some(b"NXSB")
            && le64(&data, 16) > le64(&current, 16)
            && is_intact(&data)
        {
            current = data;
        }
    }
    let Some(map) = object_map(volume, le64(&current, 160), block)? else {
        return Ok(None);
    };
    let mut live = Live::default();
    for i in 0..100 {
        let id = le64(&current, 184 + i * 8);
        if id == 0 {
            continue;
        }
        let Some((_, at)) = map.get(&id) else {
            return Ok(None);
        };
        let superblock = read_block(volume, *at, block)?;
        if superblock.get(32..36) != Some(b"APSB") || !is_intact(&superblock) {
            return Ok(None);
        }
        let encrypted = le64(&superblock, 264) & 1 == 0;
        if encrypted {
            continue;
        }
        let Some(map) = object_map(volume, le64(&superblock, 128), block)? else {
            return Ok(None);
        };
        let mut current = LiveVolume {
            objects: map.keys().copied().collect(),
            ..LiveVolume::default()
        };
        // Sealed system volumes store this tree by block.
        let physical = le32(&superblock, 116) & PHYSICAL != 0;
        let root = le64(&superblock, 136);
        let whole = walk(
            volume,
            root,
            block,
            |id| {
                if physical {
                    Some(id)
                } else {
                    map.get(&id).map(|(_, at)| *at)
                }
            },
            &mut |key, value| match parse(key, value, block) {
                Some(Record::Inode(id, inode)) => {
                    current.ids.insert(id);
                    if inode.is_folder {
                        current.folders.insert(id, inode);
                    }
                }
                Some(Record::Extent(_, _, piece)) => {
                    if let Some(start) = piece.pos {
                        let end = live.used.entry(start).or_default();
                        *end = (*end).max(start.saturating_add(piece.len));
                    }
                }
                None => {}
            },
        )?;
        if !whole {
            return Ok(None);
        }
        live.volumes.push(current);
    }
    Ok(Some(live))
}

fn read_block(volume: &mut Volume, number: u64, block: u64) -> Result<Vec<u8>> {
    volume.bytes(number.saturating_mul(block), block)
}

/// Reads an object map, which says where objects with a virtual ID are.
fn object_map(volume: &mut Volume, at: u64, block: u64) -> Result<Option<Map>> {
    let header = read_block(volume, at, block)?;
    if header.is_empty() || !is_intact(&header) {
        return Ok(None);
    }
    let mut map = Map::new();
    let whole = walk(volume, le64(&header, 48), block, Some, &mut |key, value| {
        let (id, xid, at) = (le64(key, 0), le64(key, 8), le64(value, 8));
        let entry = map.entry(id).or_default();
        *entry = (*entry).max((xid, at));
    })?;
    Ok(whole.then_some(map))
}

/// Visits every leaf entry of a tree. False if a node cannot be read.
fn walk(
    volume: &mut Volume,
    root: u64,
    block: u64,
    locate: impl Fn(u64) -> Option<u64>,
    visit: &mut dyn FnMut(&[u8], &[u8]),
) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut nodes = vec![root];
    while let Some(id) = nodes.pop() {
        let Some(at) = locate(id).filter(|at| seen.insert(*at)) else {
            return Ok(false);
        };
        let node = read_block(volume, at, block)?;
        if node.len() as u64 != block || !is_intact(&node) {
            return Ok(false);
        }
        let leaf = is_leaf(&node);
        for (key, value) in entries(&node) {
            if leaf {
                visit(key, value);
            } else {
                nodes.push(le64(value, 0));
            }
        }
    }
    Ok(true)
}

/// Checks an object's Fletcher-64 checksum.
fn is_intact(object: &[u8]) -> bool {
    const M: u64 = 0xffff_ffff;
    let (mut a, mut b) = (0u64, 0u64);
    for word in object.get(8..).unwrap_or_default().as_chunks::<4>().0 {
        a = (a + u64::from(le32(word, 0))) % M;
        b = (b + a) % M;
    }
    let low = M - (a + b) % M;
    let high = M - (a + low) % M;
    le64(object, 0) == high << 32 | low
}

fn is_leaf(node: &[u8]) -> bool {
    le16(node, 32) & 2 != 0
}

/// Keys and values of a node.
fn entries(node: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let flags = le16(node, 32);
    let (is_root, fixed) = (flags & 1 != 0, flags & 4 != 0);
    let table = NODE_HEADER + usize::from(le16(node, 40));
    let keys = table + usize::from(le16(node, 42));
    // Values are placed backwards from the end.
    let values = node.len() - if is_root { TREE_INFO } else { 0 };
    let step = if fixed { 4 } else { 8 };
    let count = (le32(node, 36) as usize).min(node.len() / step);
    (0..count).filter_map(move |i| {
        let at = table + i * step;
        let field = |n: usize| usize::from(le16(node, at + n * 2));
        // Fixed sizes are only used by object maps: 16 bytes each.
        let (key, key_len, value, value_len) = if fixed {
            (field(0), 16, field(1), if is_leaf(node) { 16 } else { 8 })
        } else {
            (field(0), field(1), field(2), field(3))
        };
        let key = keys + key;
        let value = values.checked_sub(value)?;
        Some((
            node.get(key..key + key_len)?,
            node.get(value..value + value_len)?,
        ))
    })
}

enum Record {
    Inode(u64, Inode),
    Extent(u64, u64, Piece),
}

fn parse(key: &[u8], value: &[u8], block: u64) -> Option<Record> {
    let header = le64(key, 0);
    let (kind, id) = (header >> 60, header & (u64::MAX >> 4));
    match kind {
        3 if value.len() >= 92 => {
            let mut inode = Inode {
                name: String::new(),
                parent: le64(value, 0),
                data: le64(value, 8),
                size: 0,
                created: (le64(value, 16) / 1_000_000_000) as i64,
                modified: (le64(value, 24) / 1_000_000_000) as i64,
                is_folder: le16(value, 80) & 0o170_000 == 0o040_000,
            };
            // Optional fields: a table of types and sizes, then their data.
            let count = usize::from(le16(value, 92));
            let mut at = 96 + count * 4;
            for i in 0..count {
                let field = 96 + i * 4;
                let len = usize::from(le16(value, field + 2));
                let data = value.get(at..at + len)?;
                match value[field] {
                    4 => {
                        let name = data.strip_suffix(&[0]).unwrap_or(data);
                        inode.name = String::from_utf8_lossy(name).into_owned();
                    }
                    8 => inode.size = le64(data, 0),
                    _ => {}
                }
                at += len.next_multiple_of(8);
            }
            Some(Record::Inode(id, inode))
        }
        8 if key.len() >= 16 && value.len() >= 16 => {
            let start = le64(value, 8);
            let piece = Piece {
                // Block 0 holds the superblock, so it marks a hole.
                pos: (start != 0).then(|| start.saturating_mul(block)),
                len: le64(value, 0) & (u64::MAX >> 8),
            };
            Some(Record::Extent(id, le64(key, 8), piece))
        }
        _ => None,
    }
}
