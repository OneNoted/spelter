//! The error type every spelter API returns.

use std::fmt;

/// `Result` with [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What kind of failure an [`Error`] is.
///
/// The engine acts on the kind and never on the message: it retries
/// [`NotReady`](ErrorKind::NotReady), and a delete that reports
/// [`NotFound`](ErrorKind::NotFound) has succeeded. A provider says which
/// kind a service's error is at the one place it talks to that service.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The thing does not exist.
    NotFound,
    /// It exists already, or something else changed it first.
    Conflict,
    /// The service cannot do this yet and will be able to shortly: a role
    /// that was just created, a rate limit. Trying again is right.
    NotReady,
    /// The request is wrong and will stay wrong.
    Invalid,
    /// Anything else.
    #[default]
    Other,
}

/// An error with a kind, a message and a stack of context, outermost first.
///
/// Any `std::error::Error` converts into it with `?`, so provider code can
/// call SDKs and HTTP clients without mapping each error by hand. To make
/// that conversion possible `Error` does not implement `std::error::Error`
/// itself; convert it with `Box::<dyn std::error::Error + Send + Sync>::from`
/// when a caller needs one.
pub struct Error {
    kind: ErrorKind,
    message: String,
    context: Vec<String>,
}

impl Error {
    /// An error with this message, of kind [`ErrorKind::Other`].
    pub fn msg(message: impl Into<String>) -> Self {
        Error::new(ErrorKind::Other, message)
    }

    /// An error of this kind.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Error {
            kind,
            message: message.into(),
            context: Vec::new(),
        }
    }

    /// The thing does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Error::new(ErrorKind::NotFound, message)
    }

    /// It exists already, or something else changed it first.
    pub fn conflict(message: impl Into<String>) -> Self {
        Error::new(ErrorKind::Conflict, message)
    }

    /// The service cannot do this yet. The engine tries again.
    pub fn not_ready(message: impl Into<String>) -> Self {
        Error::new(ErrorKind::NotReady, message)
    }

    /// The request is wrong and will stay wrong.
    pub fn invalid(message: impl Into<String>) -> Self {
        Error::new(ErrorKind::Invalid, message)
    }

    /// What kind of failure this is.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The same error as another kind.
    pub fn with_kind(mut self, kind: ErrorKind) -> Self {
        self.kind = kind;
        self
    }

    /// Add what was being attempted when the error happened.
    pub fn context(mut self, context: impl Into<String>) -> Self {
        self.context.push(context.into());
        self
    }

    /// The innermost message, without context.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Operations leading to this error, starting with the outermost one.
    pub fn contexts(&self) -> impl Iterator<Item = &str> {
        self.context.iter().rev().map(String::as_str)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for context in self.contexts() {
            write!(f, "{context}: ")?;
        }
        f.write_str(&self.message)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(error: E) -> Self {
        let mut message = error.to_string();
        let mut source = error.source();
        while let Some(cause) = source {
            let cause_text = cause.to_string();
            if !message.contains(&cause_text) {
                message.push_str(": ");
                message.push_str(&cause_text);
            }
            source = cause.source();
        }
        Error::msg(message)
    }
}

struct StdError(String);

impl fmt::Debug for StdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for StdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StdError {}

impl From<Error> for Box<dyn std::error::Error + Send + Sync + 'static> {
    fn from(error: Error) -> Self {
        Box::new(StdError(error.to_string()))
    }
}

impl From<Error> for Box<dyn std::error::Error + 'static> {
    fn from(error: Error) -> Self {
        Box::new(StdError(error.to_string()))
    }
}

/// Add context to the error of a `Result`.
pub trait ResultExt<T> {
    /// Say what was being attempted.
    fn context(self, context: impl Into<String>) -> Result<T>;

    /// Like [`ResultExt::context`], computed only on failure.
    fn with_context<C: Into<String>>(self, context: impl FnOnce() -> C) -> Result<T>;
}

impl<T, E: Into<Error>> ResultExt<T> for std::result::Result<T, E> {
    fn context(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|error| error.into().context(context))
    }

    fn with_context<C: Into<String>>(self, context: impl FnOnce() -> C) -> Result<T> {
        self.map_err(|error| error.into().context(context()))
    }
}

/// Return early with an [`Error`] built from a format string.
#[macro_export]
macro_rules! bail {
    ($($arg:tt)*) => {
        return ::core::result::Result::Err($crate::Error::msg(format!($($arg)*)))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_reads_outermost_first_and_keeps_the_kind() {
        let error = Error::not_ready("the role cannot be assumed yet")
            .context("creating function api")
            .context("deploying Api");
        assert_eq!(
            error.to_string(),
            "deploying Api: creating function api: the role cannot be assumed yet"
        );
        assert_eq!(error.kind(), ErrorKind::NotReady);
        assert_eq!(error.message(), "the role cannot be assumed yet");
    }

    #[test]
    fn a_std_error_converts_with_its_causes() {
        let parse: std::result::Result<u32, _> = "x".parse::<u32>();
        let error: Error = parse.unwrap_err().into();
        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(error.to_string(), "invalid digit found in string");
    }
}
