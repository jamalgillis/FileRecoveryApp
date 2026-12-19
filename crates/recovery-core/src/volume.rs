//! Keeps output off the disk being recovered.

use std::{
    collections::BTreeSet,
    ffi::{CStr, CString},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use plist::{Dictionary, Value};

use crate::{Error, FileSource, Result};

/// Fails unless `destination` (which need not exist yet) is on a different
/// volume than `source`. Also fails when that cannot be determined.
///
/// APFS volumes that share a container share free space, so they count as one
/// volume. A mounted disk image also counts as the volume holding its file.
pub fn ensure_destination_allowed(source: &FileSource, destination: &Path) -> Result<()> {
    let unknown = |reason: String| Error::UnknownVolume {
        destination: destination.to_owned(),
        reason,
    };
    let folder = existing_ancestor(destination).map_err(unknown)?;
    let same = || Error::SameVolume {
        destination: destination.to_owned(),
    };

    let source_device = if source.is_device() {
        source.path().to_owned()
    } else {
        let dev = |p: &Path| {
            p.metadata()
                .map(|m| m.dev())
                .map_err(|e| unknown(e.to_string()))
        };
        if dev(source.path())? == dev(&folder)? {
            return Err(same());
        }
        mounted_device(source.path()).map_err(unknown)?
    };
    let target_device = mounted_device(&folder).map_err(unknown)?;

    let source_disks = match disk_id(&source_device) {
        // A network or other non-disk volume, already known to be another one.
        None => return Ok(()),
        Some(id) => physical_disks(&id).map_err(unknown)?,
    };
    let Some(target) = disk_id(&target_device) else {
        return Ok(());
    };
    if overlaps(&source_disks, &all_disks(&target).map_err(unknown)?) {
        return Err(same());
    }
    Ok(())
}

fn existing_ancestor(path: &Path) -> std::result::Result<PathBuf, String> {
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    for folder in path.ancestors() {
        // Not `exists()`: a dangling symlink must not be skipped over.
        if folder.symlink_metadata().is_ok() {
            let rest = path.strip_prefix(folder).unwrap_or(Path::new(""));
            if rest.components().any(|c| c == Component::ParentDir) {
                return Err("the path goes through a missing folder".into());
            }
            return folder.canonicalize().map_err(|e| e.to_string());
        }
    }
    Err("no such path".into())
}

/// What the volume holding `path` was mounted from, such as `/dev/disk3s5`.
fn mounted_device(path: &Path) -> std::result::Result<PathBuf, String> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: statfs is plain data that the call fills in, and f_mntfromname is
    // NUL-terminated.
    unsafe {
        let mut info: libc::statfs = std::mem::zeroed();
        if libc::statfs(c_path.as_ptr(), &mut info) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let name = CStr::from_ptr(info.f_mntfromname.as_ptr());
        Ok(PathBuf::from(name.to_string_lossy().into_owned()))
    }
}

/// `/dev/rdisk4s1` to `disk4s1`.
fn disk_id(device: &Path) -> Option<String> {
    let name = device.to_str()?.strip_prefix("/dev/")?;
    let name = name.strip_prefix('r').unwrap_or(name);
    name.starts_with("disk").then(|| name.to_owned())
}

/// The partitions behind `disk`: itself, or an APFS container's physical stores.
fn physical_disks(disk: &str) -> std::result::Result<BTreeSet<String>, String> {
    let info = plist_output("diskutil", &["info", "-plist", disk])?;
    for key in ["RAIDMaster", "RAIDSlice"] {
        if info.get(key).and_then(Value::as_boolean) == Some(true) {
            return Err(format!("{disk} is part of a RAID set"));
        }
    }
    let Some(stores) = info.get("APFSPhysicalStores") else {
        return Ok([disk.to_owned()].into());
    };
    let stores: BTreeSet<_> = stores
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_dictionary()?.get("APFSPhysicalStore")?.as_string())
        .map(str::to_owned)
        .collect();
    if stores.is_empty() {
        return Err(format!("{disk} has no physical store"));
    }
    Ok(stores)
}

