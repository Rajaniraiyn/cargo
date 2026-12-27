//! Tests that a repeated command does nothing if nothing changed, see
//! `src/compiler/up_to_date.rs`.

use std::time::Duration;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, project};

fn cargo(p: &Project, args: &str) -> Execs {
    let mut execs = p.cargo(args);
    execs
        .env("CARGO_FORK_SHARED_UNITS", "true")
        .env("CARGO_FORK_SKIP_UNCHANGED", "true")
        .env("CARGO_LOG", "cargo::compiler::up_to_date=debug");
    execs
}

/// Whether `cargo` found that nothing changed.
#[track_caller]
fn is_skipped(execs: &mut Execs) -> bool {
    let stderr = String::from_utf8(execs.run().stderr).unwrap();
    assert!(stderr.contains("Finished"), "{stderr}");
    stderr.contains("nothing changed")
}

/// Runs `cargo` until it would be skipped.
#[track_caller]
fn assert_becomes_skipped(p: &Project, args: &str) {
    cargo(p, args).run();
    // Nothing is recorded if the files are too new.
    std::thread::sleep(Duration::from_millis(2100));
    cargo(p, args).run();
    cargo(p, args)
        .with_stderr_contains("[..]nothing changed")
        .run();
}

fn simple() -> Project {
    project()
        .file("src/main.rs", "fn main() {}")
        .file("src/lib.rs", "")
        .build()
}

#[cargo_test]
fn looks_the_same() {
    let p = simple();
    assert_becomes_skipped(&p, "build");
    let finished = |execs: &mut Execs| {
        let stderr = String::from_utf8(execs.run().stderr).unwrap();
        let line = stderr.lines().find(|line| line.contains("Finished"));
        line.unwrap().rsplit_once(" in ").unwrap().0.to_owned()
    };
    let complete = finished(cargo(&p, "build").env("CARGO_FORK_SKIP_UNCHANGED", "false"));
    assert_eq!(finished(&mut cargo(&p, "build")), complete);
}

#[cargo_test]
fn other_commands_are_not_skipped() {
    let p = simple();
    assert_becomes_skipped(&p, "build");
    assert!(!is_skipped(&mut cargo(&p, "check")));
    assert!(!is_skipped(&mut cargo(&p, "build --release")));
    assert!(!is_skipped(cargo(&p, "build").env("OTHER", "1")));
    assert!(!is_skipped(cargo(&p, "build").cwd(p.root().join("src"))));
}

/// Applies each change after the command would have been skipped.
#[cargo_test]
fn changes_are_found() {
    Package::new("bar", "0.1.0").publish();
    Package::new("bar", "0.1.1").publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [workspace]
                members = ["crates/*"]

                [dependencies]
                bar = "0.1"
            "#,
        )
        .file("src/main.rs", "mod a; use bar as _; fn main() {}")
        .file("src/a.rs", "")
        .file("src/data.txt", "")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-changed=assets"); }"#,
        )
        .file("assets/one/file.txt", "")
        .file(
            "crates/b/Cargo.toml",
            "[package]\nname = 'b'\nversion = '0.1.0'\nedition = '2021'",
        )
        .file("crates/b/src/lib.rs", "")
        .build();
    cargo(&p, "update bar --precise 0.1.0").run();

    let new_member = "[package]\nname = 'c'\nversion = '0.1.0'\nedition = '2021'";
    let changes: &[(&str, &dyn Fn())] = &[
        ("source", &|| p.change_file("src/a.rs", "// changed")),
        ("build script input", &|| {
            p.change_file("assets/one/file.txt", "changed")
        }),
        ("manifest", &|| {
            let manifest = p.read_file("Cargo.toml");
            p.change_file("Cargo.toml", &format!("{manifest}\n"));
        }),
        ("manifest of a member", &|| {
            let manifest = p.read_file("crates/b/Cargo.toml");
            p.change_file("crates/b/Cargo.toml", &format!("{manifest}\n"));
        }),
        ("lock file", &|| {
            cargo(&p, "update bar --precise 0.1.1").run();
        }),
        ("new configuration", &|| {
            p.change_file(".cargo/config.toml", "[build]\nrustflags = ['--cfg=x']")
        }),
        ("new binary", &|| {
            p.change_file("src/bin/other.rs", "fn main() {}")
        }),
        ("new member", &|| {
            p.change_file("crates/c/src/lib.rs", "");
            p.change_file("crates/c/Cargo.toml", new_member);
        }),
        ("missing result", &|| {
            std::fs::remove_file(p.bin("foo")).unwrap()
        }),
    ];
    assert_becomes_skipped(&p, "build");
    for (name, change) in changes {
        change();
        assert!(!is_skipped(&mut cargo(&p, "build")), "{name}");
        assert_becomes_skipped(&p, "build");
    }
    assert!(p.bin("other").exists());
}

