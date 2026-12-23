use std::borrow::Cow;

/// SQL text that is part of the program, so that a value can reach it only as
/// a parameter: a `&'static str`, which `include_str!` gives too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement(Cow<'static, str>);

impl Statement {
    /// SQL put together while the program runs, such as one that names a table
    /// it picks. Nothing keeps what a user sent out of it: pass values as
    /// parameters.
    pub fn unchecked(text: impl Into<String>) -> Self {
        Statement(Cow::Owned(text.into()))
    }

    pub(crate) fn text(&self) -> &str {
        &self.0
    }
}

impl From<&'static str> for Statement {
    fn from(text: &'static str) -> Self {
        Statement(Cow::Borrowed(text))
    }
}
