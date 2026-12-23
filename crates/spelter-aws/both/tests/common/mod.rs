use std::path::Path;

pub fn module(program: &str) -> Vec<u8> {
    let name = Path::new(program).file_name().unwrap();
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&out);
    let built = std::process::Command::new(program)
        .args(["build", "--out"])
        .arg(&out)
        .env_remove("SPELTER_WORKER_BIN")
        .status()
        .unwrap();
    assert!(built.success(), "{program}");
    std::fs::read(out.join("index_bg.wasm")).unwrap()
}
