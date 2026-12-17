use serde_json::Value;

use crate::{App, Options, Result};

use spelter_cli::ListArgs;

pub(super) async fn run(app: &App, options: &Options, args: ListArgs) -> Result<()> {
    let mut objects = app
        .list_config(&args.kind, args.provider.as_deref(), options)
        .await?;
    objects.retain(|object| args.filters.iter().all(|f| f.matches(object)));
    if let Some(limit) = args.limit {
        objects.truncate(limit.get());
    }
    super::print_json(&Value::Array(objects))
}
