//! Runs the real tool against real filesystems. Everything happens on disk
//! images and RAM disks; no physical drive is opened.
#![cfg(target_os = "macos")]

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixtures() -> PathBuf {
    repo().join("crates/recovery-core/tests/fixtures")
}

fn sh(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn tool(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_recovery-cli"))
        .args(args)
        .output()
        .unwrap()
}

#[track_caller]
fn succeeds(args: &[&str]) -> String {
    let out = tool(args);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {errors}");
    String::from_utf8(out.stdout).unwrap()
}

#[track_caller]
fn refuses(args: &[&str]) {
    let out = tool(args);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{args:?} was allowed");
    assert!(errors.contains("same volume"), "{args:?}: {errors}");
}

/// An attached disk, detached on drop.
struct Disk(String);

impl Disk {
    fn attach(args: &[&str]) -> Self {
        let out = sh("hdiutil", &[&["attach", "-nomount"], args].concat());
        Self(out.split_whitespace().next().unwrap().to_owned())
    }

    /// A separate volume that exists only in memory.
    fn ram(filesystem: &str, name: &str) -> (Self, PathBuf) {
        let disk = Self::attach(&["ram://524288"]);
        let name = format!("{name}{}", std::process::id());
        sh("diskutil", &["erasevolume", filesystem, &name, &disk.0]);
        let folder = Path::new("/Volumes").join(name);
        assert!(folder.is_dir());
        (disk, folder)
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force", &self.0])
            .output();
    }
}

/// Files in folders, with a fixed date, and one that gets split into pieces.
fn make_tree(root: &Path) {
    let nested = root.join("Holiday Photos/2024");
    fs::create_dir_all(&nested).unwrap();
    for fixture in fs::read_dir(fixtures()).unwrap() {
        let fixture = fixture.unwrap().path();
        fs::copy(&fixture, root.join(fixture.file_name().unwrap())).unwrap();
    }
    let photo = nested.join("Beach day \u{2013} 1.jpg");
    fs::copy(fixtures().join("second.jpg"), &photo).unwrap();
    sh("touch", &["-t", "202403051011.12", photo.to_str().unwrap()]);
    fs::write(nested.join("../notes.txt"), "some plain notes\n").unwrap();

    let random = root.join("random.bin");
    let mut data = vec![0; 700_000];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").unwrap(), &mut data).unwrap();
    fs::write(&random, data).unwrap();
    let zip = root.join("fragmented.zip");
    sh(
        "zip",
        &["-qj0", zip.to_str().unwrap(), random.to_str().unwrap()],
    );
    fs::remove_file(random).unwrap();
}

fn files_in(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                files.push(path.strip_prefix(root).unwrap().to_owned());
            }
        }
    }
    files
}

fn results(list: &str) -> Vec<serde_json::Value> {
    serde_json::from_slice(&fs::read(list).unwrap()).unwrap()
}

/// Whether `found` is `original`. Deleting a file on FAT32 erases the first
/// letter of short names.
fn same_path(filesystem: &str, found: &Path, original: &Path) -> bool {
    let (found, original) = (found.to_str().unwrap(), original.to_str().unwrap());
    let (found, original) = (found.split('/'), original.split('/'));
    found.clone().count() == original.clone().count()
        && found.zip(original).all(|(f, o)| {
            let shortened = || f.strip_prefix('_') == Some(&o[1..]);
            f == o || (filesystem == "fat32" && shortened())
        })
}

/// Whether all the data of `tree` is in the image. APFS often overwrites some
/// of it while deleting, and then nothing could recover it.
fn still_holds(image: &Path, tree: &Path) -> bool {
    const BLOCK: usize = 4096;
    let image = fs::read(image).unwrap();
    let blocks: HashSet<&[u8]> = image.chunks(BLOCK).collect();
    files_in(tree).iter().all(|file| {
        let mut data = fs::read(tree.join(file)).unwrap();
        data.resize(data.len().next_multiple_of(BLOCK), 0);
        data.chunks(BLOCK).all(|block| blocks.contains(block))
    })
}

