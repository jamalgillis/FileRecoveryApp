//! macOS cannot create NTFS volumes, so `tests/ntfs.img.gz` was made with
//! ntfs-3g's `mkntfs` and library, which also deleted the files. The other
//! filesystems are tested end to end by the CLI, on images made by macOS.

use std::process::Command;

use crate::{
    BlockSource, CancelToken, Confidence, Control, FoundFile, default_signatures, found::Contents,
    scan, source::testing::MemSource,
};

fn ntfs() -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ntfs.img.gz");
    let out = Command::new("gunzip").args(["-c", path]).output().unwrap();
    assert!(out.status.success());
    out.stdout
}

fn named_files(source: &MemSource) -> Vec<FoundFile> {
    let mut control = Control {
        cancel: CancelToken::default(),
        on_progress: &mut |_| {},
    };
    let mut files = scan(source, &default_signatures(), &mut |_| {}, &mut control)
        .unwrap()
        .files;
    files.retain(|f| f.path.is_some());
    files
}

#[track_caller]
fn check_ntfs(source: &MemSource) {
    let files = named_files(source);
    let photo = include_bytes!("../../tests/fixtures/photo.jpg");
    let archive = include_bytes!("../../tests/fixtures/archive.zip");
    for (path, expected) in [
        ("Holiday Photos/2024/Beach day – été.jpg", &photo[..]),
        ("Holiday Photos/notes.txt", b"some plain notes\n"),
        ("fragmented.zip", archive),
    ] {
        let file = files
            .iter()
            .find(|f| f.path.as_deref() == Some(path))
            .unwrap_or_else(|| panic!("{path} is missing from {files:#?}"));
        assert_eq!(file.confidence, Confidence::High, "{path}");
        assert!(file.modified.is_some_and(|t| t > 1_700_000_000), "{path}");
        let contents = Contents::new(source, file).unwrap();
        let mut data = vec![0; contents.len() as usize];
        contents.read_exact_at(&mut data, 0).unwrap();
        assert!(data == expected, "{path} has the wrong contents");
    }
    assert_eq!(files.len(), 3, "{files:#?}");
}

#[test]
fn ntfs_files_come_back_with_names_folders_and_all_their_pieces() {
    check_ntfs(&MemSource::new(ntfs()));
}

#[test]
fn a_file_that_still_exists_on_ntfs_is_marked() {
    let mut control = Control {
        cancel: CancelToken::default(),
        on_progress: &mut |_| {},
    };
    let source = MemSource::new(ntfs());
    let report = scan(&source, &default_signatures(), &mut |_| {}, &mut control).unwrap();
    let existing: Vec<_> = report.files.iter().filter(|f| f.existing).collect();
    // It was written in turns with `fragmented.zip`, and kept.
    assert_eq!(existing.len(), 1, "{existing:#?}");
    assert_eq!(existing[0].offset, 974_848);
}

#[test]
fn volumes_are_found_through_either_kind_of_partition_table() {
    let volume = ntfs();
    const START: usize = 64;
    let last = START + volume.len() / 512 - 1;

    let mut disk = vec![0; START * 512];
    disk[510..512].copy_from_slice(&[0x55, 0xaa]);
    disk.extend(&volume);
    let mut mbr = disk.clone();
    mbr[446 + 4] = 7;
    mbr[446 + 8..446 + 12].copy_from_slice(&(START as u32).to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(volume.len() as u32 / 512).to_le_bytes());
    check_ntfs(&MemSource::new(mbr.clone()));
    // GRUB's starts with a jump, like a boot sector.
    mbr[..3].copy_from_slice(b"\xeb\x63\x90");
    check_ntfs(&MemSource::new(mbr.clone()));
    // The same place on a disk with 4096-byte sectors.
    mbr[446 + 8..446 + 12].copy_from_slice(&(START as u32 / 8).to_le_bytes());
    check_ntfs(&MemSource::new(mbr));

    let mut gpt = disk;
    gpt[446 + 4] = 0xee;
    gpt[512..520].copy_from_slice(b"EFI PART");
    gpt[512 + 72] = 2; // table's sector
    gpt[512 + 80] = 4; // entries
    gpt[512 + 84] = 128; // entry size
    gpt[1024] = 1; // type
    gpt[1024 + 32] = START as u8;
    gpt[1024 + 40..1024 + 48].copy_from_slice(&(last as u64).to_le_bytes());
    check_ntfs(&MemSource::new(gpt));
}

#[test]
fn damaged_metadata_never_panics_or_hangs() {
    let volume = ntfs();
    let mut x = 0x9e37_79b9_u32;
    let mut random = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for _ in 0..20 {
        let mut data = volume.clone();
        // The boot sector, then the file table.
        for (start, len) in [(0, 90), (4096 * 4, 70 * 1024)] {
            for _ in 0..3 {
                data[start + random() as usize % len] = random() as u8;
            }
        }
        named_files(&MemSource::new(data));
    }
}

/// A FAT32 volume with one-sector clusters, filled in by hand.
struct Fat32(Vec<u8>);

