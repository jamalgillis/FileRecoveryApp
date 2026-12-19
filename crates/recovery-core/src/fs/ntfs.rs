//! NTFS. Deleting a file clears the "in use" flag of its record in the master
//! file table, which otherwise stays whole until it is reused.

use super::*;

const FILE_NAME: u32 = 0x30;
const ATTRIBUTE_LIST: u32 = 0x20;
const DATA: u32 = 0x80;
const END: u32 = 0xffff_ffff;

const ROOT: u64 = 5;
const BITMAP: u64 = 6;
/// Records below this are the filesystem's own.
const FIRST_USER_RECORD: u64 = 24;

/// Bounds what one damaged attribute can make us read.
const MAX_LIST: u64 = 1 << 20;

struct Layout {
    cluster: u64,
    record: u64,
    mft: Vec<Piece>,
}

/// A record's number and reuse count.
type Reference = (u64, u16);

pub(super) fn deleted_files(volume: &mut Volume, boot: &[u8]) -> Result<Vec<FoundFile>> {
    let Some(layout) = layout(volume, boot)? else {
        return Ok(vec![]);
    };
    let bitmap = match read_record(volume, &layout, BITMAP)? {
        Some(record) => match data(volume, &layout, BITMAP, &record)? {
            Some(Data::Outside { pieces, .. }) => pieces,
            _ => vec![],
        },
        None => vec![],
    };

    let size = layout.mft.iter().map(|p| p.len).sum::<u64>();
    let records = size.min(volume.len()) / layout.record;
    let mut folders: Folders<u64> = HashMap::new();
    let mut versions = HashMap::new();
    let mut files = Vec::new();
    for number in 0..records {
        let Some(record) = read_record(volume, &layout, number)? else {
            continue;
        };
        let (flags, sequence) = (le16(&record, 22), le16(&record, 16));
        let (in_use, is_folder) = (flags & 1 != 0, flags & 2 != 0);
        // Files are only interesting once deleted; extra records never are.
        let is_extra = le64(&record, 32) != 0;
        if is_extra || (in_use && !is_folder) {
            continue;
        }
        let Some(name) = name(volume, &layout, number, &record)? else {
            continue;
        };
        if is_folder {
            folders.insert(number, (name.name, name.parent.0));
            versions.insert(number, (in_use, sequence, name.parent));
        } else if number >= FIRST_USER_RECORD {
            let Some(data) = data(volume, &layout, number, &record)? else {
                continue;
            };
            files.push((name, data));
        }
    }

    // Deleting a folder raises its count, so a file's link to it is one behind.
    let same_folder = |(number, sequence): Reference| {
        versions.get(&number).is_some_and(|(in_use, current, _)| {
            *current == sequence || (!in_use && *current == sequence.wrapping_add(1))
        })
    };
    let mut found = Vec::new();
    for (name, data) in files {
        let path = path_to(
            name.name,
            name.parent,
            |p| p.0 == ROOT,
            |p| {
                let (name, _) = folders.get(&p.0).filter(|_| same_folder(p))?;
                Some((name.clone(), versions[&p.0].2))
            },
        );
        found.extend(match data {
            Data::Inside { offset, contents } => Some(FoundFile {
                offset: volume.start + offset,
                size: contents.len() as u64,
                inline: Some(contents),
                ..named(path, name.created, name.modified, Confidence::High)
            }),
            Data::Outside { pieces, size } => {
                let mut confidence = Confidence::Medium;
                'check: for piece in &pieces {
                    let Some(pos) = piece.pos else { continue };
                    if pos.saturating_add(piece.len) > volume.len() {
                        break; // `found` cuts the file short here.
                    }
                    for i in 0..piece.len.div_ceil(layout.cluster) {
                        if volume.bit(&bitmap, pos / layout.cluster + i, false)? {
                            confidence = Confidence::Low;
                            break 'check;
                        }
                    }
                }
                volume.found(Deleted {
                    path,
                    size,
                    created: name.created,
                    modified: name.modified,
                    pieces,
                    confidence,
                })
            }
        });
    }
    volume.used = Some(UsedMap::Bits {
        pieces: bitmap,
        first: 0,
        unit: layout.cluster,
        msb_first: false,
    });
    Ok(found)
}

