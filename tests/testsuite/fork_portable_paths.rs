//! Tests for the fork's `portable-paths` deviation: units built at two
//! different paths are identical, and seeding reuses workspace units across
//! checkouts keyed by content.

use std::fs;
use std::path::{Path, PathBuf};

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, ProjectBuilder, fork_stock_mode, git, paths, project};

/// Whether artifacts are expected to be byte-identical across paths here.
/// Not checked on Windows: MSVC objects may record their own path (CodeView
/// `S_OBJNAME`) even without debuginfo, which seeding then rejects.
const IDENTICAL: bool = !cfg!(windows);
/// Linked outputs (bins, dylibs, proc macros) are identical across checkouts
/// too, except on macOS: ld64 records absolute paths of the objects it links
/// (debug map, and in proc-macro dylibs), so seeding rightly refuses them.
const LINKED_IDENTICAL: bool = IDENTICAL && !cfg!(target_os = "macos");

/// Lets this test's checkouts find each other through `CARGO_HOME` (off in
/// the testsuite, whose projects look alike).
const RECORDS: &str = "__CARGO_FORK_TEST_RECORDS";

/// A registry package that includes a file its build script generated, the
/// way serde does (`include!(concat!(env!("OUT_DIR"), ...))`).
fn publish() {
    Package::new("genlib", "1.0.0")
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(
                        format!("{out}/gen.rs"),
                        "pub fn generated() -> u32 { 40 }",
                    )
                    .unwrap();
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/gen.rs"));"#,
        )
        .publish();
}

/// A workspace with a library, a binary, a path dependency inside the
/// workspace and a build script that generates code.
fn workspace(p: ProjectBuilder) -> ProjectBuilder {
    p.file(
        "Cargo.toml",
        r#"
            [workspace]
            members = ["app", "lib1"]
            resolver = "2"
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
            lib1 = { path = "../lib1" }
            genlib = "1.0"
        "#,
    )
    .file(
        "app/build.rs",
        r#"
            fn main() {
                let out = std::env::var("OUT_DIR").unwrap();
                std::fs::write(format!("{out}/two.rs"), "2").unwrap();
            }
        "#,
    )
    .file(
        "app/src/main.rs",
        r#"
            fn main() {
                let two: u32 = include!(concat!(env!("OUT_DIR"), "/two.rs"));
                println!("{} {}", lib1::add(genlib::generated(), two), lib1::file());
            }
        "#,
    )
    .file(
        "lib1/Cargo.toml",
        &cargo_test_support::basic_lib_manifest("lib1"),
    )
    .file(
        "lib1/src/lib.rs",
        r#"
            pub fn add(a: u32, b: u32) -> u32 { a + b }
            pub fn file() -> &'static str { file!() }
        "#,
    )
}

/// The same workspace at two paths of different lengths, not in git.
fn two_copies() -> (Project, Project) {
    publish();
    let a = workspace(project().at("a")).build();
    let b = workspace(project().at("a-much-longer-path/b")).build();
    (a, b)
}

/// The rlibs and rmetas in a build directory, by path relative to it.
fn libraries(build_root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "incremental") {
                    continue;
                }
                walk(&path, root, out);
            } else if path
                .extension()
                .is_some_and(|e| e == "rlib" || e == "rmeta")
            {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(build_root, build_root, &mut out);
    out.sort();
    out
}

fn mentions(data: &[u8], path: &Path) -> bool {
    let needle = path.to_str().unwrap().as_bytes();
    data.windows(needle.len()).any(|w| w == needle)
}

fn run(p: &Project, profile: &str) -> String {
    let exe = p
        .root()
        .join("target")
        .join(profile)
        .join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    assert!(out.status.success(), "{}", exe.display());
    String::from_utf8(out.stdout).unwrap()
}

