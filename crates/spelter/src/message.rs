use serde::Serialize;

/// One turn of a conversation with a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "role", content = "content", rename_all = "lowercase")]
pub enum Message<'a> {
    System(&'a str),
    User(&'a str),
    Assistant(&'a str),
}