fn layout(volume: &mut Volume, boot: &[u8]) -> Result<Option<Layout>> {
    let sector = u64::from(le16(boot, 11));
    // Large clusters are stored as a negative power of two.
    let per_cluster = match boot.get(13).copied().unwrap_or(0) {
        n @ 0..=0x80 => u64::from(n),
        n => 1 << (n.wrapping_neg() & 31),
    };
    let cluster = sector * per_cluster;
    let record = match boot.get(64).map_or(0, |b| *b as i8) {
        n @ 0.. => n as u64 * cluster,
        n => 1 << (n.unsigned_abs() & 31),
    };
    let valid = matches!(sector, 512 | 1024 | 2048 | 4096)
        && cluster.is_power_of_two()
        && cluster <= 2 << 20
        && matches!(record, 1024 | 2048 | 4096);
    if !valid {
        return Ok(None);
    }
    // The table describes itself in its first record, which has to be found
    // without it. Its mirror has a copy.
    for lcn in [le64(boot, 48), le64(boot, 56)] {
        let Some(pos) = lcn.checked_mul(cluster).filter(|p| *p < volume.len()) else {
            continue;
        };
        let mut layout = Layout {
            cluster,
            record,
            mft: vec![Piece {
                pos: Some(pos),
                len: 4 * record,
            }],
        };
        let Some(first) = read_record(volume, &layout, 0)? else {
            continue;
        };
        // Start with the runs in the record itself: any further ones are in
        // records that these cover.
        let mut runs = Vec::new();
        add_runs(&layout, &first, &mut runs);
        if let Some(pieces) = in_order(runs, layout.cluster) {
            layout.mft = pieces;
            if let Some(Data::Outside { pieces, .. }) = data(volume, &layout, 0, &first)? {
                layout.mft = pieces;
            }
            return Ok(Some(layout));
        }
    }
    Ok(None)
}

/// A valid record with its sector ends restored.
fn read_record(volume: &mut Volume, layout: &Layout, number: u64) -> Result<Option<Vec<u8>>> {
    let Some(pos) = number.checked_mul(layout.record) else {
        return Ok(None);
    };
    let mut record = volume.bytes_in(&layout.mft, pos, layout.record)?;
    if record.len() as u64 != layout.record || !record.starts_with(b"FILE") {
        return Ok(None);
    }
    // The last two bytes of each sector were swapped for a check value.
    let array = usize::from(le16(&record, 4));
    let check = le16(&record, array);
    for (i, end) in (510..record.len()).step_by(512).enumerate() {
        let saved = le16(&record, array + 2 + i * 2);
        if le16(&record, end) != check {
            return Ok(None);
        }
        record[end..end + 2].copy_from_slice(&saved.to_le_bytes());
    }
    Ok(Some(record))
}

/// Attributes as their type and bytes.
fn attributes(record: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let used = (le32(record, 24) as usize).min(record.len());
    let mut at = usize::from(le16(record, 20));
    std::iter::from_fn(move || {
        let kind = le32(record, at);
        let len = le32(record, at + 4) as usize;
        if at >= used || kind == END || len < 24 || len > used - at {
            return None;
        }
        let attribute = &record[at..at + len];
        at += len;
        Some((kind, attribute))
    })
}

fn is_resident(attribute: &[u8]) -> bool {
    attribute[8] == 0
}

/// The value of a resident attribute, and where it starts in the attribute.
fn value(attribute: &[u8]) -> Option<(usize, &[u8])> {
    let (len, at) = (le32(attribute, 16) as usize, le16(attribute, 20).into());
    Some((at, attribute.get(at..at.checked_add(len)?)?))
}

/// The base record, then those that hold the rest of its attributes.
fn all_records(
    volume: &mut Volume,
    layout: &Layout,
    number: u64,
    base: &[u8],
) -> Result<Vec<Vec<u8>>> {
    let mut records = vec![base.to_vec()];
    let Some((_, list)) = attributes(base).find(|(kind, _)| *kind == ATTRIBUTE_LIST) else {
        return Ok(records);
    };
    let list = if is_resident(list) {
        value(list).map_or(vec![], |(_, v)| v.to_vec())
    } else {
        let mut pieces = Vec::new();
        decode_runs(layout, list, &mut pieces);
        let size = le64(list, 48).min(MAX_LIST);
        match in_order(pieces, layout.cluster) {
            Some(pieces) => volume.bytes_in(&pieces, 0, size)?,
            None => vec![],
        }
    };
    let mut seen = vec![number];
    let mut at = 0;
    while at + 26 <= list.len() {
        let extra = le64(&list, at + 16) & 0xffff_ffff_ffff;
        if !seen.contains(&extra) && seen.len() < 4096 {
            seen.push(extra);
            if let Some(record) = read_record(volume, layout, extra)? {
                let owner = le64(&record, 32) & 0xffff_ffff_ffff;
                if owner == number {
                    records.push(record);
                }
            }
        }
        let len = usize::from(le16(&list, at + 4));
        if len == 0 {
            break;
        }
        at += len;
    }
    Ok(records)
}

struct Name {
    name: String,
    parent: Reference,
    created: Option<i64>,
    modified: Option<i64>,
}

fn name(volume: &mut Volume, layout: &Layout, number: u64, record: &[u8]) -> Result<Option<Name>> {
    let mut best: Option<Name> = None;
    let mut times = (None, None);
    for record in all_records(volume, layout, number, record)? {
        for (kind, attribute) in attributes(&record) {
            if !is_resident(attribute) {
                continue;
            }
            let Some((_, value)) = value(attribute) else {
                continue;
            };
            match kind {
                // Dates in the name are often stale; these are the real ones.
                0x10 => times = (time(le64(value, 0)), time(le64(value, 8))),
                FILE_NAME if value.len() > 66 => {
                    let is_dos = value[65] == 2;
                    if best.is_some() && is_dos {
                        continue;
                    }
                    let parent = le64(value, 0);
                    best = Some(Name {
                        name: utf16(value, 66, value[64].into(), u16::from_le_bytes),
                        parent: (parent & 0xffff_ffff_ffff, (parent >> 48) as u16),
                        created: None,
                        modified: None,
                    });
                }
                _ => {}
            }
        }
    }
    Ok(best.map(|name| Name {
        created: times.0,
        modified: times.1,
        ..name
    }))
}

