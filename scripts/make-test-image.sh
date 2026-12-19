#!/bin/bash
# Makes a raw disk image holding a FAT32 or exFAT volume on which every file
# from a folder was saved and then deleted. Needs no root access.
#
# usage: make-test-image.sh fat32|exfat <folder> <new-image.img>
set -euo pipefail

if [ $# -ne 3 ]; then
    sed -n '5s/^# //p' "$0" >&2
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
*) echo "unknown filesystem: $fs" >&2; exit 2 ;;
esac
detach

attach -mountpoint "$mount_point"
for file in "$files"/*; do
    cp -X "$file" "$mount_point/"
done
echo "this file was not deleted" >"$mount_point/kept.txt"
sync
detach

# Attach again so the files are known to have reached the disk first.
attach -mountpoint "$mount_point"
for file in "$files"/*; do
    rm "$mount_point/$(basename "$file")"
done
sync
detach
