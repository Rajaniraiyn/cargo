//! Tests for the fork's `cross-command-reuse` deviation: `check`, `clippy`
//! and `doc` use the units an earlier `build` left fresh.
//!
//! See `src/compiler/cross_command.rs` for the design. Each test sets
//! `CARGO_FORK_MODE` itself, since the testsuite may run with the fork in
//! either mode (see `__CARGO_FORK_TEST_MODE`).

use std::fs;

use crate::prelude::*;
use crate::utils::tools;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, project, str};

/// A binary package `foo` with a registry dependency `dep` (with a build
/// script) and a path dependency `bar` that depends on `dep` too.
fn workspace() -> Project {
    Package::new("dep", "1.0.0")
        .file(
            "src/lib.rs",
            "pub fn dep() -> u32 { env!(\"DEP_VALUE\").len() as u32 }",
        )
        .file(
            "build.rs",
            "fn main() { println!(\"cargo::rustc-env=DEP_VALUE=abc\"); }",
        )
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bar = { path = "bar" }
                dep = "1.0"
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", bar::bar() + dep::dep()); }",
        )
        .file(
            "bar/Cargo.toml",
            r#"
                [package]
                name = "bar"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = "1.0"
            "#,
        )
        .file(
            "bar/src/lib.rs",
            "pub fn bar() -> u32 { dep::dep() }\n#[test] fn t() { assert_eq!(bar(), 3); }",
        )
        .build()
}

/// Counts rustc invocations in `-v` output.
fn rustc_calls(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|l| l.contains("Running `") && l.contains("rustc --crate-name"))
        .count()
}

fn stderr_of(execs: &mut cargo_test_support::Execs) -> String {
    String::from_utf8(execs.run().stderr).unwrap()
}