fn recovers_deleted_files(filesystem: &str) {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("disk.img");
    let image = image.to_str().unwrap();
    let tree = temp.path().join("tree");
    make_tree(&tree);
    let script = repo().join("scripts/make-test-image.sh");
    for attempt in 1.. {
        sh(
            script.to_str().unwrap(),
            &[filesystem, tree.to_str().unwrap(), image],
        );
        if filesystem != "apfs" || still_holds(Path::new(image), &tree) {
            break;
        }
        assert!(attempt < 20, "macOS keeps overwriting deleted files");
        fs::remove_file(image).unwrap();
    }
    let (_ram, other_volume) = Disk::ram("HFS+", &format!("rec-{filesystem}-"));
    let path = |name: &str| other_volume.join(name).to_str().unwrap().to_owned();

    // Image the disk through its device node, as with a real drive.
    let copy = path("copy.img");
    let disk = Disk::attach(&[
        "-readonly",
        "-imagekey",
        "diskimage-class=CRawDiskImage",
        image,
    ]);
    succeeds(&["image", &disk.0, &copy]);
    assert!(fs::read(&copy).unwrap() == fs::read(image).unwrap());

    // Recover from the device, the image, and a saved list.
    let list = path("list.json");
    fs::write(&list, succeeds(&["scan", "--json", image])).unwrap();
    let paths: Vec<_> = results(&list)
        .iter()
        .filter_map(|f| f["path"].as_str().map(PathBuf::from))
        .collect();
    let gone = Path::new("Renamed to a longer name and still here/gone.txt");
    assert!(
        paths.iter().any(|p| same_path(filesystem, p, gone)),
        "{filesystem}: {paths:#?}"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with("still here.txt")),
        "{filesystem}: a file that still exists is in {paths:#?}"
    );
    // A photo that was never deleted is left out unless asked for.
    let photo = fs::metadata(tree.join("photo.jpg")).unwrap().len();
    let existing = |list: &str| {
        let is_photo = |f: &serde_json::Value| f["existing"] == true && f["size"] == photo;
        results(list).iter().filter(|f| is_photo(f)).count()
    };
    assert_eq!(existing(&list), 0, "{filesystem}");
    let full_list = path("full.json");
    fs::write(
        &full_list,
        succeeds(&["scan", "--json", "--existing", image]),
    )
    .unwrap();
    assert_eq!(existing(&full_list), 1, "{filesystem}");
    for (folder, args) in [
        ("device", vec![disk.0.as_str()]),
        ("image", vec![image]),
        ("list", vec![image, "--results", &list]),
    ] {
        let folder = path(folder);
        succeeds(
            &[
                &["recover", "--to", &folder, "--min-confidence", "medium"],
                &args[..],
            ]
            .concat(),
        );
        let folder = Path::new(&folder);
        let recovered = files_in(folder);
        for original in files_in(&tree) {
            let found = recovered
                .iter()
                .find(|f| same_path(filesystem, f, &original))
                .unwrap_or_else(|| panic!("{original:?} is not in {recovered:#?}"));
            let (found, original) = (folder.join(found), tree.join(original));
            assert!(
                fs::read(&found).unwrap() == fs::read(&original).unwrap(),
                "{filesystem}: {found:?} has the wrong contents"
            );
            if original.to_str().unwrap().contains("Beach day") {
                let date = |p: &Path| p.metadata().unwrap().modified().unwrap();
                assert_eq!(date(&found), date(&original), "{filesystem}");
            }
        }
    }

    // Nothing may be written next to the source, and no folder left behind.
    let beside = temp.path().join("out");
    refuses(&["recover", image, "--to", beside.to_str().unwrap()]);
    refuses(&["image", image, beside.to_str().unwrap()]);
    assert!(!beside.exists());
}

#[test]
fn recovers_deleted_files_from_fat32() {
    recovers_deleted_files("fat32");
}

#[test]
fn recovers_deleted_files_from_exfat() {
    recovers_deleted_files("exfat");
}

#[test]
fn recovers_deleted_files_from_hfs_plus() {
    recovers_deleted_files("hfs");
}

#[test]
fn recovers_deleted_files_from_apfs() {
    recovers_deleted_files("apfs");
}

#[test]
fn a_name_the_destination_rejects_does_not_stop_the_others() {
    let image = fixtures().join("photo.jpg");
    let image = image.to_str().unwrap();
    let size = fs::metadata(image).unwrap().len();
    let (_ram, folder) = Disk::ram("APFS", "names-");
    let file = |path: &str, size: u64| {
        serde_json::json!({
            "offset": 0, "size": size, "extension": "jpg", "confidence": "high", "path": path,
        })
    };
    let deep = format!("{}/été.jpg", ["a long folder name"; 60].join("/"));
    let list = folder.join("list.json");
    let files = [
        file("a.jpg", size),
        // Not a character, as found in damaged records.
        file("folder/b\u{378}.jpg", size),
        file(&deep, size),
        file("too large.jpg", size + 1),
        file("c.jpg", size),
    ];
    fs::write(&list, serde_json::to_vec(&files).unwrap()).unwrap();
    let out = folder.join("out");
    let run = tool(&[
        "recover",
        image,
        "--to",
        out.to_str().unwrap(),
        "--results",
        list.to_str().unwrap(),
    ]);
    let errors = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "{errors}");
    assert!(errors.contains("too large.jpg"), "{errors}");
    assert!(errors.contains("Recovered 4 files"), "{errors}");
    let mut saved = files_in(&out);
    saved.sort();
    assert_eq!(
        saved,
        ["a.jpg", "b_.jpg", "c.jpg", "été.jpg"].map(PathBuf::from)
    );
    for name in saved {
        assert!(fs::read(out.join(name)).unwrap() == fs::read(image).unwrap());
    }
}

#[test]
fn never_writes_to_the_disk_being_read() {
    for filesystem in ["HFS+", "APFS"] {
        let (disk, folder) = Disk::ram(filesystem, "guard-");
        let out = folder.join("out");
        let out = out.to_str().unwrap();
        let volume = sh("diskutil", &["info", folder.to_str().unwrap()]);
        let volume = volume
            .lines()
            .find_map(|l| l.trim().strip_prefix("Device Node:"))
            .unwrap()
            .trim();
        for source in [disk.0.as_str(), volume] {
            refuses(&["image", source, out]);
            refuses(&["recover", source, "--to", out]);
        }

        // A disk image stored on the source is the source too.
        let inner = folder.join("inner.dmg");
        let inner = inner.to_str().unwrap();
        sh(
            "hdiutil",
            &[
                "create", "-size", "8m", "-fs", "HFS+", "-volname", "x", inner,
            ],
        );
        let mount = tempfile::tempdir().unwrap();
        let mount = mount.path().to_str().unwrap();
        let attached = sh(
            "hdiutil",
            &["attach", "-nobrowse", "-mountpoint", mount, inner],
        );
        let _inner = Disk(attached.split_whitespace().next().unwrap().to_owned());
        refuses(&["image", &disk.0, &format!("{mount}/out.img")]);
    }
}
