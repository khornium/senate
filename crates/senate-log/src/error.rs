/// Why a [`crate::LogStore`] call failed.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// The caller passed something the log cannot represent (a seq beyond
    /// `i64::MAX`, a `database_url` with an unknown scheme, ...). Retrying the
    /// same call will not help.
    #[error("invalid: {0}")]
    Invalid(String),
    /// A stored row no longer decodes into the current contract.
    #[error("corrupt row: {0}")]
    Corrupt(String),
    /// Opening or inspecting a database file failed.
    #[error("database file: {0}")]
    Io(#[from] std::io::Error),
    /// The embedded SQLite store failed.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// A blocking-pool task failed (panicked or was cancelled).
    #[error("blocking task: {0}")]
    Task(String),
    /// The database is not one Senate made, or was made by an incompatible
    /// version. Nothing was written to it. The text says what was found.
    #[error(
        "this database was not created by Senate (or was created by an incompatible version): \
         {0}. Senate did not change it; use a new, empty database"
    )]
    ForeignDatabase(String),
    /// A log written when senators were paths cannot be converted to flat
    /// names ([`crate::flatten`]). Nothing was changed.
    #[error("converting this log to flat senator names: {0}")]
    Flatten(Box<crate::flatten::FlattenError>),
}

impl From<Box<crate::flatten::FlattenError>> for LogError {
    fn from(error: Box<crate::flatten::FlattenError>) -> Self {
        Self::Flatten(error)
    }
}
