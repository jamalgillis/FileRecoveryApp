# File Recovery

A macOS app that finds and recovers deleted files from internal and external drives.

**Status:** Phase 1 of [docs/PLAN.md](docs/PLAN.md) is done: the engine and a command line tool that find files by their content. Next up is Phase 2, which recovers names and folders from the filesystem.

## Layout

- `crates/recovery-core`: all recovery logic, with no UI dependencies
- `crates/recovery-cli`: thin command line tool over the core (`image`, `scan`, `recover`)
- `crates/recovery-app`: GPUI app, currently an empty window

## Build

Needs Rust through rustup and the Xcode Command Line Tools.

```sh
cargo build                  # core and CLI
cargo test
cargo run -p recovery-app    # GUI; the first build is slow
```

`cargo test` creates disk images and RAM disks with `hdiutil`. It needs no root access and opens no physical drive. `scripts/make-test-image.sh` makes a FAT32 or exFAT image with deleted files to try the tool on.

## Usage

Stop using the drive as soon as you notice the loss; anything written to it can overwrite deleted files. Find its name with `diskutil list`, then:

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
- Existing files are never overwritten.

It finds JPEG, PNG, GIF, PDF, ZIP, DOCX, XLSX, PPTX, MP4, MOV, M4A and MP3.

Confidence is **high** when a file's structure was followed from start to end, **medium** when it mostly checks out, and **low** when it is damaged or its end is a guess.

### Limits

- Files that are still there are found too; finding files by content cannot tell them from deleted ones.
- Names, folders and dates are lost. Files are named after their position on the disk.
- A file stored in several pieces comes back damaged or not at all.
- SSDs usually erase deleted data within minutes (TRIM), after which nothing can recover it. Encrypted drives must be unlocked and read through their volume, such as `/dev/disk4s1`.

## Safety

- Source devices are opened read-only and never written to.
- Prefer imaging a device first, then scanning the image.
- Recovered files and images must go to a different volume than the source. This also applies when the source is an image file, and when the other volume shares an APFS container with the source or is a disk image stored on it.
- **An image does not know which drive it came from**, so the tool cannot stop you from recovering an image's files onto that original drive. Do not do that.