impl Fat32 {
    const CLUSTERS: usize = 140_000;
    const FAT_SECTORS: usize = Self::CLUSTERS / 128 + 1;

    fn new() -> Self {
        let heap = 32 + Self::FAT_SECTORS;
        let sectors = heap + Self::CLUSTERS;
        let mut data = vec![0; sectors * 512];
        data[..3].copy_from_slice(b"\xeb\x58\x90");
        data[11..17].copy_from_slice(&[0, 2, 1, 32, 0, 1]);
        data[32..36].copy_from_slice(&(sectors as u32).to_le_bytes());
        data[36..40].copy_from_slice(&(Self::FAT_SECTORS as u32).to_le_bytes());
        data[44] = 2;
        data[510..512].copy_from_slice(&[0x55, 0xaa]);
        let mut volume = Self(data);
        volume.put_fat(2);
        volume
    }

    fn put_fat(&mut self, cluster: usize) {
        self.0[32 * 512 + cluster * 4..][..4].copy_from_slice(&[0xff; 4]);
    }

    fn put(&mut self, cluster: usize, data: &[u8]) {
        let start = (32 + Self::FAT_SECTORS + cluster - 2) * 512;
        self.0[start..start + data.len()].copy_from_slice(data);
    }
}

fn fat_entry(name: &[u8; 11], attributes: u8, cluster: usize, size: usize) -> [u8; 32] {
    let mut entry = [0; 32];
    entry[..11].copy_from_slice(name);
    entry[11] = attributes;
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..].copy_from_slice(&(size as u32).to_le_bytes());
    entry
}

#[test]
fn a_deleted_fat32_folder_is_read_past_its_first_cluster() {
    let mut volume = Fat32::new();
    volume.put(2, &fat_entry(b"\xe5IG        ", 0x10, 3, 0));
    let mut folder = Vec::new();
    folder.extend(fat_entry(b".          ", 0x10, 3, 0));
    folder.extend(fat_entry(b"..         ", 0x10, 0, 0));
    for i in 0..30 {
        let short = format!("\u{1}ILE{i:02}  TXT").into_bytes();
        let mut short: [u8; 11] = short.try_into().unwrap();
        short[0] = b'F';
        let sum = short
            .iter()
            .fold(0u8, |s, b| s.rotate_right(1).wrapping_add(*b));
        short[0] = 0xe5;
        let mut long = [0xff; 32];
        long[0] = 0xe5;
        (long[11], long[12], long[13]) = (0x0f, 0, sum);
        long[26..28].fill(0);
        let name: Vec<u16> = format!("file {i:02}.txt\0").encode_utf16().collect();
        let places = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (at, unit) in places.into_iter().zip(name) {
            long[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        folder.extend(long);
        folder.extend(fat_entry(&short, 0x20, 100 + i, 5));
        volume.put(100 + i, b"hello");
    }
    // The next cluster starts with a long name.
    assert_eq!(folder[512 + 11], 0x0f);
    volume.put(3, &folder);

    let files = named_files(&MemSource::new(volume.0));
    let names: Vec<_> = files.iter().filter_map(|f| f.path.clone()).collect();
    let expected: Vec<_> = (0..30).map(|i| format!("_IG/file {i:02}.txt")).collect();
    assert_eq!(names, expected);
    assert!(files.iter().all(|f| f.confidence == Confidence::Medium));
}

#[test]
fn a_stale_fat32_entry_is_not_trusted() {
    let photo = include_bytes!("../../tests/fixtures/photo.jpg");
    let scan_all = |volume: Fat32| {
        let mut control = Control {
            cancel: CancelToken::default(),
            on_progress: &mut |_| {},
        };
        let source = MemSource::new(volume.0);
        scan(&source, &default_signatures(), &mut |_| {}, &mut control)
            .unwrap()
            .files
    };

    // Another file took the place of this one.
    let mut volume = Fat32::new();
    volume.put(2, &fat_entry(b"\xe5IDEO   MP4", 0x20, 50, photo.len() * 3));
    volume.put(50, photo);
    let files = scan_all(volume);
    assert_eq!(files.len(), 2, "{files:#?}");
    assert_eq!(files[0].confidence, Confidence::Low);
    assert_eq!(files[1].extension, "jpg");
    assert_eq!(files[1].size, photo.len() as u64);

    // Windows erased the upper half of cluster 70000.
    let mut volume = Fat32::new();
    volume.put(
        2,
        &[
            fat_entry(b"\xe5EPORT  TXT", 0x20, 70_000 - 65_536, 5),
            // Deleted by macOS, which keeps the number whole.
            fat_entry(b"\xe5THER   TXT", 0x20, 71_000, 5),
        ]
        .concat(),
    );
    volume.put(71_000, b"other");
    volume.put(70_000, b"right");
    volume.put(70_000 - 65_536, b"wrong");
    let files = scan_all(volume);
    assert_eq!(files[0].confidence, Confidence::Low);
    assert_eq!(files[1].confidence, Confidence::Medium);
}
