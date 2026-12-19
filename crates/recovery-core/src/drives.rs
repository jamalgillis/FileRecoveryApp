//! Lists the attached drives. This asks macOS, and opens no drive.

use std::{io, path::PathBuf};

use plist::{Dictionary, Value};

use crate::{Error, Result, volume::plist_output};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    /// Such as `/dev/disk4`.
    pub device: PathBuf,
    pub name: String,
    pub size: u64,
    pub internal: bool,
}

/// Attached drives, external ones first. Includes mounted disk images.
pub fn drives() -> Result<Vec<Drive>> {
    let list = plist_output("diskutil", &["list", "-plist"])
        .map_err(|e| Error::io("cannot list drives")(io::Error::other(e)))?;
    let disks = list.get("AllDisksAndPartitions").and_then(Value::as_array);
    let mut drives: Vec<Drive> = disks
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
        .filter_map(|disk| {
            let id = disk.get("DeviceIdentifier")?.as_string()?;
            // Without details, such as when it was just unplugged, leave it out.
            drive(
                disk,
                &plist_output("diskutil", &["info", "-plist", id]).ok()?,
            )
        })
        .collect();
    drives.sort_by_key(|d| d.internal);
    Ok(drives)
}

/// `None` for APFS containers, whose contents are on another disk in the list.
fn drive(disk: &Dictionary, info: &Dictionary) -> Option<Drive> {
    if disk.contains_key("APFSPhysicalStores") {
        return None;
    }
    let id = disk.get("DeviceIdentifier")?.as_string()?;
    let partitions = disk.get("Partitions").and_then(Value::as_array);
    let volumes: Vec<&str> = partitions
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
        // A disk without partitions has the volume itself.
        .chain([disk])
        .filter_map(|p| p.get("VolumeName")?.as_string())
        .filter(|n| !n.is_empty() && *n != "EFI")
        .collect();
    let model = info.get("MediaName").and_then(Value::as_string);
    let name = match &volumes[..] {
        [] => model.filter(|n| !n.is_empty()).unwrap_or(id).to_owned(),
        _ => volumes.join(", "),
    };
    Some(Drive {
        device: format!("/dev/{id}").into(),
        name,
        size: disk.get("Size")?.as_unsigned_integer()?,
        internal: info.get("Internal").and_then(Value::as_boolean) == Some(true),
    })
}