/// The build with other features replaces the program.
#[cargo_test]
fn replaced_results_are_restored() {
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = 'foo'\nversion = '0.1.0'\nedition = '2021'\n[features]\nx = []",
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", cfg!(feature = "x")); }"#,
        )
        .build();
    assert_becomes_skipped(&p, "build");
    cargo(&p, "build --features x").run();
    p.process(p.bin("foo")).with_stdout_data("true\n").run();
    assert!(!is_skipped(&mut cargo(&p, "build")));
    p.process(p.bin("foo")).with_stdout_data("false\n").run();
}

#[cargo_test]
fn warnings_are_repeated() {
    Package::new("bar", "0.1.0").publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"
                unknown = true

                [dependencies]
                bar = "0.1"
            "#,
        )
        .file("src/lib.rs", "fn unused() {}")
        .build();
    let warnings = |execs: &mut Execs| {
        let stderr = String::from_utf8(execs.run().stderr).unwrap();
        let end = stderr.find("    Finished").unwrap();
        let lines = stderr[..end].lines();
        lines
            .filter(|line| !line.contains("up_to_date"))
            .map(|line| format!("{line}\n"))
            .collect::<String>()
    };
    assert_becomes_skipped(&p, "check");
    let complete = warnings(cargo(&p, "check").env("CARGO_FORK_SKIP_UNCHANGED", "false"));
    assert!(complete.contains("unused manifest key"), "{complete}");
    assert!(complete.contains("`unused` is never used"), "{complete}");
    assert_eq!(warnings(&mut cargo(&p, "check")), complete);
    assert_becomes_skipped(&p, "check --quiet");

    // They don't become a success if they are errors.
    for _ in 0..3 {
        cargo(&p, "check")
            .env("CARGO_BUILD_WARNINGS", "deny")
            .with_status(101)
            .with_stderr_contains("[ERROR] warnings are denied by `build.warnings` configuration")
            .run();
    }
}

/// Such a build script depends on all files of the package.
#[cargo_test]
fn build_script_without_inputs() {
    let p = project()
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", "")
        .file("assets/a/b.txt", "")
        .build();
    let empty = p.root().join("assets/empty/deeper");
    std::fs::create_dir_all(&empty).unwrap();
    assert_becomes_skipped(&p, "build");
    let changes: [&dyn Fn(); 4] = [
        &|| p.change_file("assets/a/b.txt", "changed"),
        &|| p.change_file("assets/a/new.txt", ""),
        &|| std::fs::write(empty.join("new.txt"), "").unwrap(),
        &|| std::fs::remove_file(p.root().join("assets/a/new.txt")).unwrap(),
    ];
    for (i, change) in changes.iter().enumerate() {
        change();
        assert!(!is_skipped(&mut cargo(&p, "build")), "change {i}");
        assert_becomes_skipped(&p, "build");
    }
}

