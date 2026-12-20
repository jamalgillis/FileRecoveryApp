# File Recovery

A macOS app that finds and recovers deleted files from internal and external drives.

**Status:** Phases 1 to 3 of [docs/PLAN.md](docs/PLAN.md) are done: the engine, a command line tool, and the app. Next up is Phase 4, signing and packaging.

## Layout

- `crates/recovery-core`: all recovery logic, with no UI dependencies
- `crates/recovery-cli`: thin command line tool over the core (`image`, `scan`, `recover`)
- `crates/recovery-app`: the app, built with GPUI

## Build

Needs Rust through rustup and the Xcode Command Line Tools.

```sh
cargo build                  # core and CLI
cargo test
cargo run -p recovery-app    # GUI; the first build is slow
```

`cargo test` creates disk images and RAM disks with `hdiutil`. It needs no root access and opens no physical drive. `scripts/make-test-image.sh` makes a FAT32, exFAT, HFS+ or APFS image with deleted files to try the tool on.

## Usage

Stop using the drive as soon as you notice the loss; anything written to it can overwrite deleted files.

### App

```sh
cargo run --release -p recovery-app
```

Choose a drive, or open an image, and press Scan. Files appear as they are found; filter them by type, search, and select one to preview it. Press the space bar for a large preview, which also plays video and shows PDF and Office files; the arrow keys move on to other files, and space or Esc closes it. Tick the ones you want and press Recover, then choose a folder on another drive.

The large preview copies the file, up to 2 GB, to a disk that exists only in memory, so the copy is not saved to any drive.

macOS asks for an administrator's password before the app can read a drive. The app itself never gets those rights: Apple's `authopen` opens the drive read-only and hands it over. This replaces the privileged helper in the plan, which needs a Developer ID to run.

The app cannot copy a drive to an image yet; use the command line for that.

### Command line

Find the drive's name with `diskutil list`, then:

```sh
cargo build --release
alias recovery="$PWD/target/release/recovery-cli"

# 1. Copy the drive to an image on another drive. Reading a disk needs sudo.
sudo "$PWD/target/release/recovery-cli" image /dev/disk4 /Volumes/Backup/card.img

# 2. See what is there.
recovery scan /Volumes/Backup/card.img

# 3. Save the files to a third place: not the original drive, nor the image's.
recovery recover /Volumes/Backup/card.img --to ~/Recovered --type jpg,mov --min-confidence medium
```

- `scan --json > list.json` saves the results; `recover --results list.json` uses them instead of scanning again.
- Unreadable sectors become zeros in the image and are listed in `<image>.bad-sectors.txt`.
- Ctrl-C stops cleanly. An interrupted image is left behind, incomplete.
- A file is called `<name>.partial` until all of it has been copied. One that cannot be saved is reported, and the rest still are.
- Existing files are never overwritten; a number is added to the name instead.

A scan works in two steps:

1. **Through the filesystem.** Files of any type, with their name, folder and dates, as long as the filesystem still has a record of them. Each partition of a whole disk is searched.

   | Filesystem | What comes back |
   | --- | --- |
   | exFAT | Everything, including files in several pieces |
   | NTFS | Everything, except compressed and encrypted files |
   | FAT32 | Short names lose their first letter, shown as `_`. Files in several pieces are pieced together by guessing. Files that Windows deleted beyond the first 65,536 clusters are only found by content |
   | HFS+, APFS | Best effort: only files whose old records were not yet overwritten. Encrypted APFS volumes are skipped |

2. **By content**, for files the filesystem has forgotten: JPEG, PNG, GIF, PDF, ZIP, DOCX, XLSX, PPTX, MP4, MOV, M4A and MP3. A file already found in step 1 is not listed twice.

Confidence is **high** when a file's structure was followed from start to end or its data was stored in the filesystem's own record, **medium** when nothing suggests a problem but that could not be confirmed, and **low** when it is damaged, its space has been reused, or its end is a guess.

### Limits

These apply to files found by content:

- Files that are still there are found too; content alone cannot tell them from deleted ones.
- Names, folders and dates are lost. Files are named after their position on the disk.
- A file stored in several pieces comes back damaged or not at all.

And to everything:

- SSDs usually erase deleted data within minutes (TRIM), after which nothing can recover it. Encrypted drives must be unlocked and read through their volume, such as `/dev/disk4s1`.

## Safety

- Source devices are opened read-only and never written to.
- Prefer imaging a device first, then scanning the image.
- Recovered files and images must go to a different volume than the source. This also applies when the source is an image file, and when the other volume shares an APFS container with the source or is a disk image stored on it.
- **An image does not know which drive it came from**, so the tool cannot stop you from recovering an image's files onto that original drive. Do not do that.
