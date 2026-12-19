//! Deleted-file recovery engine.
//!
//! This crate holds all recovery logic and must never depend on a UI crate.
//! Source devices are only ever opened read-only.

pub mod carve;
mod control;
mod drives;
mod error;
mod found;
mod fs;
mod image;
mod recover;
mod scan;
mod source;
mod volume;

pub use carve::{Confidence, Signature, default_signatures};
pub use control::{CancelToken, Control, Progress};
pub use drives::{Drive, drives};
pub use error::{Error, Result};
pub use found::{Extent, FoundFile, read_start};
pub use image::{ImageReport, create_image};
pub use recover::{FailedFile, RecoverReport, RecoveredFile, recover};
pub use scan::{ScanReport, scan};
pub use source::{BadRange, BlockSource, FileSource};
pub use volume::ensure_destination_allowed;