#[cargo_test]
fn run_starts_the_program() {
    let p = project()
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    let args = std::env::args().skip(1).collect::<Vec<_>>();
                    println!("{args:?} {} {}", env!("FROM_SCRIPT"), std::env::var("CARGO_PKG_NAME").unwrap());
                    std::process::exit(args.len() as i32);
                }
            "#,
        )
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-changed=build.rs\ncargo::rustc-env=FROM_SCRIPT=1"); }"#,
        )
        .build();
    let run = |args: &str, code: i32, stdout: &str| {
        cargo(&p, args)
            .with_status(code)
            .with_stdout_data(format!("{stdout}\n"))
            .run()
    };
    run("run", 0, "[] 1 foo");
    std::thread::sleep(Duration::from_millis(2100));
    for _ in 0..2 {
        run("run", 0, "[] 1 foo");
        run("run a b", 2, r#"["a", "b"] 1 foo"#);
    }
    let output = run("run a b", 2, r#"["a", "b"] 1 foo"#);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("nothing changed"), "{stderr}");
    assert!(stderr.contains("     Running `"), "{stderr}");
    // Elsewhere, the program replaces Cargo.
    if cfg!(windows) {
        assert!(stderr.contains("exit code: 2"), "{stderr}");
    }

    p.change_file("src/main.rs", r#"fn main() { println!("new") }"#);
    run("run", 0, "new");
}

#[cargo_test]
fn doc_says_where_it_is() {
    let p = simple();
    assert_becomes_skipped(&p, "doc --lib");
    cargo(&p, "doc --lib")
        .with_stderr_contains("[GENERATED] [ROOT]/foo/target/doc/foo/index.html")
        .run();
    std::fs::remove_file(p.root().join("target/doc/foo/index.html")).unwrap();
    assert!(!is_skipped(&mut cargo(&p, "doc --lib")));
}

/// The arguments after `--` don't matter for compiling.
#[cargo_test]
fn run_with_other_arguments() {
    let p = project()
        .file(
            "src/main.rs",
            r#"fn main() { println!("{:?}", std::env::args().skip(1).collect::<Vec<_>>()) }"#,
        )
        .build();
    assert_becomes_skipped(&p, "run -- a");
    for (args, stdout) in [
        ("run -- --config -Z b", r#"["--config", "-Z", "b"]"#),
        ("run --", "[]"),
    ] {
        cargo(&p, args)
            .with_stderr_contains("[..]nothing changed")
            .with_stdout_data(format!("{stdout}\n"))
            .run();
    }
}

#[cargo_test]
fn other_commands_that_only_compile() {
    let p = simple();
    for args in ["test --no-run", "rustc --lib -- --cfg=x", "rustdoc --lib"] {
        assert_becomes_skipped(&p, args);
    }
    cargo(&p, "test --no-run")
        .with_stderr_contains("[EXECUTABLE] unittests src/lib.rs (target/debug/[..]")
        .run();
    // This has to run the tests.
    for _ in 0..3 {
        cargo(&p, "test --lib")
            .with_stdout_contains("test result: ok.[..]")
            .run();
    }
}

/// `cargo clippy` sets other variables than `cargo check`.
#[cargo_test]
fn environments_do_not_replace_each_other() {
    let p = simple();
    assert_becomes_skipped(&p, "check");
    cargo(&p, "check").env("OTHER", "1").run();
    assert!(is_skipped(cargo(&p, "check").env("OTHER", "1")));
    assert!(is_skipped(&mut cargo(&p, "check")));
}

/// These are printed before Cargo looks for changes.
#[cargo_test]
fn earlier_warnings_are_printed_once() {
    let p = project()
        .file("src/lib.rs", "")
        .file(".cargo/config.toml", "[alias]\nbuild = 'check'")
        .build();
    assert_becomes_skipped(&p, "build");
    let output = cargo(&p, "build").run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.matches("user-defined alias").count(), 1, "{stderr}");
}
