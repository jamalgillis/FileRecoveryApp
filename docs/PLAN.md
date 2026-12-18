# Project: Deleted File Recovery App for macOS (Rust)

Build a macOS app that finds and recovers deleted files from internal or external drives.

## Stack
- Rust workspace (stable toolchain)
- `crates/recovery-core`: UI-agnostic library holding all recovery logic
- `crates/recovery-cli`: thin CLI over the core, for testing
- `crates/recovery-app`: GUI using GPUI + the `gpui-macos` crate (v0.1.x, uses its own pinned GPUI fork). Fallback: Tauri if gpui-macos proves unworkable.
- Rule: the core must never depend on any UI crate.

## Safety rules
- Never write to the source device. Open devices read-only.
- Prefer working from a disk image: support imaging a device to a file, then scanning the image.
- Recovered files must be saved to a different volume than the source; refuse otherwise.

## Phase 1: Engine + CLI
1. Block-device/image reader trait (raw `/dev/rdiskN` and image files), buffered, chunked reads, progress callbacks, cancellation.
2. `image` command: copy a device to an image file, tolerating read errors (skip and log bad sectors).
3. Signature carving: JPEG, PNG, GIF, PDF, ZIP (incl. DOCX/XLSX/PPTX), MP4/MOV, MP3. Header/footer detection plus size heuristics. Pluggable signature table.
4. Output: results as a list (offset, type, size, confidence), plus `recover` to extract to a folder.
5. Tests: generate small FAT32/exFAT test images with known deleted files (use `hdiutil`/`newfs_msdos` in a script) and assert recovery.

## Phase 2: Filesystem-aware recovery
1. FAT32 and exFAT: parse directory entries marked deleted, rebuild names, folders, timestamps and cluster chains.
2. NTFS: scan MFT for records not in use, recover resident and non-resident data.
3. APFS / HFS+ last and best-effort. Document that TRIM on SSDs usually makes recovery impossible.
4. Merge results with carving results, de-duplicating by offset.

## Phase 3: GPUI app
- Linear-style, Mac-native look via gpui-macos: sidebar with drives and images, main pane with scan progress, virtualized results table (name, type, size, path, confidence), filters by type, preview pane for images/text, "Recover selected to…" action.
- Scans run on a background thread and stream results to the UI.
- Raw disk access needs root: implement a privileged helper (`SMAppService` daemon) that the app talks to over XPC or a local socket. For early development, allow running the app via `sudo`.

## Phase 4: Ship
- Developer ID signing, hardened runtime, notarization, DMG. Not sandboxed, not for the Mac App Store.

## Working style
- Do Phase 1 fully, with passing tests, before starting the next phase.
- Commit after each working step. Keep a README with build and usage instructions.
