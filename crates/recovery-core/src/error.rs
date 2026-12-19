use std::{io, path::PathBuf};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cancelled")]
    Cancelled,
    #[error("{0} is not a disk device or a regular image file")]
    UnsupportedSource(PathBuf),
    #[error(
        "refusing to write to {destination}: it is on the same volume as the source. Choose a folder on another drive"
    )]
    SameVolume { destination: PathBuf },
    #[error("refusing to write to {destination}: cannot tell which disk it is on ({reason})")]
    UnknownVolume {
        destination: PathBuf,
        reason: String,
    },
    #[error("{context}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(context: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let context = context.into();
        move |source| Self::Io { context, source }
    }
}
