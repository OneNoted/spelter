use spelter::Var;

/// A type that was never declared with `spelter::vars!`.
pub struct MaxNoteBytes;

pub struct ApiDeps {
    pub max_note_bytes: Var<MaxNoteBytes>,
}

fn main() {}