#[cargo_test]
fn remaps_units_without_debuginfo() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, _) = two_copies();
    // Release has no debuginfo: every unit is remapped, workspace members and
    // the registry package that includes generated code alike.
    a.cargo("build --release -v")
        .env(RECORDS, "1")
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name lib1 [..]--remap-path-prefix=[ROOT]/a=.[..]",
        )
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name genlib [..]--remap-path-prefix=[ROOT]/a=.[..]",
        )
        .run();
    // In the dev profile only units without debuginfo: build scripts (and
    // proc macros), and `check` (first: after a build,
    // `cross-command-reuse` would use the build's units).
    a.cargo("check -v")
        .env(RECORDS, "1")
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name lib1 [..]--remap-path-prefix=[ROOT]/a=.[..]",
        )
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name build_script_build [..]--remap-path-prefix=[ROOT]/a=.[..]",
        )
        .run();
    // The build script built for `check` is the same unit as for `build`.
    a.cargo("build -v")
        .env(RECORDS, "1")
        .with_stderr_line_without(
            &["[RUNNING] `rustc --crate-name lib1 "],
            &["--remap-path-prefix"],
        )
        .run();
    assert_eq!(run(&a, "release"), "42 lib1/src/lib.rs\n");
}

#[cargo_test]
fn portable_debuginfo_is_opt_in() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, _) = two_copies();
    a.cargo("build -v").env(RECORDS, "1")
        .env("CARGO_FORK_ENABLE", "portable-debuginfo")
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name lib1 [..]--remap-path-prefix=[ROOT]/a=.[..]-C debuginfo=2 [..]",
        )
        .with_stderr_contains(
            "[RUNNING] `rustc --crate-name app [..]--remap-path-prefix=[ROOT]/a=.[..]",
        )
        .run();
    // `file!()` of a workspace member is relative already; it doesn't change.
    assert_eq!(run(&a, "debug"), "42 lib1/src/lib.rs\n");
}

#[cargo_test]
fn stock_mode_and_opt_out_do_not_remap() {
    let (a, _) = two_copies();
    for (key, value) in [
        ("CARGO_FORK_MODE", "stock"),
        ("CARGO_FORK_DISABLE", "portable-paths"),
    ] {
        a.cargo("build --release -v")
            .env(RECORDS, "1")
            .env(key, value)
            .with_stderr_does_not_contain("[..]--remap-path-prefix[..]")
            .run();
    }
}

#[cargo_test]
fn explicit_settings_win() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, _) = two_copies();
    // A user's own remap (or coverage) in RUSTFLAGS: only theirs is passed.
    a.cargo("build --release -v")
        .env(RECORDS, "1")
        .env("RUSTFLAGS", "--remap-path-prefix=/nowhere=/x")
        .with_stderr_does_not_contain("[..]--remap-path-prefix=[ROOT]/a=.[..]")
        .with_stderr_contains("[..]--remap-path-prefix=/nowhere=/x[..]")
        .run();
    // So does the profile's `trim-paths`.
    a.cargo("build --release -v -Ztrim-paths")
        .env(RECORDS, "1")
        .masquerade_as_nightly_cargo(&["trim-paths"])
        .env("CARGO_PROFILE_RELEASE_TRIM_PATHS", "object")
        // trim-paths remaps the workspace itself, first; ours would follow
        // its sysroot rule.
        .with_stderr_line_without(
            &[
                "[RUNNING] `rustc --crate-name lib1 ",
                "--remap-path-scope=object",
            ],
            &["/rustc/[..]--remap-path-prefix=[ROOT]/a=."],
        )
        .run();
}

