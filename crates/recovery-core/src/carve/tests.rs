use super::*;
use crate::{CancelToken, Error, source::testing::MemSource};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../tests/fixtures/", $name)).to_vec()
    };
}

/// Every fixture, with the extension it should be found as.
fn fixtures() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("jpg", fixture!("photo.jpg")),
        ("jpg", fixture!("second.jpg")),
        ("png", fixture!("image.png")),
        ("gif", fixture!("anim.gif")),
        ("pdf", fixture!("document.pdf")),
        ("zip", fixture!("archive.zip")),
        ("docx", fixture!("document.docx")),
        ("xlsx", fixture!("sheet.xlsx")),
        ("pptx", fixture!("deck.pptx")),
        ("mp4", fixture!("clip.mp4")),
        ("mov", fixture!("clip.mov")),
        ("mp3", fixture!("tone.mp3")),
    ]
}

fn scan_source(source: &MemSource) -> ScanReport {
    scan(
        source,
        &default_signatures(),
        &mut |_| {},
        &mut Control {
            cancel: CancelToken::default(),
            on_progress: &mut |_| {},
        },
    )
    .unwrap()
}

fn scan_bytes(data: Vec<u8>) -> Vec<FoundFile> {
    scan_source(&MemSource::new(data)).files
}

/// Lays files out on sector boundaries, with nothing else in between.
fn pack(files: &[Vec<u8>]) -> Vec<u8> {
    let mut disk = vec![];
    for file in files {
        disk.extend(file);
        disk.resize(disk.len().next_multiple_of(512), 0);
    }
    disk
}

/// Data that looks like leftovers from other files.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
fn back_to_back_files_are_found_exactly() {
    let fixtures = fixtures();
    let files: Vec<_> = fixtures.iter().map(|(_, data)| data.clone()).collect();
    let mut offset = 0;
    let expected: Vec<_> = fixtures
        .iter()
        .map(|(extension, data)| {
            let file = FoundFile {
                offset,
                size: data.len() as u64,
                extension: (*extension).to_owned(),
                confidence: Confidence::High,
            };
            offset = (offset + file.size).next_multiple_of(512);
            file
        })
        .collect();
    assert_eq!(scan_bytes(pack(&files)), expected);
}

#[test]
fn files_cut_off_by_other_data_are_never_reported_as_whole() {
    for (extension, data) in fixtures() {
        let mut disk = data[..data.len() / 2 / 512 * 512].to_vec();
        disk.extend(noise(64 * 1024));
        for file in scan_bytes(disk) {
            assert!(file.confidence < Confidence::High, "{extension}: {file:?}");
        }
    }
}

#[test]
fn a_file_after_a_damaged_one_is_still_found() {
    for (extension, data) in fixtures() {
        let mut disk = data[..data.len() / 2 / 512 * 512].to_vec();
        let at = disk.len() as u64;
        disk.extend(&data);
        let found = scan_bytes(disk);
        assert!(
            found.iter().any(|f| f.offset == at
                && f.size == data.len() as u64
                && f.confidence == Confidence::High),
            "{extension}: {found:?}"
        );
    }
}

#[test]
fn noise_and_bare_magic_numbers_are_not_files() {
    assert_eq!(scan_bytes(noise(8 << 20)), []);
    for signature in default_signatures() {
        for (at, magic) in signature.magics {
            for fill in [0, 0xff] {
                let mut disk = vec![fill; 4096];
                disk[*at..at + magic.len()].copy_from_slice(magic);
                assert_eq!(scan_bytes(disk), [], "{} {magic:x?}", signature.name);
            }
        }
    }
}

#[test]
fn a_pdf_with_a_later_revision_is_kept_whole() {
    let mut pdf = fixture!("document.pdf");
    let xref = pdf.len() + b"9 0 obj\n<<>>\nendobj\n".len();
    pdf.extend(b"9 0 obj\n<<>>\nendobj\nxref\n0 0\ntrailer\n<<>>\nstartxref\n");
    pdf.extend(format!("{xref}\n%%EOF\n").bytes());
    let found = scan_bytes(pack(&[pdf.clone(), fixture!("document.pdf")]));
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].size, pdf.len() as u64);
    assert_eq!(found[0].confidence, Confidence::High);
}

#[test]
fn unreadable_sectors_do_not_stop_a_scan() {
    let photo = fixture!("photo.jpg");
    let mut source = MemSource::new(pack(&[photo.clone(), photo.clone(), photo]));
    source.bad_sectors = vec![22];
    let report = scan_source(&source);
    assert_eq!(
        report.bad,
        [BadRange {
            offset: 22 * 512,
            len: 512
        }]
    );
    let found: Vec<_> = report
        .files
        .iter()
        .map(|f| (f.offset / 512, f.confidence))
        .collect();
    assert_eq!(
        found,
        [
            (0, Confidence::High),
            (19, Confidence::Low),
            (38, Confidence::High)
        ]
    );
}

#[test]
fn a_scan_can_be_cancelled() {
    let cancel = CancelToken::default();
    cancel.cancel();
    let result = scan(
        &MemSource::new(vec![0; 4096]),
        &default_signatures(),
        &mut |_| {},
        &mut Control {
            cancel,
            on_progress: &mut |_| {},
        },
    );
    assert!(matches!(result, Err(Error::Cancelled)));
}

#[test]
fn searches_match_across_block_edges() {
    let mut data = vec![0; 600 * 1024];
    let at = 256 * 1024 - 2;
    data[at..at + 5].copy_from_slice(b"%%EOF");
    let source = MemSource::new(data);
    let mut reader = Reader::new(&source, CancelToken::default());
    let at = at as u64;
    assert_eq!(reader.find(b"%%EOF", 0, u64::MAX).unwrap(), Some(at));
    assert_eq!(reader.find(b"%%EOF", 0, at).unwrap(), None);
    assert_eq!(reader.find(b"%%EOF", at + 1, u64::MAX).unwrap(), None);
}
