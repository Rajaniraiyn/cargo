//! Tests that build scripts and proc macros don't get useless `.pdb` files.

#![cfg(target_env = "msvc")]

use crate::prelude::*;
use cargo_test_support::project;

fn pdb_names(p: &cargo_test_support::Project) -> Vec<String> {
    let mut names = walkdir::WalkDir::new(p.build_dir())
        .into_iter()
        .map(|entry| entry.unwrap().file_name().to_str().unwrap().to_owned())
        .filter(|name| name.ends_with(".pdb"))
        .map(|name| name.split(['-', '.']).next().unwrap().to_owned())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

#[cargo_test]
fn only_with_debug_information() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                mac = { path = "mac" }
                shared = { path = "shared" }
            "#,
        )
        .file("build.rs", "fn main() {}")
        .file(
            "src/main.rs",
            "use shared as _; mac::answer!(); fn main() { answer(); }",
        )
        .file(
            "mac/Cargo.toml",
            r#"
                [package]
                name = "mac"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true

                [dependencies]
                shared = { path = "../shared" }
            "#,
        )
        // With debug information, because it is a normal dependency as well.
        .file(
            "shared/Cargo.toml",
            "[package]\nname = 'shared'\nversion = '0.1.0'\nedition = '2021'",
        )
        .file("shared/src/lib.rs", "pub fn f() {}")
        .file(
            "mac/src/lib.rs",
            r#"
                use shared as _;
                #[proc_macro]
                pub fn answer(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    "fn answer() -> u32 { 42 }".parse().unwrap()
                }
            "#,
        )
        .build();

    let cargo = |args: &str| {
        let mut execs = p.cargo(args);
        execs.env("CARGO_FORK_SKIP_HOST_PDB", "true");
        execs
    };
    cargo("build").run();
    assert_eq!(pdb_names(&p), ["foo"]);
    cargo("build -v")
        .with_stderr_contains("[FRESH] mac v0.1.0 ([ROOT]/foo/mac)")
        .with_stderr_contains("[FRESH] foo v0.1.0 ([ROOT]/foo)")
        .run();

    cargo("build")
        .env("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", "1")
        .run();
    assert_eq!(pdb_names(&p), ["build_script_build", "foo", "mac"]);
}