#[cargo_test]
fn identical_at_two_paths() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, b) = two_copies();
    a.cargo("build --release").env(RECORDS, "1").run();
    b.cargo("build --release")
        .env(RECORDS, "1")
        .env("CARGO_FORK_DISABLE", "shared-store")
        .run();
    let (la, lb) = (
        libraries(&a.root().join("target/release/build")),
        libraries(&b.root().join("target/release/build")),
    );
    let names: Vec<_> = la.iter().map(|(p, _)| p.clone()).collect();
    assert_eq!(
        names,
        lb.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        "unit directories must not depend on the path"
    );
    assert!(names.iter().any(|p| p.starts_with("lib1")), "{names:?}");
    assert!(names.iter().any(|p| p.starts_with("genlib")), "{names:?}");
    for ((name, da), (_, db)) in la.iter().zip(&lb) {
        assert!(
            !mentions(da, a.root().as_path()),
            "{} names its checkout",
            name.display()
        );
        if IDENTICAL {
            assert!(da == db, "{} differs between the checkouts", name.display());
        }
    }

    // Without the deviation the workspace library names its checkout.
    a.cargo("build --release")
        .env(RECORDS, "1")
        .env("CARGO_FORK_DISABLE", "portable-paths")
        .run();
    let plain = libraries(&a.root().join("target/release/build"));
    assert!(
        plain
            .iter()
            .any(|(name, data)| name.starts_with("lib1") && mentions(data, a.root().as_path())),
        "the check above would prove nothing"
    );
}

#[cargo_test]
fn workspace_units_are_seeded_between_copies() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, b) = two_copies();
    a.cargo("build --release").env(RECORDS, "1").run();
    // `b` isn't a git worktree of `a`; `a` recorded itself in CARGO_HOME.
    let mut build = b.cargo("build --release -v");
    build.env(RECORDS, "1");
    if IDENTICAL {
        build
            .with_stderr_contains("[SEEDED] [..] units from ../../a ([..])")
            .with_stderr_contains("[FRESH] lib1 v0.5.0 ([ROOT]/a-much-longer-path/b/lib1)")
            .with_stderr_contains("[FRESH] app v0.1.0 ([ROOT]/a-much-longer-path/b/app)")
            .with_stderr_does_not_contain("[COMPILING] [..]");
    }
    build.run();
    assert_eq!(run(&b, "release"), "42 lib1/src/lib.rs\n");
    // The seeded build is a normal one: nothing to do the second time.
    b.cargo("build --release")
        .env(RECORDS, "1")
        .with_stderr_does_not_contain("[COMPILING] [..]")
        .run();
}

#[cargo_test]
fn changed_sources_are_rebuilt() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    let (a, b) = two_copies();
    a.cargo("build --release").env(RECORDS, "1").run();
    b.change_file(
        "lib1/src/lib.rs",
        r#"
            pub fn add(a: u32, b: u32) -> u32 { a + b + 1 }
            pub fn file() -> &'static str { file!() }
        "#,
    );
    let mut build = b.cargo("build --release -v");
    build.env(RECORDS, "1");
    if IDENTICAL {
        build
            .with_stderr_contains("[SEEDED] [..]")
            .with_stderr_contains("[DIRTY] lib1 v0.5.0 ([..]): [..]lib1/src/lib.rs[..]")
            .with_stderr_contains("[COMPILING] lib1 v0.5.0 ([..])")
            .with_stderr_contains("[COMPILING] app v0.1.0 ([..])");
    }
    build.run();
    assert_eq!(run(&b, "release"), "43 lib1/src/lib.rs\n");
}

#[cargo_test]
fn units_embedding_their_path_are_not_seeded() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    publish();
    let mk = |at: &str| {
        workspace(project().at(at))
            .file(
                "lib1/src/lib.rs",
                r#"
                    pub fn add(a: u32, b: u32) -> u32 { a + b }
                    pub fn file() -> &'static str { env!("CARGO_MANIFEST_DIR") }
                "#,
            )
            .build()
    };
    let a = mk("a");
    let b = mk("a-much-longer-path/b");
    a.cargo("build --release").env(RECORDS, "1").run();
    b.cargo("build --release -v")
        .env(RECORDS, "1")
        .with_stderr_contains("[..]contains a path of the other checkout[..]")
        .with_stderr_contains("[COMPILING] lib1 v0.5.0 ([..])")
        .run();
    let out = run(&b, "release");
    assert_eq!(
        out.trim_end(),
        format!("42 {}", b.root().join("lib1").display()),
        "the binary must name its own checkout"
    );
}

