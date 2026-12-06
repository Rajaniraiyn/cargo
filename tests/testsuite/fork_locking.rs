//! Tests for the fork's `locking` deviation: per-unit build locks.
//!
//! See `src/compiler/unit_locks.rs` for the design.

use std::fmt::Write as _;
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use crate::prelude::*;
use cargo_test_support::{Project, execs, fork_stock_mode, project, retry};

/// Waits for `child`, killing it and failing the test if it takes longer than
/// `limit` (a hang is what a deadlock looks like).
fn wait_or_kill(mut child: Child, limit: Duration, what: &str) -> Output {
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > limit {
            child.kill().unwrap();
            let out = child.wait_with_output().unwrap();
            panic!(
                "`{what}` hung for {limit:?} (deadlock?)\nstderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn spawn(p: &Project, args: &str, envs: &[(&str, &str)]) -> Child {
    let mut execs = p.cargo(args);
    for (k, v) in envs {
        execs.env(k, v);
    }
    execs
        .build_command()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Counts the rustc invocations in `-v` output that compile crate `name`.
fn rustc_runs(stderr: &str, name: &str) -> usize {
    let needle = format!("rustc --crate-name {name} ");
    stderr
        .lines()
        .filter(|l| l.contains("Running `") && l.contains(&needle))
        .count()
}

/// rust-lang/cargo#17508: two `cargo check`s of a workspace from a clean
/// state, which deadlock 7 times out of 8 with `-Zfine-grain-locking`.
/// Here they must never hang, and every unit must be built exactly once.
#[cargo_test]
fn concurrent_checks_do_not_deadlock() {
    const DEPS: usize = 8;
    let mut p = project().file(
        "Cargo.toml",
        r#"
            [workspace]
            members = ["app", "dep*"]
            resolver = "3"
        "#,
    );
    let mut app_deps = String::new();
    for i in 1..=DEPS {
        let mut lib = String::new();
        for k in 1..=60 {
            writeln!(
                lib,
                "pub fn f{k}(x: u64) -> u64 {{ (0..{}).fold(x, |a, b| a.wrapping_mul(31).rotate_left(b) ^ {k}) }}",
                k % 40 + 1
            )
            .unwrap();
        }
        p = p
            .file(
                &format!("dep{i}/Cargo.toml"),
                &format!("[package]\nname = \"dep{i}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )
            .file(&format!("dep{i}/src/lib.rs"), &lib);
        writeln!(app_deps, "dep{i} = {{ path = \"../dep{i}\" }}").unwrap();
    }
    let p = p
        .file(
            "app/Cargo.toml",
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{app_deps}"
            ),
        )
        .file(
            "app/src/main.rs",
            "fn main() { println!(\"{}\", dep1::f1(1) ^ dep8::f1(8)); }",
        )
        .build();

    for attempt in 0..4 {
        p.root().join("target").rm_rf();
        let a = spawn(&p, "check -p app -v", &[]);
        let b = spawn(&p, "check -p app -v", &[]);
        let a = wait_or_kill(a, Duration::from_secs(120), "cargo check (a)");
        let b = wait_or_kill(b, Duration::from_secs(120), "cargo check (b)");
        let (ea, eb) = (stderr(&a), stderr(&b));
        assert!(a.status.success(), "attempt {attempt}: a failed:\n{ea}");
        assert!(b.status.success(), "attempt {attempt}: b failed:\n{eb}");
        for i in 1..=DEPS {
            let name = format!("dep{i}");
            assert_eq!(
                rustc_runs(&ea, &name) + rustc_runs(&eb, &name),
                1,
                "attempt {attempt}: {name} must be built exactly once\na:\n{ea}\nb:\n{eb}"
            );
        }
    }
}

/// A project whose dev-dependency `slow` has a build script that blocks
/// until the file `ready` exists, so `cargo test` holds a unit while
/// building it.
fn blocking_dev_dep_project() -> Project {
    let ready = cargo_test_support::paths::root().join("ready");
    let started = cargo_test_support::paths::root().join("started");
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dev-dependencies]
                slow = { path = "slow" }
            "#,
        )
        .file("src/lib.rs", "pub fn foo() {}")
        .file("src/main.rs", "fn main() { foo::foo() }")
        .file("slow/Cargo.toml", &basic_manifest_with_build("slow"))
        .file("slow/src/lib.rs", "")
        .file(
            "slow/build.rs",
            &format!(
                r#"
                    fn main() {{
                        std::fs::write({started:?}, "").unwrap();
                        let start = std::time::Instant::now();
                        while !std::path::Path::new({ready:?}).exists() {{
                            assert!(start.elapsed().as_secs() < 120, "never released");
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }}
                    }}
                "#
            ),
        )
        .build()
}

fn basic_manifest_with_build(name: &str) -> String {
    format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n"
    )
}

/// `cargo check` and `cargo build` run while `cargo test` is busy building,
/// instead of waiting for its lock on the whole build directory.
#[cargo_test]
fn commands_run_while_another_builds() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `locking` deviation, which stock mode turns off");
        return;
    }
    let p = blocking_dev_dep_project();
    let tests = spawn(&p, "test --no-run", &[]);
    retry(100, || {
        cargo_test_support::paths::root()
            .join("started")
            .exists()
            .then_some(())
    });

    p.cargo("check")
        .with_stderr_does_not_contain("[..]Blocking[..]")
        .run();
    p.cargo("build")
        .with_stderr_does_not_contain("[..]Blocking[..]")
        .run();

    std::fs::write(cargo_test_support::paths::root().join("ready"), "").unwrap();
    let out = wait_or_kill(tests, Duration::from_secs(120), "cargo test");
    assert!(out.status.success(), "{}", stderr(&out));
}

