//! Tests that an unused `default` feature makes no difference, see
//! `src/compiler/default_feature.rs`.

use crate::fork_shared_units::{assert_prints, cargo, checkout, compiled};
use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, project};

/// `foo` activates `default` of `bar`, `other` only what that turns on.
fn projects_with_and_without_default() -> (Project, Project) {
    let foo = checkout("a");
    let other = project()
        .at("b")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bar = { version = "0.1.0", default-features = false, features = ["extra"] }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", bar::value()); }"#,
        )
        .build();
    (foo, other)
}

#[cargo_test]
fn unused_default_feature_makes_no_difference() {
    Package::new("bar", "0.1.0")
        .feature("default", &["extra"])
        .feature("extra", &[])
        .file(
            "build.rs",
            r#"fn main() { assert!(std::env::var_os("CARGO_FEATURE_EXTRA").is_some()); }"#,
        )
        .file(
            "src/lib.rs",
            r#"#[cfg(feature = "extra")] pub fn value() -> u32 { 1 }"#,
        )
        .publish();
    let (with, without) = projects_with_and_without_default();

    assert_eq!(
        compiled(&mut cargo(&with, "build")),
        ["bar", "build_script_build", "foo"]
    );
    assert_prints(&with, "1");
    assert_eq!(compiled(&mut cargo(&without, "build")), ["foo"]);
    assert_prints(&without, "1");
}

/// `bar::value()` of this package returns whether `default` is activated.
#[track_caller]
fn assert_is_kept(files: &[(&str, &str)]) {
    let mut bar = Package::new("bar", "0.1.0");
    bar.feature("default", &["extra"]).feature("extra", &[]);
    for (path, contents) in files {
        bar.file(path, contents);
    }
    bar.publish();
    let (with, without) = projects_with_and_without_default();

    cargo(&with, "build").run();
    assert_prints(&with, "true");
    assert!(compiled(&mut cargo(&without, "build")).contains(&"bar".to_owned()));
    assert_prints(&without, "false");
}

#[cargo_test]
fn used_default_feature_is_kept() {
    assert_is_kept(&[(
        "src/lib.rs",
        r#"pub fn value() -> bool { cfg!(feature = "default") }"#,
    )]);
}

#[cargo_test]
fn default_feature_read_by_build_script_is_kept() {
    assert_is_kept(&[
        (
            "build.rs",
            r#"
                fn main() {
                    let found = std::env::var_os("CARGO_FEATURE_DEFAULT").is_some();
                    println!("cargo::rustc-env=FOUND={found}");
                }
            "#,
        ),
        (
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("FOUND") }"#,
        ),
    ]);
}

#[cargo_test]
fn default_feature_named_by_macro_is_kept() {
    assert_is_kept(&[
        (
            "src/lib.rs",
            r#"
                #[macro_use]
                mod macros;
                pub fn value() -> bool { has!("default") }
            "#,
        ),
        (
            "src/macros.rs",
            "macro_rules! has { ($name:literal) => { cfg!(feature = $name) } }",
        ),
    ]);
}
