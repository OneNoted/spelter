use both_clouds::{Gallery, Nova, Photos, Resize, Uploaded};
use spelter::prelude::*;

fn main() -> App {
    Stack::new("gallery").program(|cx| async move {
        cx.lookup(Nova);
        cx.add(Photos);
        cx.add(Uploaded);
        cx.add(Resize);
        cx.add(Gallery);
        Ok(outputs! {})
    })
}
