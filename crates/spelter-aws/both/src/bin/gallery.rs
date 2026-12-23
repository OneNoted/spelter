use both_clouds::{Gallery, Photos, Resize, Uploaded};
use spelter::prelude::*;

fn main() -> App {
    Stack::new("gallery").program(|cx| async move {
        cx.add(Photos);
        cx.add(Uploaded);
        cx.add(Resize);
        cx.add(Gallery);
        Ok(outputs! {})
    })
}
