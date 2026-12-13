//! A resource type its provider does not list. Once nothing declared one
//! any more, spelter could not find the provider to delete the last.

use spelter::prelude::*;
use spelter::{Apply, Delete, Found, Observe, Provider};

#[spelter::attrs]
struct NoteAttrs {
    id: String,
}

#[spelter::resource("Example.Note", attrs = NoteAttrs, provider = Desk)]
struct Note {}

#[spelter::resource("Example.Pencil", attrs = NoteAttrs, provider = Desk)]
struct Pencil {}

#[derive(Clone, Default)]
struct Desk;

spelter::manages!(Desk: Note);

impl Provider<Note> for Desk {
    async fn observe(&self, _: Observe<'_, Note>) -> Result<Option<Found<NoteAttrs>>> {
        Ok(None)
    }

    async fn apply(&self, _: Apply<'_, Note>) -> Result<NoteAttrs> {
        Ok(NoteAttrs { id: String::new() })
    }

    async fn delete(&self, _: Delete<'_, Note>) -> Result<()> {
        Ok(())
    }
}

impl Provider<Pencil> for Desk {
    async fn observe(&self, _: Observe<'_, Pencil>) -> Result<Option<Found<NoteAttrs>>> {
        Ok(None)
    }

    async fn apply(&self, _: Apply<'_, Pencil>) -> Result<NoteAttrs> {
        Ok(NoteAttrs { id: String::new() })
    }

    async fn delete(&self, _: Delete<'_, Pencil>) -> Result<()> {
        Ok(())
    }
}

fn main() {}
