#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use spelter_image::{Architecture, Binary};

/// Writes the package's name where every package's binary goes, as Cargo does.
const CARGO: &str = r#"#!/bin/sh
root=${0%/*}
if [ "$1" = metadata ]; then
  echo "{\"workspace_root\":\"$root\",\"target_directory\":\"$root/target\",\"packages\":[]}"
  exit
fi
while [ "$1" != --package ]; do shift; done
printf %s "$2" > "$root/server"
sleep 0.2
echo "{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"server\"},\"executable\":\"$root/server\"}"
"#;

fn server(package: &str) -> Binary<'_> {
    Binary {
        name: "server",
        package: Some(package),
        architecture: Architecture::Amd64,
        release: true,
        default_features: true,
        features: &[],
        linker: None,
        c_compiler: None,
        directory: "spelter/containers",
    }
}

#[test]
fn two_packages_with_a_binary_of_one_name_each_get_their_own() {
    const INSIDE: &str = "SPELTER_TEST_CARGO";
    if std::env::var_os(INSIDE).is_none() {
        let root = tempfile::tempdir().unwrap();
        let cargo = root.path().join("cargo");
        std::fs::write(&cargo, CARGO).unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let name = "two_packages_with_a_binary_of_one_name_each_get_their_own";
        let inside = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("PATH", format!("{}:{path}", root.path().display()))
            .env(INSIDE, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&inside.stdout);
        assert!(inside.status.success(), "{said}");
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = { runtime }.enable_all().build().unwrap();
    let (echo, chat) = runtime.block_on(async {
        let (echo, chat) = (server("echo"), server("chat"));
        tokio::join!(echo.build("nothing"), chat.build("nothing"))
    });
    assert_eq!(echo.unwrap(), b"echo");
    assert_eq!(chat.unwrap(), b"chat");
}
