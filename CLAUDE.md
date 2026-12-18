# File Recovery

Rust workspace for a macOS deleted-file recovery app. The full plan is in `docs/PLAN.md`; README.md says which phase is current.

## Rules
- Never write to a source device. Open devices read-only.
- Refuse to save recovered files to the same volume as the source.
- `recovery-core` must never depend on a UI crate.
- Develop and test against disk images, never the user's real drives.
- Finish a phase, with passing tests, before starting the next.
- Commit after each working step, and keep README.md current.

## Checks
```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test
```
`cargo build` and `cargo test` skip the GUI; use `-p recovery-app` for it.
