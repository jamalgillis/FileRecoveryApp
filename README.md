# File Recovery

A macOS app that finds and recovers deleted files from internal and external drives.

**Status:** scaffold only. No recovery logic yet; next up is Phase 1 of [docs/PLAN.md](docs/PLAN.md).

## Layout

- `crates/recovery-core`: all recovery logic, with no UI dependencies
- `crates/recovery-cli`: thin command line tool over the core
- `crates/recovery-app`: GPUI app, currently an empty window

## Build

Needs Rust through rustup and the Xcode Command Line Tools.

```sh
cargo build                  # core and CLI
cargo test
cargo run -p recovery-app    # GUI; the first build is slow
```

## Safety

- Source devices are opened read-only and never written to.
- Prefer imaging a device first, then scanning the image.
- Recovered files must go to a different volume than the source.