/// In stock mode the same `cargo check` waits for the whole build directory.
#[cargo_test]
fn stock_mode_locks_the_whole_build_directory() {
    let p = blocking_dev_dep_project();
    let tests = spawn(&p, "test --no-run", &[("CARGO_FORK_MODE", "stock")]);
    retry(100, || {
        cargo_test_support::paths::root()
            .join("started")
            .exists()
            .then_some(())
    });

    let check = spawn(&p, "check", &[("CARGO_FORK_MODE", "stock")]);
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(cargo_test_support::paths::root().join("ready"), "").unwrap();
    let check = wait_or_kill(check, Duration::from_secs(120), "cargo check");
    let tests = wait_or_kill(tests, Duration::from_secs(120), "cargo test");
    assert!(tests.status.success(), "{}", stderr(&tests));
    execs()
        .with_stderr_contains("[BLOCKING] waiting for file lock on build directory")
        .run_output(&check);
}

/// Two commands that need the same dirty unit: one builds it, the other
/// waits for it and reuses it, including a build script run.
#[cargo_test]
fn single_flight() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `locking` deviation, which stock mode turns off");
        return;
    }
    let ready = cargo_test_support::paths::root().join("ready");
    let started = cargo_test_support::paths::root().join("started");
    let runs = cargo_test_support::paths::root().join("runs");
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = { path = "dep" }
            "#,
        )
        .file("src/lib.rs", "pub fn foo() -> u32 { dep::dep() }")
        .file("dep/Cargo.toml", &basic_manifest_with_build("dep"))
        .file("dep/src/lib.rs", "pub fn dep() -> u32 { 1 }")
        .file(
            "dep/build.rs",
            &format!(
                r#"
                    use std::io::Write;
                    fn main() {{
                        println!("cargo::rerun-if-changed=build.rs");
                        let mut f = std::fs::OpenOptions::new()
                            .append(true).create(true).open({runs:?}).unwrap();
                        writeln!(f, "run").unwrap();
                        std::fs::write({started:?}, "").unwrap();
                        let start = std::time::Instant::now();
                        while !std::path::Path::new({ready:?}).exists() {{
                            assert!(start.elapsed().as_secs() < 120, "never released");
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }}
                    }}
                "#
            ),
        )
        .build();

    let a = spawn(&p, "check -v", &[]);
    retry(100, || started.exists().then_some(()));
    let b = spawn(&p, "check -v", &[]);
    std::thread::sleep(Duration::from_millis(2000));
    std::fs::write(&ready, "").unwrap();
    let a = wait_or_kill(a, Duration::from_secs(120), "cargo check (a)");
    let b = wait_or_kill(b, Duration::from_secs(120), "cargo check (b)");
    let (ea, eb) = (stderr(&a), stderr(&b));
    assert!(a.status.success(), "a failed:\n{ea}");
    assert!(b.status.success(), "b failed:\n{eb}");
    assert!(
        eb.contains("Blocking waiting for file lock on build unit `dep`"),
        "b should have waited for a:\n{eb}"
    );
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap().lines().count(),
        1,
        "the build script must run once\na:\n{ea}\nb:\n{eb}"
    );
    assert_eq!(rustc_runs(&ea, "dep") + rustc_runs(&eb, "dep"), 1);
    assert_eq!(rustc_runs(&ea, "foo") + rustc_runs(&eb, "foo"), 1);
}

