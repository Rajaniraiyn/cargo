//! Tests for reusing compiled dependencies across workspaces, see
//! `src/compiler/action_cache.rs`.

use std::path::PathBuf;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

/// A checkout in the directory `name` that prints `bar::value()`.
pub fn checkout(name: &str) -> Project {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", bar::value()); }"#,
        )
        .build()
}

pub fn cargo(p: &Project, args: &str) -> Execs {
    let mut execs = p.cargo(args);
    execs.arg("-v").env("CARGO_FORK_SHARED_UNITS", "true");
    execs
}

/// Runs `cargo`, and returns the crates that rustc was started for.
#[track_caller]
pub fn compiled(execs: &mut Execs) -> Vec<String> {
    let mut crates = rustc_runs(execs)
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    crates.sort();
    crates
}

/// Runs `cargo`, and returns the crate name and command line of each time that rustc was started.
#[track_caller]
pub fn rustc_runs(execs: &mut Execs) -> Vec<(String, String)> {
    let stderr = String::from_utf8(execs.run().stderr).unwrap();
    stderr
        .lines()
        .filter(|line| line.contains("Running `"))
        .filter_map(|line| {
            let name = line.split_once("--crate-name ")?.1.split(' ').next()?;
            Some((name.to_owned(), line.to_owned()))
        })
        .collect()
}

#[track_caller]
pub fn assert_prints(p: &Project, expected: &str) {
    let output = p.process(p.bin("foo")).run();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
}

/// Deletes stored outputs that weren't used for `age`.
pub fn collect_garbage(p: &Project, age: &str) {
    // The age is in whole seconds, so "0 days" doesn't mean what was just stored.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    p.cargo("clean gc -Zgc")
        .arg(format!("--max-shared-storage-age={age}"))
        .env("CARGO_FORK_SHARED_UNITS", "true")
        .masquerade_as_nightly_cargo(&["gc"])
        .run();
}

fn storage(kind: &str) -> PathBuf {
    paths::cargo_home().join("storage/v1").join(kind)
}

fn files(dir: PathBuf) -> Vec<PathBuf> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect()
}

#[cargo_test]
fn second_checkout_and_clean_build_do_not_compile_dependencies() {
    Package::new("baz", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    Package::new("bar", "0.1.0")
        .dep("baz", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { baz::value() }")
        .publish();

    // Before anything was built, they are only checked.
    let c = checkout("c");
    assert_eq!(compiled(&mut cargo(&c, "check")), ["bar", "baz", "foo"]);
    let d = checkout("d");
    assert_eq!(compiled(&mut cargo(&d, "check")), ["foo"]);

    let a = checkout("a");
    assert_eq!(compiled(&mut cargo(&a, "build")), ["bar", "baz", "foo"]);

    let b = checkout("b");
    assert_eq!(compiled(&mut cargo(&b, "build")), ["foo"]);
    assert_prints(&b, "1");
    assert_eq!(compiled(&mut cargo(&b, "build")), [""; 0]);

    a.cargo("clean").run();
    assert_eq!(compiled(&mut cargo(&a, "build")), ["foo"]);
    assert_prints(&a, "1");

    // Different outputs aren't mixed up.
    assert_eq!(
        compiled(&mut cargo(&a, "build --release")),
        ["bar", "baz", "foo"]
    );
}

#[cargo_test]
fn can_be_turned_off() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    for name in ["a", "b"] {
        let p = checkout(name);
        let compiled = compiled(cargo(&p, "build").env("CARGO_FORK_SHARED_UNITS", "false"));
        assert_eq!(compiled, ["bar", "foo"]);
    }
    assert!(!paths::cargo_home().join("storage").exists());
}

/// Garbage collection deletes everything that no build is known to use.
#[cargo_test]
fn dependencies_of_a_failed_build_are_kept() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    let p = checkout("a");
    let main = p.read_file("src/main.rs");
    // Afterwards, garbage collection isn't told again for some time.
    p.change_file("Cargo.toml", "[package]\nname = 'foo'\nversion = '0.1.0'");
    p.change_file("src/main.rs", "fn main() {}");
    cargo(&p, "build").run();
    let manifest = checkout("b").read_file("Cargo.toml");
    p.change_file("Cargo.toml", &manifest);
    p.change_file("src/main.rs", "error");
    cargo(&p, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] could not compile `foo`[..]")
        .run();
    p.change_file("src/main.rs", &main);
    assert_eq!(compiled(&mut cargo(&p, "build")), ["foo"]);

    collect_garbage(&p, "1 day");
    assert_eq!(compiled(&mut cargo(&checkout("c"), "build")), ["foo"]);
}