#[cargo_test]
fn mtime_freshness_does_not_seed_path_units() {
    let (a, b) = two_copies();
    a.cargo("build --release").env(RECORDS, "1").run();
    b.cargo("build --release -v")
        .env(RECORDS, "1")
        .env("CARGO_BUILD_FINGERPRINT", "mtime")
        .with_stderr_contains("[COMPILING] lib1 v0.5.0 ([..])")
        .with_stderr_contains("[COMPILING] app v0.1.0 ([..])")
        .run();
}

#[cargo_test]
fn dev_workspace_units_are_seeded_between_worktrees_with_opt_in() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    publish();
    let (p, repo) = git::new_repo("wt0", |p| workspace(p));
    p.cargo("build")
        .env("CARGO_FORK_ENABLE", "portable-debuginfo")
        .run();
    let wt1 = paths::root().join("wt1");
    repo.worktree("wt1", &wt1, None).unwrap();
    // Without the opt-in, workspace units with debuginfo aren't portable.
    p.cargo("build -v")
        .cwd(&wt1)
        .env("CARGO_TARGET_DIR", wt1.join("plain"))
        .with_stderr_contains("[COMPILING] lib1 v0.5.0 ([ROOT]/wt1/lib1)")
        .run();
    let mut build = p.cargo("build -v");
    build
        .cwd(&wt1)
        .env("CARGO_FORK_ENABLE", "portable-debuginfo");
    if LINKED_IDENTICAL {
        build
            .with_stderr_contains("[SEEDED] [..] units from ../wt0 ([..])")
            .with_stderr_contains("[FRESH] lib1 v0.5.0 ([ROOT]/wt1/lib1)")
            .with_stderr_does_not_contain("[COMPILING] [..]");
    }
    build.run();
    let exe = wt1.join(format!("target/debug/app{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "42 lib1/src/lib.rs\n"
    );
}

#[cargo_test]
fn proc_macro_including_generated_code_needs_the_build_dir_in_the_workspace() {
    // Tests a deviation; the testsuite's stock mode turns it off.
    if fork_stock_mode() {
        return;
    }
    // A proc macro's metadata is compressed, so the path of the file it
    // includes from `OUT_DIR` can't be found by searching its bytes.
    Package::new("genmac", "1.0.0")
        .proc_macro(true)
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/n.rs"), "40").unwrap();
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                extern crate proc_macro;
                use proc_macro::TokenStream;
                const N: u32 = include!(concat!(env!("OUT_DIR"), "/n.rs"));
                #[proc_macro]
                pub fn forty(_: TokenStream) -> TokenStream { N.to_string().parse().unwrap() }
            "#,
        )
        .publish();
    let mk = |at: &str| {
        project()
            .at(at)
            .file(
                "Cargo.toml",
                r#"
                    [package]
                    name = "app"
                    version = "0.1.0"
                    edition = "2021"

                    [dependencies]
                    genmac = "1.0"
                "#,
            )
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", genmac::forty!()); }"#,
            )
            .build()
    };
    let (a, b) = (mk("a"), mk("a-much-longer-path/b"));
    // Build dirs outside the workspaces: `OUT_DIR` isn't remapped.
    let build_dir = |p: &Project| {
        let name = p.root().file_name().unwrap().to_str().unwrap().to_owned();
        p.root().parent().unwrap().join(format!("{name}-build"))
    };
    a.cargo("build --release")
        .env(RECORDS, "1")
        .env("CARGO_BUILD_BUILD_DIR", build_dir(&a))
        .run();
    b.cargo("build --release -v")
        .env(RECORDS, "1")
        .env("CARGO_BUILD_BUILD_DIR", build_dir(&b))
        .with_stderr_contains("[..]1 not seeded: includes generated code by its absolute path")
        .with_stderr_contains("[COMPILING] genmac v1.0.0")
        .run();
    // With the build dir inside the workspace (the default), it is remapped
    // and reused.
    a.cargo("build --release").env(RECORDS, "1").run();
    let mut build = b.cargo("build --release -v");
    build.env(RECORDS, "1");
    if LINKED_IDENTICAL {
        build
            .with_stderr_contains("[FRESH] genmac v1.0.0")
            .with_stderr_does_not_contain("[COMPILING] genmac[..]");
    }
    build.run();
}
