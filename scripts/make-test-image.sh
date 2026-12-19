#!/bin/bash
# Makes a raw disk image of a volume on which everything in a folder was saved
# and then deleted. Needs no root access.
#
# It also leaves fragmented.zip, if given, in several pieces, and a renamed
# folder that still exists, from which only gone.txt was deleted. A copy of
# photo.jpg, if given, also still exists.
#
# usage: make-test-image.sh fat32|exfat|hfs|apfs <folder> <new-image.img>
set -euo pipefail

if [ $# -ne 3 ]; then
    sed -n '9s/^# //p' "$0" >&2
    exit 2
fi
fs=$1 files=$2 image=$3
if [ -e "$image" ]; then
    echo "$image already exists" >&2
    exit 1
fi

mount_point=$(mktemp -d)
device=
cleanup() {
    if [ -n "$device" ]; then hdiutil detach -force "$device" >/dev/null || true; fi
    rmdir "$mount_point" 2>/dev/null || true
}
trap cleanup EXIT

attach() {
    device=$(hdiutil attach -imagekey diskimage-class=CRawDiskImage -nobrowse "$@" "$image" |
        awk 'NR == 1 { print $1 }')
    # Only ever format a disk that was attached just now.
    case $device in /dev/disk[0-9]*) ;; *) echo "cannot attach $image" >&2; exit 1 ;; esac
}
detach() {
    hdiutil detach "$device" >/dev/null || hdiutil detach -force "$device" >/dev/null
    device=
}

mkfile -n 64m "$image"
attach -nomount
raw=${device/disk/rdisk}
case $fs in
fat32) newfs_msdos -F 32 -c 1 -v TESTFAT "$raw" >/dev/null ;;
exfat) newfs_exfat -v TESTEXFAT "$raw" >/dev/null ;;
hfs) newfs_hfs -J 8m -v TESTHFS "$raw" >/dev/null ;;
apfs) newfs_apfs -v TESTAPFS "$raw" >/dev/null ;;
*) echo "unknown filesystem: $fs" >&2; exit 2 ;;
esac
detach

attach -mountpoint "$mount_point"
cp -Rp "$files"/ "$mount_point"
if [ -e "$files/fragmented.zip" ]; then
    # Growing two files in turn makes the filesystem interleave them.
    : >"$mount_point/fragmented.zip"
    for part in 0 1 2 3; do
        for name in fragmented.zip between.bin; do
            dd if="$files/fragmented.zip" bs=64k skip=$part count=1 2>/dev/null >>"$mount_point/$name"
            sync "$mount_point/$name" 2>/dev/null || sync
        done
    done
    dd if="$files/fragmented.zip" bs=64k skip=4 2>/dev/null >>"$mount_point/fragmented.zip"
fi
echo "this file was not deleted" >"$mount_point/kept.txt"
if [ -e "$files/photo.jpg" ]; then cp "$files/photo.jpg" "$mount_point/kept.jpg"; fi
renamed="$mount_point/Renamed to a longer name and still here"
mkdir "$mount_point/untitled folder"
mv "$mount_point/untitled folder" "$renamed"
echo "neither was this one" >"$renamed/still here.txt"
echo "this one was deleted" >"$renamed/gone.txt"
sync
detach

# Attach again so the files are known to have reached the disk first.
attach -mountpoint "$mount_point"
for file in "$files"/*; do
    rm -rf "$mount_point/$(basename "$file")"
done
rm "$mount_point/Renamed to a longer name and still here/gone.txt"
sync
detach