#[cargo_test]
fn check_after_build_is_fresh() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    p.cargo("check -v")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_data(
            str![[r#"
[FRESH] dep v1.0.0
[FRESH] bar v0.1.0 ([ROOT]/foo/bar)
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
    // `build` is still fresh too: `check` didn't touch its units.
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_does_not_contain("[RUNNING] `rustc[..]")
        .with_stderr_does_not_contain("[COMPILING][..]")
        .run();
}

#[cargo_test]
fn check_after_build_stock_mode_compiles() {
    for env in [
        ("CARGO_FORK_MODE", "stock"),
        ("CARGO_FORK_DISABLE", "cross-command-reuse"),
    ] {
        let p = workspace();
        p.cargo("build").env(env.0, env.1).run();
        p.cargo("check")
            .env(env.0, env.1)
            .with_stderr_data(
                str![[r#"
[CHECKING] dep v1.0.0
[CHECKING] bar v0.1.0 ([ROOT]/foo/bar)
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
                .unordered(),
            )
            .run();
    }
}

#[cargo_test]
fn check_after_edit_checks_against_build_units() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    // Only the binary changes: its dependencies come from `build`, and the
    // binary itself is checked, not built.
    p.change_file(
        "src/main.rs",
        "fn main() { println!(\"{}\", bar::bar() * dep::dep()); }",
    );
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert!(stderr.contains("Fresh bar"), "{stderr}");
    assert!(stderr.contains("Fresh dep"), "{stderr}");
    assert!(stderr.contains("Checking foo"), "{stderr}");
    assert_eq!(rustc_calls(&stderr), 1, "{stderr}");
    assert!(stderr.contains("--emit=dep-info,metadata "), "{stderr}");

    // A dependency changes: it is checked, nothing is built.
    p.change_file("bar/src/lib.rs", "pub fn bar() -> u32 { dep::dep() + 1 }");
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert!(stderr.contains("Fresh dep"), "{stderr}");
    assert!(stderr.contains("Checking bar"), "{stderr}");
    assert!(stderr.contains("Checking foo"), "{stderr}");
    assert!(!stderr.contains("Compiling "), "{stderr}");
    assert_eq!(rustc_calls(&stderr), 2, "{stderr}");

    // The build afterwards rebuilds what changed and still works.
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    p.process(&p.bin("foo"))
        .with_stdout_data(str![[r#"
12

"#]])
        .run();
    // And `check` reuses the new build units.
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert_eq!(rustc_calls(&stderr), 0, "{stderr}");
}

#[cargo_test]
fn check_does_not_uplift() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    let bin = p.bin("foo");
    fs::remove_file(&bin).unwrap();
    p.cargo("check").env("CARGO_FORK_MODE", "default").run();
    assert!(!bin.exists(), "check must not write to the artifact dir");
}

#[cargo_test]
fn check_json_messages_after_build() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    let out = p
        .cargo("check --message-format=json")
        .env("CARGO_FORK_MODE", "default")
        .run();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let mut seen = Vec::new();
    for line in stdout.lines() {
        let msg: serde_json::Value = serde_json::from_str(line).unwrap();
        if msg["reason"] != "compiler-artifact" || msg["target"]["kind"][0] == "custom-build" {
            continue;
        }
        let name = msg["target"]["name"].as_str().unwrap().to_string();
        assert_eq!(msg["fresh"], true, "{line}");
        assert_eq!(msg["profile"]["test"], false, "{line}");
        assert!(msg["executable"].is_null(), "{line}");
        let files = msg["filenames"].as_array().unwrap();
        assert!(!files.is_empty(), "{line}");
        for f in files {
            let f = f.as_str().unwrap();
            assert!(
                std::path::Path::new(f).exists(),
                "{f} doesn't exist: {line}"
            );
            if msg["target"]["kind"][0] == "lib" {
                assert!(f.ends_with(".rmeta"), "{line}");
            }
        }
        seen.push(name);
    }
    seen.sort();
    assert_eq!(seen, ["bar", "dep", "foo"], "{stdout}");
}

#[cargo_test]
fn clippy_wrapper_runs_on_members_and_reuses_dependencies() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    // `bar` is a path dependency but not a workspace member, so the wrapper
    // only runs for `foo`, as with stock Cargo.
    let stderr = stderr_of(
        p.cargo("check -v")
            .env("CARGO_FORK_MODE", "default")
            .env("RUSTC_WORKSPACE_WRAPPER", tools::echo_wrapper()),
    );
    assert!(stderr.contains("Fresh dep"), "{stderr}");
    assert!(stderr.contains("Fresh bar"), "{stderr}");
    assert!(stderr.contains("Checking foo"), "{stderr}");
    assert!(
        stderr.contains("WRAPPER CALLED: rustc --crate-name foo"),
        "{stderr}"
    );
    assert_eq!(rustc_calls(&stderr), 1, "{stderr}");
}

#[cargo_test]
fn doc_after_build_reuses_dependencies() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    let stderr = stderr_of(p.cargo("doc -v").env("CARGO_FORK_MODE", "default"));
    assert!(!stderr.contains("Checking "), "{stderr}");
    assert!(stderr.contains("Documenting foo"), "{stderr}");
    assert!(p.root().join("target/doc/foo/index.html").exists());
    assert!(p.root().join("target/doc/bar/index.html").exists());
}

#[cargo_test]
fn check_tests_after_test_build() {
    let p = workspace();
    p.cargo("test --no-run -p bar")
        .env("CARGO_FORK_MODE", "default")
        .run();
    let stderr = stderr_of(
        p.cargo("check --tests -p bar -v")
            .env("CARGO_FORK_MODE", "default"),
    );
    assert_eq!(rustc_calls(&stderr), 0, "{stderr}");
}

#[cargo_test]
fn falls_back_when_reused_unit_changes() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    // The test hook makes the check under locks fail, as if a file had changed
    // after planning: the command must compile the plain check units.
    p.cargo("check")
        .env("CARGO_FORK_MODE", "default")
        .env("__CARGO_TEST_FORK_CROSS_COMMAND_FALLBACK", "1")
        .with_stderr_data(
            str![[r#"
[CHECKING] dep v1.0.0
[CHECKING] bar v0.1.0 ([ROOT]/foo/bar)
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
}

#[cargo_test]
fn check_without_build_is_unchanged() {
    let p = workspace();
    p.cargo("check")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_data(
            str![[r#"
[UPDATING] `dummy-registry` index
[LOCKING] 2 packages to highest compatible versions
[DOWNLOADING] crates ...
[DOWNLOADED] dep v1.0.0 (registry `dummy-registry`)
[COMPILING] dep v1.0.0
[CHECKING] bar v0.1.0 ([ROOT]/foo/bar)
[CHECKING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
    // A build afterwards can't use check units; it compiles everything.
    p.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_data(
            str![[r#"
[COMPILING] dep v1.0.0
[COMPILING] bar v0.1.0 ([ROOT]/foo/bar)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
}

#[cargo_test]
fn check_all_targets_after_test_build() {
    // rust-analyzer's flycheck (`check --all-targets`) after `cargo test`:
    // unit tests, integration tests and binaries come from the test build.
    let p = workspace();
    p.change_file(
        "tests/it.rs",
        "#[test] fn it() { assert!(std::path::Path::new(env!(\"CARGO_BIN_EXE_foo\")).exists()); }",
    );
    p.cargo("test --no-run")
        .env("CARGO_FORK_MODE", "default")
        .run();
    let stderr = stderr_of(
        p.cargo("check --all-targets --message-format=json -v")
            .env("CARGO_FORK_MODE", "default"),
    );
    assert_eq!(rustc_calls(&stderr), 0, "{stderr}");
    // `check --tests` has no binaries in its graph, so the integration test
    // can't be matched to the test build's and is checked; the rest is reused.
    let stderr = stderr_of(
        p.cargo("check --tests -v")
            .env("CARGO_FORK_MODE", "default"),
    );
    assert_eq!(rustc_calls(&stderr), 1, "{stderr}");
    assert!(stderr.contains("rustc --crate-name it "), "{stderr}");
}

#[cargo_test]
fn doc_with_artifact_dep_is_stable() {
    // The command itself builds a unit that is the twin of one of its check
    // units: it is used from the first run on, so the second run is fresh.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"
                resolver = "2"

                [dependencies.bar]
                path = "bar"
                artifact = "bin"
                lib = true
            "#,
        )
        .file("src/lib.rs", "extern crate bar; pub fn foo() {}")
        .file(
            "bar/Cargo.toml",
            &cargo_test_support::basic_manifest("bar", "0.0.1"),
        )
        .file("bar/src/lib.rs", "pub fn bar() {}")
        .file("bar/src/main.rs", "fn main() {}")
        .build();
    p.cargo("doc -Zbindeps")
        .masquerade_as_nightly_cargo(&["bindeps"])
        .env("CARGO_FORK_MODE", "default")
        .run();
    p.cargo("doc -Zbindeps")
        .masquerade_as_nightly_cargo(&["bindeps"])
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s
[GENERATED] [ROOT]/foo/target/doc/foo/index.html

"#]])
        .run();
    assert!(p.root().join("target/doc/bar/index.html").is_file());
}

/// A proc macro and the binary both depend on `shared`.
fn proc_macro_workspace() -> Project {
    Package::new("shared", "1.0.0")
        .file("src/lib.rs", "pub fn shared() -> u32 { 1 }")
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                pm = { path = "pm" }
                shared = "1.0"
            "#,
        )
        .file(
            "src/main.rs",
            "pm::answer!(); fn main() { println!(\"{}\", answer() + shared::shared()); }",
        )
        .file(
            "pm/Cargo.toml",
            r#"
                [package]
                name = "pm"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true

                [dependencies]
                shared = "1.0"
            "#,
        )
        .file(
            "pm/src/lib.rs",
            r#"
                extern crate proc_macro;
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn answer(_: TokenStream) -> TokenStream {
                    format!("fn answer() -> u32 {{ {} }}", shared::shared() + 41).parse().unwrap()
                }
            "#,
        )
        .build()
}

#[cargo_test]
fn check_after_build_shares_host_units() {
    // Stock Cargo gives host units that are also runtime units their full
    // debuginfo under `build` (to share them) but not under `check`, so the
    // proc macro and its dependencies differ between the two commands.
    let p = proc_macro_workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert_eq!(rustc_calls(&stderr), 0, "{stderr}");
    p.process(&p.bin("foo"))
        .with_stdout_data(str![[r#"
43

"#]])
        .run();

    let p = proc_macro_workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "stock").run();
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "stock"));
    assert!(stderr.contains("rustc --crate-name pm "), "{stderr}");
}

#[cargo_test]
fn build_analysis_log_knows_reused_units() {
    let p = workspace();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    p.cargo("check -Zbuild-analysis")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    // Every unit the log mentions was registered, so the report works.
    p.cargo("report rebuilds -Zbuild-analysis")
        .env("CARGO_FORK_MODE", "default")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_stderr_does_not_contain("[ERROR][..]")
        .with_stderr_does_not_contain("[WARNING][..]")
        .run();
}

#[cargo_test]
fn check_before_build_keeps_its_units_after_build() {
    // `check` ran before the first `build` (rust-analyzer usually does): after
    // the build and an edit, checking against the existing check units is
    // incremental, while checking against the build units would start from
    // scratch. The cheaper plan, the original, is kept.
    let p = workspace();
    p.cargo("check").env("CARGO_FORK_MODE", "default").run();
    p.cargo("build").env("CARGO_FORK_MODE", "default").run();
    p.change_file(
        "src/main.rs",
        "fn main() { println!(\"{}\", bar::bar() * dep::dep()); }",
    );
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert_eq!(rustc_calls(&stderr), 1, "{stderr}");
    let foo = stderr
        .lines()
        .find(|l| l.contains("rustc --crate-name foo "))
        .unwrap();
    assert!(foo.contains(".rmeta"), "checked against check units: {foo}");
    assert!(!foo.contains(".rlib"), "checked against check units: {foo}");
    // Without an edit, both plans are free.
    let stderr = stderr_of(p.cargo("check -v").env("CARGO_FORK_MODE", "default"));
    assert_eq!(rustc_calls(&stderr), 0, "{stderr}");
}
