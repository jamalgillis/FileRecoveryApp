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
