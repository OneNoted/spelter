use crate::common;

use common::{Cloud, Widget, app, options};
use spelter::prelude::*;
use spelter::{ApproveAll, MemoryState, Silent};

fn stack(cloud: &Cloud, state: &MemoryState) -> spelter::App {
    app(cloud, state, |cx| async move {
        let data = cx.add(Widget::new("Data").name("storage").size(3_u32));
        cx.add(Widget::new("Api").name("server").label(&data.arn));
        Ok(outputs! { address: data.arn })
    })
}

/// An `App` is shared by no two threads, so no future that borrows it is `Send`, and
/// boxing one takes nothing away. This compiles only while that holds.
trait OnlyOne<T> {
    fn holds() {}
}

impl<A> OnlyOne<()> for A {}
impl<A: Sync> OnlyOne<u8> for A {}

const _: fn() = <spelter::App as OnlyOne<_>>::holds;

#[tokio::test]
async fn what_a_program_awaits_is_small_however_much_is_inside() {
    let (cloud, state) = (Cloud::default(), MemoryState::new());
    let app = stack(&cloud, &state);
    let options = options();
    let (_, saved) = app.save_plan(&options).await.unwrap();
    let digest = saved.digest();
    macro_rules! small {
        ($($call:ident $(::<$kind:ty>)? ($($argument:expr),*))*) => {
            $(
                let size = size_of_val(&app.$call$(::<$kind>)?($($argument),*));
                assert!(size < 2048, "{} takes {size} bytes", stringify!($call));
            )*
        };
    }
    small! {
        document(&options)
        closed_document(&options)
        graph(&options)
        plan(&options)
        save_plan(&options)
        apply_saved(&saved, digest, false)
        apply_saved_with(&saved, digest, false, &Silent)
        deploy(&options)
        deploy_with(&options, &Silent, &ApproveAll)
        plan_destroy(&options)
        review_destroy(&options)
        destroy(&options)
        destroy_with(&options, &Silent, &ApproveAll)
        list::<Widget>(&options)
        list_kind("Test.Widget", &options)
        drift(&options)
        repair(&options)
        repair_with(&options, &Silent, &ApproveAll)
        state_protection(&options)
        rotate_state_key(&options)
        export_state(&options)
        forget_state(&options, "Api")
        confirm_forget(&options, "Api", |_| true)
        resources(&options)
        outputs(&options)
        stages()
    }
}

// A test of a program runs on a thread with 2 MiB.
// https://doc.rust-lang.org/std/thread/#stack-size
#[test]
fn a_deploy_and_a_destroy_go_through_on_half_the_stack_of_a_test() {
    let half = std::thread::Builder::new().stack_size(1024 * 1024);
    let run = half.spawn(|| {
        let runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = { runtime }.enable_all().build().unwrap();
        runtime.block_on(async {
            let (cloud, state) = (Cloud::default(), MemoryState::new());
            let (app, options) = (stack(&cloud, &state), options());
            app.deploy(&options).await.unwrap();
            assert!(app.plan(&options).await.unwrap().is_noop());
            app.destroy(&options).await.unwrap();
            let (_, saved) = app.save_plan(&options).await.unwrap();
            let applied = app.apply_saved(&saved, saved.digest(), false).await;
            applied.unwrap();
            app.drift(&options).await.unwrap();
            app.destroy(&options).await.unwrap();
            assert!(cloud.names().is_empty());
        });
    });
    run.unwrap().join().unwrap();
}
