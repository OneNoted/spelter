mod common;
use common::{Widget, options};
use spelter::{MemoryState, prelude::*};

spelter::__inventory::submit! {
    spelter::Registration {
        kind: "Test.Widget",
        origin: "different",
        ensure: spelter::Registry::ensure::<Widget>,
    }
}

#[tokio::test]
async fn a_saved_plan_resolves_a_default_provider_by_its_stored_origin() -> Result<()> {
    let state = MemoryState::new();
    let program = |cx: Scope| async move {
        cx.add(Widget::new("Main"));
        Ok(())
    };
    let app = Stack::new("test").state(state).program(program);
    app.deploy(&options()).await?;
    let row = app.resources(&options()).await?.pop().unwrap();
    assert!(row.default_provider());
    let (_, saved) = app.save_plan(&options()).await?;
    app.apply_saved(&saved, saved.digest(), false).await?;
    Ok(())
}
