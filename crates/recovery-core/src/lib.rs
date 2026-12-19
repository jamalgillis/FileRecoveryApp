//! Deleted-file recovery engine.
//!
//! This crate holds all recovery logic and must never depend on a UI crate.
//! Source devices are only ever opened read-only.

pub mod carve;
mod control;
mod error;
mod image;
mod recover;
mod source;
mod volume;

pub use carve::{Confidence, FoundFile, ScanReport, Signature, default_signatures, scan};
pub use control::{CancelToken, Control, Progress};
pub use error::{Error, Result};
pub use image::{ImageReport, create_image};
pub use recover::{RecoverReport, RecoveredFile, recover};
pub use source::{BadRange, BlockSource, FileSource};
pub use volume::ensure_destination_allowed;
