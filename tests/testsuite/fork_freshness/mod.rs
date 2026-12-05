//! Tests for the fork's `content-freshness` and `lean-writes` deviations.
//!
//! See `fork/design/attempts/content-freshness.md`. Most tests only make sense
//! with the deviations on and return early in stock mode
//! (`__CARGO_FORK_TEST_MODE=stock`); `stock_mode_*` tests check the opposite.

mod ported;

use std::fs;
use std::path::Path;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, basic_manifest, fork_stock_mode, project, snapbox, str};
use filetime::FileTime;

/// Expected output of a `cargo package` that verifies the same contents a
/// second time.
///
/// Stock Cargo re-extracts the package, which gives every file a new mtime,
/// so the verification compiles again. With content freshness the extracted
/// files are identical to the ones the earlier verification compiled, and the
/// verification reuses that build (the build dir is shared for exactly this):
/// the `[COMPILING] .. target/package/..` lines go away.
pub fn reverified(expected: impl IntoData) -> snapbox::Data {
    let expected = expected.into_data();
    if fork_stock_mode() {
        return expected;
    }
    let text = expected.render().expect("text snapshot");
    let kept: Vec<&str> = text
        .split_inclusive('\n')
        .filter(|line| !(line.starts_with("[COMPILING]") && line.contains("/target/package/")))
        .collect();
    snapbox::Data::text(kept.concat())
}

/// Whether path units keep a previous generation to switch back to.
///
/// Not on macOS: its dev profile defaults to unpacked split debuginfo, where
/// the binary points at objects that wouldn't move with it (see
/// `fingerprint::unit_generations`).
pub fn fork_generations() -> bool {
    !fork_stock_mode() && !cfg!(target_os = "macos")
}

/// A binary `foo` that prints `core::value()`, with `core` a path dependency.
fn bin_with_core() -> Project {
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                core1 = { path = "core1" }
            "#,
        )
        .file(
            "src/main.rs",
            r#"extern crate core1; fn main() { println!("{}", core1::value()); }"#,
        )
        .file("core1/Cargo.toml", &basic_manifest("core1", "0.1.0"))
        .file("core1/src/lib.rs", "pub fn value() -> u32 { 1 }")
        .build()
}

fn set_mtime_in_future(path: &Path) {
    let t = FileTime::from_unix_time(FileTime::now().unix_seconds() + 3600, 0);
    filetime::set_file_times(path, t, t).unwrap();
}

#[cargo_test]
fn touch_does_not_rebuild() {
    if fork_stock_mode() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build").run();
    set_mtime_in_future(&p.root().join("src/main.rs"));
    set_mtime_in_future(&p.root().join("core1/src/lib.rs"));
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] core1 v0.1.0 ([ROOT]/foo/core1)
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn future_mtime_input_is_recorded_when_another_input_changes() {
    if fork_stock_mode() {
        return;
    }
    let p = bin_with_core();
    p.change_file(
        "core1/src/lib.rs",
        "mod extra; pub fn value() -> u32 { extra::N }",
    );
    p.change_file("core1/src/extra.rs", "pub const N: u32 = 1;");
    p.cargo("build").run();
    // Off Unix a future mtime looked like a change during every build, so
    // `lib.rs` was never recorded and `core1` rebuilt every time.
    set_mtime_in_future(&p.root().join("core1/src/lib.rs"));
    p.change_file("core1/src/extra.rs", "pub const N: u32 = 2;");
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("2\n").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] core1 v0.1.0 ([ROOT]/foo/core1)
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn stock_mode_touch_rebuilds() {
    let p = bin_with_core();
    p.cargo("build").env("CARGO_FORK_MODE", "stock").run();
    set_mtime_in_future(&p.root().join("core1/src/lib.rs"));
    p.cargo("build")
        .env("CARGO_FORK_MODE", "stock")
        .with_stderr_data(str![[r#"
[COMPILING] core1 v0.1.0 ([ROOT]/foo/core1)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    // Stock mode writes no fork files.
    assert!(!p.root().join("target/.fork-stat-cache").exists());
    assert!(
        !glob::glob(&format!(
            "{}/**/fork-prev",
            p.root().join("target").display()
        ))
        .unwrap()
        .any(|_| true)
    );
}

#[cargo_test]
fn explicit_mtime_config_is_respected() {
    if fork_stock_mode() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build")
        .env("CARGO_BUILD_FINGERPRINT", "mtime")
        .run();
    set_mtime_in_future(&p.root().join("core1/src/lib.rs"));
    p.cargo("build")
        .env("CARGO_BUILD_FINGERPRINT", "mtime")
        .with_stderr_data(str![[r#"
[COMPILING] core1 v0.1.0 ([ROOT]/foo/core1)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn undo_switches_back_without_compiling() {
    if !fork_generations() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("1\n").run();

    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 2 }");
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] core1 v0.1.0 ([ROOT]/foo/core1)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("2\n").run();

    // Undo: both units switch back to the previous generation.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 1 }");
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] core1 v0.1.0 ([ROOT]/foo/core1)
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("1\n").run();

    // Redo: and back again.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 2 }");
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("2\n").run();

    // Something new is compiled.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 3 }");
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] core1 v0.1.0 ([ROOT]/foo/core1)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("3\n").run();
}

#[cargo_test]
fn dependent_built_against_other_generation_is_rebuilt() {
    if !fork_generations() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build").run();

    // Only the library is rebuilt, so `foo`'s current generation was built
    // against the library's previous one.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 2 }");
    p.cargo("build -p core1").run();
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 1 }");
    // The library switches back; `foo` was built against exactly that
    // generation, so it is fresh.
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] core1 v0.1.0 ([ROOT]/foo/core1)
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("1\n").run();

    // Now the library moves on without `foo`; `foo` must not stay fresh.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 4 }");
    p.cargo("build -p core1").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] core1 v0.1.0 ([ROOT]/foo/core1)
[DIRTY] foo v0.1.0 ([ROOT]/foo): the dependency `core1` was rebuilt ([TIME_DIFF_AFTER_LAST_BUILD])
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc --crate-name foo [..]
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("4\n").run();
}