/// `physical_disks`, plus those under the file of any attached disk image.
fn all_disks(disk: &str) -> std::result::Result<BTreeSet<String>, String> {
    let mut seen = BTreeSet::new();
    let mut queue: Vec<_> = physical_disks(disk)?.into_iter().collect();
    while let Some(disk) = queue.pop() {
        if !seen.insert(disk.clone()) {
            continue;
        }
        if let Some(file) = backing_file(&disk)?
            && let Some(below) = disk_id(&mounted_device(&file)?)
        {
            queue.extend(physical_disks(&below)?);
        }
    }
    Ok(seen)
}

fn backing_file(disk: &str) -> std::result::Result<Option<PathBuf>, String> {
    // The list can be incomplete while other images come and go.
    for _ in 0..4 {
        if let Ok(file) = find_backing_file(disk) {
            return Ok(file);
        }
        thread::sleep(Duration::from_millis(300));
    }
    find_backing_file(disk)
}

fn find_backing_file(disk: &str) -> std::result::Result<Option<PathBuf>, String> {
    let info = plist_output("hdiutil", &["info", "-plist"])?;
    let images = info.get("images").and_then(Value::as_array);
    for image in images
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
    {
        let entities = image.get("system-entities").and_then(Value::as_array);
        let attached = entities.into_iter().flatten().any(|e| {
            e.as_dictionary()
                .and_then(|e| e.get("dev-entry")?.as_string())
                .and_then(|d| disk_id(Path::new(d)))
                .is_some_and(|d| d == disk || whole_disk(&d) == whole_disk(disk))
        });
        if attached {
            let path = image.get("image-path").and_then(Value::as_string);
            // RAM disks have a "ram://" URL instead of a file.
            return Ok(path.filter(|p| p.starts_with('/')).map(PathBuf::from));
        }
    }
    let info = plist_output("diskutil", &["info", "-plist", disk])?;
    if info.get("BusProtocol").and_then(Value::as_string) == Some("Disk Image") {
        return Err(format!("cannot find the image file behind {disk}"));
    }
    Ok(None)
}

pub(crate) fn plist_output(tool: &str, args: &[&str]) -> std::result::Result<Dictionary, String> {
    let path = match tool {
        "diskutil" => "/usr/sbin/diskutil",
        _ => "/usr/bin/hdiutil",
    };
    let output = Command::new(path)
        .args(args)
        .output()
        .map_err(|e| format!("{tool}: {e}"))?;
    if !output.status.success() {
        return Err(format!("{tool} {} failed", args.join(" ")));
    }
    Value::from_reader_xml(&output.stdout[..])
        .map_err(|e| format!("{tool}: {e}"))?
        .into_dictionary()
        .ok_or_else(|| format!("{tool}: unexpected output"))
}

/// `disk4s1` to `disk4`.
fn whole_disk(disk: &str) -> &str {
    let prefix = "disk".len();
    match disk[prefix..].find('s') {
        Some(i) => &disk[..prefix + i],
        None => disk,
    }
}

/// Whether any disk is the same as, or a partition of, one on the other side.
fn overlaps(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    a.iter().any(|a| {
        b.iter()
            .any(|b| a == b || a == whole_disk(b) || b == whole_disk(a))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_covers_partitions_of_a_whole_disk_only() {
        let check = |a: &str, b: &str| overlaps(&[a.to_owned()].into(), &[b.to_owned()].into());
        assert!(check("disk4s1", "disk4s1"));
        assert!(check("disk4", "disk4s1"));
        assert!(check("disk4s1", "disk4"));
        assert!(!check("disk4s1", "disk4s2"));
        assert!(!check("disk4", "disk41s1"));
    }

    #[test]
    fn missing_folders_resolve_to_the_nearest_real_one() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        assert_eq!(existing_ancestor(&real.join("a/b")).unwrap(), real);
        assert!(existing_ancestor(&real.join("a/../../b")).is_err());

        let link = real.join("dangling");
        std::os::unix::fs::symlink("/nowhere/at/all", &link).unwrap();
        assert!(existing_ancestor(&link.join("out")).is_err());
    }
}