/// Two commands whose environments differ in a way a build script tracks
/// (`rerun-if-env-changed`), so neither can use the other's output, and each
/// already holds a unit the other must rebuild. Neither may hang or fail: if
/// they end up waiting for each other, the younger one lets go of everything
/// and restarts with the whole build directory locked, as stock Cargo would
/// have run it.
#[cargo_test]
fn crossed_rebuilds_both_succeed() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `locking` deviation, which stock mode turns off");
        return;
    }
    let script = r#"
        fn main() {
            println!("cargo::rerun-if-env-changed=FOO");
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    "#;
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["app", "x", "y"]
                resolver = "3"
            "#,
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                x = { path = "../x" }
                y = { path = "../y" }
            "#,
        )
        .file("app/src/lib.rs", "")
        .file("x/Cargo.toml", &basic_manifest_with_build("x"))
        .file("x/src/lib.rs", "")
        .file("x/build.rs", script)
        .file("y/Cargo.toml", &basic_manifest_with_build("y"))
        .file("y/src/lib.rs", "")
        .file("y/build.rs", script)
        .build();

    let mut total_restarts = 0;
    let mut last = String::new();
    for _ in 0..3 {
        // `x` is built for FOO=1, `y` for FOO=2.
        p.cargo("check -p x").env("FOO", "1").run();
        p.cargo("check -p y").env("FOO", "2").run();
        // Both plan (each keeps the unit it finds fresh) before either
        // builds, so each needs a unit the other holds.
        let env = [
            ("__CARGO_FORK_LOCK_GRACE_MS", "1000"),
            ("__CARGO_TEST_FORK_LOCK_PAUSE_MS", "3000"),
        ];
        // `-v` says why, if a command doesn't use per-unit locks.
        let a = spawn(&p, "check -v", &[("FOO", "1"), env[0], env[1]]);
        let b = spawn(&p, "check -v", &[("FOO", "2"), env[0], env[1]]);
        let a = wait_or_kill(a, Duration::from_secs(120), "cargo check (a)");
        let b = wait_or_kill(b, Duration::from_secs(120), "cargo check (b)");
        for (name, out) in [("a", &a), ("b", &b)] {
            assert!(
                out.status.success(),
                "cargo check ({name}) failed\na:\n{}\nb:\n{}",
                stderr(&a),
                stderr(&b)
            );
        }
        let restarts = [&a, &b]
            .iter()
            .filter(|out| stderr(out).contains("Restarting"))
            .count();
        assert!(restarts <= 1, "a:\n{}\nb:\n{}", stderr(&a), stderr(&b));
        total_restarts += restarts;
        last = format!("a:\n{}\nb:\n{}", stderr(&a), stderr(&b));
    }
    assert!(
        total_restarts > 0,
        "the rebuilds never crossed; last round:\n{last}"
    );
}

/// A command that plans to rebuild a unit must not touch it while it only
/// holds it shared: stock Cargo truncates a dirty unit's fingerprint while
/// planning, which made a concurrent command that found the unit fresh see
/// it as dirty and rebuild it too.
#[cargo_test]
fn planning_leaves_units_in_use_alone() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `locking` deviation, which stock mode turns off");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest_with_build("x"))
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            // The output depends on FOO, so that `x` is recompiled (fork
            // `early-cutoff` skips that when the output is the same).
            r#"fn main() {
                println!("cargo::rerun-if-env-changed=FOO");
                println!("cargo::rustc-env=FOO_SEEN={}", std::env::var("FOO").unwrap());
            }"#,
        )
        .build();
    p.cargo("check").env("FOO", "1").run();

    // Both plan before either builds: `b` finds `x` dirty, `a` finds it fresh.
    let pause = ("__CARGO_TEST_FORK_LOCK_PAUSE_MS", "3000");
    // `b` plans first.
    let b = spawn(&p, "check -v", &[("FOO", "2"), pause]);
    std::thread::sleep(Duration::from_millis(1000));
    let a = spawn(&p, "check -v", &[("FOO", "1"), pause]);
    let a = wait_or_kill(a, Duration::from_secs(120), "cargo check (a)");
    let b = wait_or_kill(b, Duration::from_secs(120), "cargo check (b)");
    let (ea, eb) = (stderr(&a), stderr(&b));
    assert!(
        a.status.success() && b.status.success(),
        "a:\n{ea}\nb:\n{eb}"
    );
    assert!(ea.contains("Fresh x"), "a:\n{ea}\nb:\n{eb}");
    assert_eq!(rustc_runs(&ea, "x"), 0, "a:\n{ea}\nb:\n{eb}");
    assert_eq!(rustc_runs(&eb, "x"), 1, "a:\n{ea}\nb:\n{eb}");
}
