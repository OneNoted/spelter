#[cfg(not(target_arch = "wasm32"))]
fn main() -> std::process::ExitCode {
    use spelter::{Command, prelude::*};
    use spelter_cloudflare::{Worker, Wrangler};

    Stack::new("edge-notes")
        .provide_local(Wrangler)
        .program(|cx| async move {
            let bundle = Command::new("worker-build")
                .arg("--release")
                .arg("--no-opt")
                .cwd(env!("CARGO_MANIFEST_DIR"))
                .input("src/lib.rs")
                .input("Cargo.toml")
                .input("../../Cargo.lock")
                .build(&cx, "Bundle", "build");
            let api = cx.local().add(
                Worker::new("Api", &bundle, "2026-06-01")
                    .kv(["NOTES", "RECEIPTS"])
                    .queues(["CHANGES"]),
            );
            let gateway = cx
                .local()
                .add(Worker::new("Gateway", bundle, "2026-06-01").services([("API", &api.name)]));
            Ok(outputs! {config:gateway.config, api:api.config})
        })
        .main()
}

#[cfg(target_arch = "wasm32")]
fn main() {}
