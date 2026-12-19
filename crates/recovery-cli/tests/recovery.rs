//! Runs the real tool against real filesystems. Everything happens on disk
//! images and RAM disks; no physical drive is opened.
#![cfg(target_os = "macos")]

use std::{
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

fn recovers_deleted_files(filesystem: &str) {
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("disk.img");
    let image = image.to_str().unwrap();
    sh(
        repo().join("scripts/make-test-image.sh").to_str().unwrap(),
        &[filesystem, fixtures().to_str().unwrap(), image],
    );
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
    for (folder, args) in [
        ("device", vec![disk.0.as_str()]),
        ("image", vec![image]),
        ("list", vec![image, "--results", &list]),
    ] {
        let folder = path(folder);
        succeeds(
            &[
                &["recover", "--to", &folder, "--min-confidence", "high"],
                &args[..],
            ]
            .concat(),
        );
        let recovered: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| (p.extension().unwrap().to_owned(), fs::read(&p).unwrap()))
            .collect();
        for fixture in fs::read_dir(fixtures()).unwrap() {
            let fixture = fixture.unwrap().path();
            let expected = (
                fixture.extension().unwrap().to_owned(),
                fs::read(&fixture).unwrap(),
            );
            assert!(
                recovered.contains(&expected),
                "{filesystem}: {} was not recovered from {folder}",
                fixture.display()
            );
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
