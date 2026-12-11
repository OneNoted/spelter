//! An AWS resource declared on a stack that was never given `Aws`.

use spelter::prelude::*;
use spelter_aws::s3;

fn main() {
    let _ = Stack::new("app").program(|cx| async move {
        cx.add(s3::Bucket::new("Photos"));
        Ok(())
    });
}