#[cargo_test]
fn branch_switch_back_is_fresh() {
    if !fork_generations() {
        return;
    }
    Package::new("dep", "0.1.0")
        .file("src/lib.rs", "pub fn v() -> u32 { 10 }")
        .publish();
    Package::new("dep", "0.2.0")
        .file("src/lib.rs", "pub fn v() -> u32 { 20 }")
        .publish();
    let manifest = |dep: &str| {
        format!(
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                dep = "{dep}"
                util = {{ path = "util" }}
            "#
        )
    };
    let main = |extra: u32| {
        format!(
            "extern crate dep; extern crate util; \
             fn main() {{ println!(\"{{}}\", dep::v() + util::u() + {extra}); }}"
        )
    };
    let util = |n: u32| format!("pub fn u() -> u32 {{ {n} }}");
    let p = project()
        .file("Cargo.toml", &manifest("0.1"))
        .file("src/main.rs", &main(0))
        .file("util/Cargo.toml", &basic_manifest("util", "0.1.0"))
        .file("util/src/lib.rs", &util(1))
        .build();
    // "main" branch
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("11\n").run();
    let lock = p.read_lockfile();

    // "old" branch: every file differs.
    p.change_file("Cargo.toml", &manifest("0.2"));
    p.change_file("src/main.rs", &main(100));
    p.change_file("util/src/lib.rs", &util(2));
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("122\n").run();

    // Back to "main": the checkout rewrites the files with new mtimes.
    p.change_file("Cargo.lock", &lock);
    p.change_file("Cargo.toml", &manifest("0.1"));
    p.change_file("src/main.rs", &main(0));
    p.change_file("util/src/lib.rs", &util(1));
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("11\n").run();
}

/// An edit that keeps the size and mtime, as when a file is changed within
/// the filesystem's timestamp granularity ("racy git"), is still detected.
#[cfg(unix)]
#[cargo_test]
fn same_size_same_mtime_edit_is_detected() {
    if fork_stock_mode() {
        return;
    }
    let p = bin_with_core();
    let lib = p.root().join("core1/src/lib.rs");
    p.cargo("build").run();
    // Make the stat cache trust the file's current stat.
    let old = FileTime::from_unix_time(FileTime::now().unix_seconds() - 60, 0);
    filetime::set_file_times(&lib, old, old).unwrap();
    p.cargo("build").run();
    p.cargo("build").run();

    // Same size, same mtime, different content.
    fs::write(&lib, "pub fn value() -> u32 { 7 }").unwrap();
    filetime::set_file_times(&lib, old, old).unwrap();
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] core1 v0.1.0 ([ROOT]/foo/core1)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("7\n").run();
}

/// Two edits within one second, the second with the same size: the build in
/// between must not let the stat cache hide the second edit.
#[cargo_test]
fn quick_same_size_edits_are_detected() {
    if fork_stock_mode() {
        return;
    }
    let p = bin_with_core();
    let lib = p.root().join("core1/src/lib.rs");
    p.cargo("build").run();
    let t = FileTime::now();
    fs::write(&lib, "pub fn value() -> u32 { 5 }").unwrap();
    filetime::set_file_times(&lib, t, t).unwrap();
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("5\n").run();
    fs::write(&lib, "pub fn value() -> u32 { 6 }").unwrap();
    filetime::set_file_times(&lib, t, t).unwrap();
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("6\n").run();
}

