use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error(transparent)]
    Reader(slugline::Error),
    #[error("index is busy: lock deadline exceeded")]
    IndexBusy,
    #[error(
        "excluded sessions could not be removed from the index because another slimetrail process is using it"
    )]
    ExclusionsBusy,
    #[error(
        "text of deleted sessions could not be removed from the index; delete the index directory and run `slimetrail index`"
    )]
    ExclusionsRemain,
    #[error(
        "text of excluded or deleted sessions is not yet fully cleared from the index; the work done so far is kept, run `slimetrail index` with the same exclusion list to finish it"
    )]
    ExclusionsUnfinished,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("I/O failure at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON data")]
    Json(#[from] serde_json::Error),
    #[error("invalid timestamp")]
    Time(#[from] jiff::Error),
    #[error("SQLite operation failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error("the index must be built first; run `slimetrail index`")]
    IndexRequired(Box<crate::JobEstimate>),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<slugline::Error> for Error {
    fn from(error: slugline::Error) -> Self {
        match error {
            slugline::Error::InvalidArgument(reason) => Self::InvalidArgument(reason),
            slugline::Error::Callback(inner) => match inner.downcast::<Self>() {
                Ok(local) => *local,
                Err(other) => Self::Reader(slugline::Error::Callback(other)),
            },
            other => Self::Reader(other),
        }
    }
}