/// `OUT_DIR` is different in every checkout, and part of the crate if it includes a file.
#[cargo_test]
fn crates_with_generated_code_are_shared() {
    Package::new("baz", "0.1.0")
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=VALUE");
                    let value = std::env::var("VALUE").unwrap_or("1".into());
                    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
                    std::fs::write(out.join("value.rs"), value).unwrap();
                    println!("cargo::rustc-env=GENERATED={}", out.join("value.rs").display());
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                pub fn value() -> u32 {
                    let a = include!(concat!(env!("OUT_DIR"), "/value.rs"));
                    let b = include!(env!("GENERATED"));
                    assert_eq!(a, b);
                    a
                }
            "#,
        )
        .publish();
    Package::new("bar", "0.1.0")
        .dep("baz", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { baz::value() }")
        .publish();

    let a = checkout("a");
    assert_eq!(
        compiled(&mut cargo(&a, "build")),
        ["bar", "baz", "build_script_build", "foo"]
    );
    let b = checkout("b");
    assert_eq!(compiled(&mut cargo(&b, "build")), ["foo"]);
    assert_prints(&b, "1");
    assert_eq!(compiled(&mut cargo(&b, "build")), [""; 0]);

    // The build script overwrites its file in place, which must not affect the other checkout.
    let changed = compiled(cargo(&b, "build").env("VALUE", "2"));
    assert_eq!(changed, ["bar", "baz", "foo"]);
    assert_prints(&b, "2");
    a.cargo("clean").run();
    assert_eq!(compiled(&mut cargo(&a, "build")), ["foo"]);
    assert_prints(&a, "1");
}

#[cargo_test]
fn proc_macros_are_shared() {
    Package::new("bar", "0.1.0")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
                #[proc_macro]
                pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    "1".parse().unwrap()
                }
            "#,
        )
        .publish();
    for (name, expected) in [("a", &["bar", "foo"][..]), ("b", &["foo"])] {
        let p = checkout(name);
        p.change_file(
            "src/main.rs",
            r#"fn main() { println!("{}", bar::value!()); }"#,
        );
        assert_eq!(compiled(&mut cargo(&p, "build")), expected);
        assert_prints(&p, "1");
    }
}

/// The dependent has to follow, because it can't be linked with the other build of `baz`.
#[cargo_test]
fn environment_variables_are_compared() {
    Package::new("baz", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { option_env!("VALUE").unwrap_or("none") }"#,
        )
        .publish();
    Package::new("bar", "0.1.0")
        .dep("baz", "0.1.0")
        .file(
            "src/lib.rs",
            "pub fn value() -> &'static str { baz::value() }",
        )
        .publish();

    assert_eq!(
        compiled(&mut cargo(&checkout("a"), "build")),
        ["bar", "baz", "foo"]
    );
    let b = checkout("b");
    assert_eq!(
        compiled(cargo(&b, "build").env("VALUE", "x")),
        ["bar", "baz", "foo"]
    );
    assert_prints(&b, "x");
}

#[cargo_test]
fn damaged_and_missing_objects_are_compiled_again() {
    Package::new("bar", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    let a = checkout("a");
    cargo(&a, "build").run();

    a.cargo("clean").run();
    for object in files(storage("objects")) {
        // Object names are used in the metadata, too, which is read as JSON.
        if !std::fs::read(&object).unwrap().starts_with(b"{") {
            std::fs::write(object, "damaged").unwrap();
        }
    }
    assert_eq!(compiled(&mut cargo(&a, "build")), ["bar", "foo"]);
    assert_prints(&a, "1");

    a.cargo("clean").run();
    std::fs::remove_dir_all(storage("objects")).unwrap();
    assert_eq!(compiled(&mut cargo(&a, "build")), ["bar", "foo"]);
    assert_prints(&a, "1");

    // And it is repaired.
    a.cargo("clean").run();
    assert_eq!(compiled(&mut cargo(&a, "build")), ["foo"]);
    assert_prints(&a, "1");
}

#[cargo_test]
fn workspace_members_are_not_stored() {
    let p = project().file("src/main.rs", "fn main() {}").build();
    cargo(&p, "build").run();
    assert!(!storage("actions").exists());
}

#[cargo_test]
fn garbage_collection() {
    Package::new("bar", "0.1.0")
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", "pub fn value() -> u32 { 1 }")
        .publish();
    let p = checkout("a");
    cargo(&p, "build").run();
    assert_eq!(files(storage("actions")).len(), 2);

    collect_garbage(&p, "1 day");
    assert_eq!(files(storage("actions")).len(), 2);
    collect_garbage(&p, "0 days");
    assert_eq!(files(storage("actions")).len(), 0);
    // Could be used by a build that is running.
    assert_ne!(storage("out-dirs").read_dir().unwrap().count(), 0);

    p.cargo("clean").run();
    assert_eq!(
        compiled(&mut cargo(&p, "build")),
        ["bar", "build_script_build", "foo"]
    );
}