#[cargo_test]
fn build_script_rerun_if_changed_uses_content() {
    if fork_stock_mode() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-changed=data.txt");
                    println!("cargo::rerun-if-changed=assets");
                    let data = std::fs::read_to_string("data.txt").unwrap();
                    let n = std::fs::read_dir("assets").unwrap().count();
                    println!("cargo::rustc-env=DATA={}-{}", data.trim(), n);
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("DATA")); }"#,
        )
        .file("data.txt", "a")
        .file("assets/one.txt", "1")
        .build();
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("a-1\n").run();

    // Touching the inputs doesn't rerun the script.
    set_mtime_in_future(&p.root().join("data.txt"));
    set_mtime_in_future(&p.root().join("assets/one.txt"));
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();

    // Changing a file does.
    p.change_file("data.txt", "b");
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.1.0 ([ROOT]/foo): the file `data.txt` has changed ([..])
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name foo [..]
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("b-1\n").run();

    // So does a new file in a directory.
    p.change_file("assets/two.txt", "2");
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("b-2\n").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn build_script_input_changed_while_running_reruns() {
    if fork_stock_mode() {
        return;
    }
    // The build script modifies its own input after reading it, as an editor
    // saving during the build would.
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-changed=data.txt");
                    let data = std::fs::read_to_string("data.txt").unwrap();
                    if data.trim() == "a" {
                        std::fs::write("data.txt", "b").unwrap();
                    }
                    println!("cargo::rustc-env=DATA={}", data.trim());
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("DATA")); }"#,
        )
        .file("data.txt", "a")
        .build();
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("a\n").run();
    // The script saw "a", but the file now says "b": it must run again.
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("b\n").run();
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn build_script_without_rerun_if_uses_package_content() {
    if fork_stock_mode() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file("build.rs", "fn main() {}")
        .file("src/main.rs", "fn main() {}")
        .file("notes.txt", "a")
        .build();
    p.cargo("build").run();
    set_mtime_in_future(&p.root().join("notes.txt"));
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.change_file("notes.txt", "b");
    p.cargo("build -v")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.1.0 ([ROOT]/foo): the precalculated components changed
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name foo [..]
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn previous_generation_is_kept_and_cleaned() {
    if !fork_generations() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build").run();
    let prev_dirs = || {
        glob::glob(&format!(
            "{}/**/fork-prev",
            p.root().join("target").display()
        ))
        .unwrap()
        .count()
    };
    assert_eq!(prev_dirs(), 0);
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 2 }");
    p.cargo("build").run();
    // One previous generation for each rebuilt unit, no more.
    assert_eq!(prev_dirs(), 2);
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 3 }");
    p.cargo("build").run();
    assert_eq!(prev_dirs(), 2);
    p.cargo("clean").run();
    assert!(!p.root().join("target").exists());
}

#[cargo_test]
fn interrupted_build_does_not_switch_to_broken_generation() {
    if !fork_generations() {
        return;
    }
    let p = bin_with_core();
    p.cargo("build").run();
    // A compile error: the library's generation was moved aside but no new
    // one finished.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { oops }");
    p.cargo("build")
        .with_status(101)
        .with_stderr_contains("[ERROR] could not compile `core1` (lib) due to 1 previous error")
        .run();
    // Fixing it to something new compiles it.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 9 }");
    p.cargo("build").run();
    p.process(&p.bin("foo")).with_stdout_data("9\n").run();
    // The failed build left no current generation, so the original stayed
    // the previous one and going back to it compiles nothing.
    p.change_file("core1/src/lib.rs", "pub fn value() -> u32 { 1 }");
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.process(&p.bin("foo")).with_stdout_data("1\n").run();
}

#[cargo_test]
fn lean_writes_keep_unchanged_files() {
    if fork_stock_mode() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-env-changed=FOO_INPUT"); }"#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    p.cargo("build").env("FOO_INPUT", "1").run();
    let output = glob::glob(&format!(
        "{}/target/debug/build/foo/*/run/stdout",
        p.root().display()
    ))
    .unwrap()
    .next()
    .unwrap()
    .unwrap();
    let before = fs::metadata(&output).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    // The script reruns, prints the same, and its output file is not rewritten.
    p.cargo("build").env("FOO_INPUT", "2").run();
    let after = fs::metadata(&output).unwrap().modified().unwrap();
    assert_eq!(before, after);
}
