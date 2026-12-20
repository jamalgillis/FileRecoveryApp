//! Somewhere to put a file so that macOS can show it, without writing it to
//! any drive: a disk that only exists in memory.

use std::{
    io::{self, BufRead, BufReader},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
};

/// Prints the folder once the disk is ready, then removes the disk when its
/// input closes. That also happens if this app quits or crashes. Detaching
/// fails while the disk is mounted, even with -force.
const SCRIPT: &str = r#"
PATH=/usr/bin:/bin:/usr/sbin:/sbin
disk= folder=
cleanup() {
    set +e
    [ -z "$folder" ] || umount -f "$folder"
    [ -z "$disk" ] || hdiutil detach -force "$disk"
    [ -z "$folder" ] || rmdir "$folder"
}
trap cleanup EXIT
# If the app is gone before the disk is ready, fail and clean up instead.
trap '' PIPE
exec 3>&1 >/dev/null 2>&1
set -e
disk=$(hdiutil attach -nomount "ram://$1" </dev/null | awk 'NR == 1 { print $1 }')
# Only ever format a disk that was attached just now.
case $disk in /dev/disk[0-9]*) ;; *) disk=; exit 1 ;; esac
newfs_hfs -v Preview "$disk"
folder=$(mktemp -d)
mount -t hfs -o nobrowse,nodev,nosuid,noexec "$disk" "$folder"
echo "$folder" >&3
exec 3>&-
read -r _ || true
"#;

/// Dropping it removes the disk and everything on it.
pub struct MemoryDisk {
    folder: PathBuf,
    script: Option<Child>,
}

impl MemoryDisk {
    /// A disk with room for a file of `size` bytes. Takes a moment.
    pub fn new(size: u64) -> io::Result<Self> {
        // The filesystem needs some room itself.
        let sectors = (size + size / 50 + (16 << 20)).div_ceil(512);
        let mut script = Command::new("/bin/sh")
            .args(["-c", SCRIPT, "sh", &sectors.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Ctrl-C in a terminal must not stop it from cleaning up.
            .process_group(0)
            .spawn()?;
        let mut folder = String::new();
        let output = script.stdout.take().expect("stdout is piped");
        let read = BufReader::new(output).read_line(&mut folder);
        let disk = Self {
            folder: folder.trim_end().into(),
            script: Some(script),
        };
        read?;
        if folder.is_empty() {
            return Err(io::Error::other("cannot make a disk in memory"));
        }
        Ok(disk)
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }
}

impl Drop for MemoryDisk {
    fn drop(&mut self) {
        if let Some(mut script) = self.script.take() {
            // Closes its input, then waits, which takes too long for the UI.
            thread::spawn(move || script.wait());
        }
    }
}

#[cfg(test)]
mod tests {
    // GPUI has a `test` of its own.
    use std::{fs, os::unix::fs::MetadataExt, prelude::v1::test, time::Duration};

    use super::*;

    #[test]
    fn holds_a_file_and_leaves_nothing_behind() {
        let size = 40 << 20;
        let disk = MemoryDisk::new(size).unwrap();
        let folder = disk.folder().to_owned();
        let device = |p: &Path| p.metadata().unwrap().dev();
        assert_ne!(device(&folder), device(folder.parent().unwrap()));
        fs::write(folder.join("file"), vec![1; size as usize]).unwrap();

        // Even while the file is in use.
        let open = fs::File::open(folder.join("file")).unwrap();
        drop(disk);
        for _ in 0..100 {
            if !folder.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(!folder.exists());
        drop(open);
    }
}
