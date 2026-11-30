#[derive(Debug)]
pub(crate) enum Failure {
    Invalid(String),
    /// An undecodable or structurally invalid request body (Quarkus bean validation shape).
    Validation(String),
    Unauthorized(&'static str),
    Unavailable(&'static str),
    NotFound,
    Forbidden(&'static str),
    Conflict(&'static str),
    /// A conflict whose message names the affected record.
    ConflictText(String),
    /// The response would exceed a safety budget (413).
    TooLarge(&'static str),
    /// The request content has a type this endpoint does not accept (415).
    UnsupportedMediaType(&'static str),
    /// The caller exceeded a quota (429).
    TooMany(&'static str),
    /// An upstream service such as a notification gateway failed (502).
    BadGateway(String),
    Database(sqlx::Error),
    Batch {
        index: usize,
        cause: Box<Self>,
    },
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message)
            | Self::Validation(message)
            | Self::ConflictText(message)
            | Self::BadGateway(message) => formatter.write_str(message),
            Self::Unauthorized(message)
            | Self::Unavailable(message)
            | Self::Forbidden(message)
            | Self::Conflict(message)
            | Self::TooLarge(message)
            | Self::UnsupportedMediaType(message)
            | Self::TooMany(message) => formatter.write_str(message),
            Self::NotFound => formatter.write_str("Resource not found"),
            Self::Database(error) => write!(formatter, "database operation failed: {error}"),
            Self::Batch { index, cause } => write!(formatter, "record {index}: {cause}"),
        }
    }
}

impl std::error::Error for Failure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Batch { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}
