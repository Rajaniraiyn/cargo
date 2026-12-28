//! Tests that `cargo check` uses what `cargo build` compiled, see
//! `src/compiler/check_after_build.rs`.

use crate::fork_shared_units::{cargo, collect_garbage, rustc_runs};
use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};

/// `foo` gives a value from `leaf` to `middle`, so both have to mean the same `leaf`.
fn foo(extra: &str) -> Project {
    foo_at("foo", extra)
}

fn foo_at(dir: &str, extra: &str) -> Project {
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            &format!(
                r#"
                    [package]
                    name = "foo"
                    version = "0.1.0"
                    edition = "2021"

                    [dependencies]
                    middle = "0.1"
                    leaf = "0.1"
                    {extra}
                "#
            ),
        )
        .file(
            "src/lib.rs",
            "pub fn f() -> u32 { middle::get(leaf::Leaf(1)) }",
        )
        .file("leaf/Cargo.toml", "[package]\nname='leaf'\nversion='0.1.9'")
        .file("leaf/src/lib.rs", "pub struct Leaf(pub u32);")
        .build()
}

fn publish_leaf(version: &str) {
    Package::new("leaf", version)
        .file("src/lib.rs", "pub struct Leaf(pub u32);")
        .publish();
}

fn publish() {
    publish_leaf("0.1.0");
    Package::new("middle", "0.1.0")
        .dep("leaf", "0.1")
        .file(
            "src/lib.rs",
            "extern crate leaf; pub fn get(leaf: leaf::Leaf) -> u32 { leaf.0 }",
        )
        .publish();
}

/// The crates that rustc was started for, and whether it generated code.
#[track_caller]
fn compiled(execs: &mut Execs) -> Vec<String> {
    let mut crates = rustc_runs(execs)
        .into_iter()
        .map(|(name, command)| {
            let generates_code = command.contains("metadata,link");
            let mode = if generates_code { "build" } else { "check" };
            format!("{mode} {name}")
        })
        .collect::<Vec<_>>();
    crates.sort();
    crates
}

#[cargo_test]
fn check_uses_built_dependencies() {
    publish();
    let p = foo("");
    assert_eq!(
        compiled(&mut cargo(&p, "build")),
        ["build foo", "build leaf", "build middle"]
    );
    assert_eq!(compiled(&mut cargo(&p, "check")), ["check foo"]);
    assert!(compiled(&mut cargo(&p, "check")).is_empty());
    assert!(compiled(&mut cargo(&p, "build")).is_empty());
}

#[cargo_test]
fn doc_uses_built_dependencies() {
    publish();
    let p = foo("");
    cargo(&p, "build").run();
    // This is rustdoc.
    assert_eq!(compiled(&mut cargo(&p, "doc --no-deps")), ["check foo"]);
    assert!(p.root().join("target/doc/foo/fn.f.html").exists());
    // These aren't compiled, but documented.
    cargo(&p, "doc").run();
    assert!(p.root().join("target/doc/middle/fn.get.html").exists());
}

#[cargo_test]
fn check_uses_what_another_checkout_built() {
    publish();
    cargo(&foo(""), "build").run();
    let other = foo_at("other", "");
    assert_eq!(compiled(&mut cargo(&other, "check")), ["check foo"]);
    // With another profile, nothing was built.
    assert_eq!(
        compiled(&mut cargo(&other, "check --release")),
        ["check foo", "check leaf", "check middle"]
    );
}

#[cargo_test]
fn check_after_garbage_collection_generates_no_code() {
    publish();
    let p = foo("");
    cargo(&p, "build").run();
    collect_garbage(&p, "0 days");
    p.cargo("clean").run();
    assert_eq!(
        compiled(&mut cargo(&p, "check")),
        ["check foo", "check leaf", "check middle"]
    );
}

#[cargo_test]
fn check_without_build_generates_no_code() {
    publish();
    let p = foo("");
    assert_eq!(
        compiled(&mut cargo(&p, "check")),
        ["check foo", "check leaf", "check middle"]
    );
}

#[cargo_test]
fn updated_dependency() {
    publish();
    let p = foo("");
    cargo(&p, "build").run();
    publish_leaf("0.1.1");
    cargo(&p, "update").run();
    // `middle` was built, but not with this `leaf`.
    cargo(&p, "check").run();
}

#[cargo_test]
fn dependency_patched_with_path() {
    publish();
    let p = foo("[patch.crates-io]\nleaf = { path = 'leaf' }");
    cargo(&p, "build").run();
    assert_eq!(
        compiled(&mut cargo(&p, "check")),
        ["check foo", "check leaf", "check middle"]
    );
}

#[cargo_test]
fn errors_are_still_found() {
    publish();
    let p = foo("");
    cargo(&p, "build").run();
    p.change_file("src/lib.rs", "pub fn f() -> u32 { middle::get(1) }");
    cargo(&p, "check")
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}