/// From 100 ns units since 1601.
fn time(ticks: u64) -> Option<i64> {
    (ticks != 0).then(|| (ticks / 10_000_000) as i64 - 11_644_473_600)
}

enum Data {
    Inside { offset: u64, contents: Vec<u8> },
    Outside { pieces: Vec<Piece>, size: u64 },
}

/// The file's main contents. `None` if it has none, or if they are compressed
/// or encrypted, which is not supported.
fn data(volume: &mut Volume, layout: &Layout, number: u64, base: &[u8]) -> Result<Option<Data>> {
    let mut runs = Vec::new();
    let mut sizes = None;
    for record in all_records(volume, layout, number, base)? {
        for (_, attribute) in main_data(&record) {
            if is_resident(attribute) {
                return Ok(value(attribute)
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(_, v)| {
                        let pos = volume_pos(layout, number).unwrap_or(0);
                        Data::Inside {
                            offset: pos,
                            contents: v.to_vec(),
                        }
                    }));
            }
            let compressed_or_encrypted = le16(attribute, 12) & 0x40ff != 0;
            if compressed_or_encrypted {
                return Ok(None);
            }
            if le64(attribute, 16) == 0 {
                sizes = Some((le64(attribute, 48), le64(attribute, 56)));
            }
        }
        add_runs(layout, &record, &mut runs);
    }
    let (Some((size, written)), Some(pieces)) = (sizes, in_order(runs, layout.cluster)) else {
        return Ok(None);
    };
    Ok((size > 0).then(|| Data::Outside {
        pieces: exfat::written_part(&pieces, written, size),
        size,
    }))
}

/// The unnamed data attributes; named ones are alternate streams.
fn main_data(record: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    attributes(record).filter(|(kind, a)| *kind == DATA && a[9] == 0)
}

fn volume_pos(layout: &Layout, number: u64) -> Option<u64> {
    let mut pos = number * layout.record;
    for piece in &layout.mft {
        if pos < piece.len {
            return piece.pos?.checked_add(pos);
        }
        pos -= piece.len;
    }
    None
}

/// Runs with the cluster in the file where they start.
type Runs = Vec<(u64, Vec<Piece>)>;

fn add_runs(layout: &Layout, record: &[u8], runs: &mut Runs) {
    for (_, attribute) in main_data(record) {
        if !is_resident(attribute) {
            decode_runs(layout, attribute, runs);
        }
    }
}

fn decode_runs(layout: &Layout, attribute: &[u8], runs: &mut Runs) {
    let mut pieces = Vec::new();
    let mut at = usize::from(le16(attribute, 32));
    let mut lcn = 0i64;
    while let Some(head) = attribute.get(at).copied().filter(|h| *h != 0) {
        let (len_bytes, lcn_bytes) = (usize::from(head & 15), usize::from(head >> 4));
        let number = |at: usize, len: usize| {
            let bytes = attribute.get(at..at + len)?;
            if len > 8 {
                return None;
            }
            let negative = bytes.last().is_some_and(|b| b & 0x80 != 0);
            let mut full = [if negative { 0xff } else { 0 }; 8];
            full[..len].copy_from_slice(bytes);
            Some(i64::from_le_bytes(full))
        };
        let (Some(count), Some(delta)) = (
            number(at + 1, len_bytes),
            number(at + 1 + len_bytes, lcn_bytes),
        ) else {
            break;
        };
        at += 1 + len_bytes + lcn_bytes;
        lcn = lcn.wrapping_add(delta);
        let Some(len) = u64::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(layout.cluster))
        else {
            break;
        };
        let pos = u64::try_from(lcn)
            .ok()
            .and_then(|l| l.checked_mul(layout.cluster));
        if lcn_bytes > 0 && pos.is_none() {
            break;
        }
        pieces.push(Piece {
            pos: pos.filter(|_| lcn_bytes > 0),
            len,
        });
    }
    runs.push((le64(attribute, 16), pieces));
}

/// Joins runs, which must start at 0, up to the first one missing.
fn in_order(mut runs: Runs, cluster: u64) -> Option<Vec<Piece>> {
    runs.sort_by_key(|(start, _)| *start);
    let mut pieces = Vec::new();
    let mut covered = 0u64;
    for (start, run) in runs {
        if start.checked_mul(cluster) != Some(covered) {
            break;
        }
        for piece in &run {
            covered = covered.checked_add(piece.len)?;
        }
        pieces.extend(run);
    }
    (!pieces.is_empty()).then_some(pieces)
}
