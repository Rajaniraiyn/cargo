//! Tests for `src/util/rustup.rs`.

use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::path::Path;

use crate::prelude::*;
use cargo_test_support::{paths, project};

/// `cargo +name` selects the toolchain without rustup.
#[cargo_test]
fn plus_toolchain() {
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", std::env::var("RUSTUP_TOOLCHAIN").unwrap()) }"#,
        )
        .build();
    // This only has to exist, because the compiler isn't a proxy here.
    let rustc = Path::new(&paths::sysroot()).join("bin/rustc");
    let bin = paths::root().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(
        p.cargo("").build_command().get_program(),
        bin.join(format!("rustup{EXE_SUFFIX}")),
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&path))).unwrap();
    p.cargo("+other run")
        .env("PATH", path)
        .env("RUSTC", rustc)
        .env("RUSTUP_HOME", paths::root().join("rustup"))
        .env_remove("__CARGO_TEST_NO_FORK_DEFAULTS")
        .with_stdout_data("other\n")
        .run();
}
