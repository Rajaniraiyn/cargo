//! Tests for seeding a new worktree's build directory from another checkout
//! (the first phase of the fork's `shared-store` deviation).

use std::fs;
use std::path::{Path, PathBuf};

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, fork_stock_mode, git, paths, str};

/// Whether libraries are seeded on this platform. On Windows object files
/// record their own absolute path, so libraries fail the path check (until
/// `portable-paths`); seeding must then leave the build unchanged.
const SEEDS: bool = !cfg!(windows);

/// Publishes the registry packages the workspace uses:
///
/// - `leaf`: a plain library;
/// - `gen`: a build script that writes into `OUT_DIR` and prints it (as a
///   link search path) and a cfg;
/// - `embeds`: a library that embeds its `OUT_DIR`, so it names the checkout.
fn publish() {
    Package::new("leaf", "1.0.0")
        .file("src/lib.rs", "pub fn leaf() -> u32 { 1 }")
        .publish();
    Package::new("gen", "1.0.0")
        .dep("leaf", "1.0")
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/data.txt"), "generated").unwrap();
                    println!("cargo::rerun-if-changed=build.rs");
                    println!("cargo::rustc-link-search=native={out}");
                    println!("cargo::rustc-check-cfg=cfg(gen_ok)");
                    println!("cargo::rustc-cfg=gen_ok");
                }
            "#,
        )
        .file(
            "src/lib.rs",
            "#[cfg(gen_ok)] pub fn generated() -> u32 { leaf::leaf() + 1 }",
        )
        .publish();
    Package::new("embeds", "1.0.0")
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", r#"pub const OUT: &str = env!("OUT_DIR");"#)
        .publish();
}

/// A workspace in git repository `wt0`, with a path dependency, that was
/// built; and a second worktree `wt1` of it.
fn setup() -> (Project, PathBuf) {
    publish();
    let (p, repo) = git::new_repo("wt0", |p| {
        p.file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"

                [dependencies]
                gen = "1.0"
                embeds = "1.0"
                local = { path = "local" }
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{} {} {}", gen::generated(), local::local(), embeds::OUT);
                }
            "#,
        )
        .file(
            "local/Cargo.toml",
            &cargo_test_support::basic_lib_manifest("local"),
        )
        .file("local/src/lib.rs", "pub fn local() -> u32 { 3 }")
    });
    p.cargo("build").run();
    let wt1 = paths::root().join("wt1");
    repo.worktree("wt1", &wt1, None).unwrap();
    (p, wt1)
}

/// Runs the `foo` binary in `dir`, which prints its results and the
/// `OUT_DIR` of `embeds`; that must be in `checkout`.
fn assert_runs(dir: &Path, results: &str, checkout: &str) {
    let exe = dir.join(format!("foo{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    assert!(out.status.success(), "{}", exe.display());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let (got, out_dir) = stdout.trim_end().rsplit_once(' ').unwrap();
    assert_eq!(got, results, "{stdout}");
    let out_dir = Path::new(out_dir);
    assert!(
        out_dir.starts_with(paths::root().join(checkout)),
        "{stdout}"
    );
    assert!(out_dir.ends_with("out"), "{stdout}");
}

fn out_dir_of(build: &Path, pkg: &str) -> PathBuf {
    let pkg_dir = build.join(pkg);
    for entry in fs::read_dir(&pkg_dir).unwrap() {
        let dir = entry.unwrap().path();
        let root_output = dir.join("run/root-output");
        if root_output.exists() {
            return PathBuf::from(fs::read_to_string(root_output).unwrap());
        }
    }
    panic!("no build script run for {pkg} in {}", pkg_dir.display());
}

#[cargo_test]
fn worktree_is_seeded_and_fresh() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `shared-store` deviation, which stock mode turns off");
        return;
    }
    let (p, wt1) = setup();
    if !SEEDS {
        // Windows objects name their own path (CodeView `S_OBJNAME` with
        // MSVC, DWARF with windows-gnu), so registry libraries are rejected;
        // at most some build scripts are seeded (windows-gnu). The build must
        // be the same as without seeding.
        p.cargo("build -v")
            .cwd(&wt1)
            .with_stderr_contains("[..]contains a path of the other checkout[..]")
            .with_stderr_contains("[COMPILING] leaf v1.0.0")
            .with_stderr_contains("[COMPILING] gen v1.0.0")
            .run();
        assert_runs(&wt1.join("target/debug"), "2 3", "wt1");
        return;
    }

    // `leaf`, `gen` (lib, build script, its run) and the build script of
    // `embeds` are seeded. The `embeds` library names wt0's build directory,
    // so it is built here, like the workspace and its path dependency.
    p.cargo("build -v")
        .cwd(&wt1)
        .with_stderr_data(
            str![[r#"
[SEEDED] 6 units from [..]wt0 ([..])
[NOTE] seeded 6 units ([..] files) from [ROOT]/wt0
      1 not seeded: contains a path of the other checkout
      2 not seeded: workspace unit with debuginfo (see `portable-debuginfo`)
...
[FRESH] leaf v1.0.0
[FRESH] gen v1.0.0
[COMPILING] embeds v1.0.0
[COMPILING] local v0.5.0 ([ROOT]/wt1/local)
[COMPILING] foo v0.0.1 ([ROOT]/wt1)
...
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();

    // The program sees this worktree's paths.
    assert_runs(&wt1.join("target/debug"), "2 3", "wt1");

    // The build script's output now names this worktree's OUT_DIR.
    let build = wt1.join("target/debug/build");
    let out_dir = out_dir_of(&build, "gen");
    assert!(out_dir.starts_with(&wt1), "{}", out_dir.display());
    assert_eq!(
        fs::read_to_string(out_dir.join("data.txt")).unwrap(),
        "generated"
    );
    let run = out_dir.parent().unwrap().join("run");
    let stdout = fs::read_to_string(run.join("stdout")).unwrap();
    assert!(stdout.contains(&out_dir.display().to_string()), "{stdout}");
    assert!(!stdout.contains("wt0"), "{stdout}");

    // Nothing is rebuilt, and no further seeding happens.
    p.cargo("build")
        .cwd(&wt1)
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn stock_mode_does_not_seed() {
    let (p, wt1) = setup();
    p.cargo("build")
        .cwd(&wt1)
        .env("CARGO_FORK_MODE", "stock")
        .with_stderr_does_not_contain("[SEEDED][..]")
        .with_stderr_contains("[COMPILING] gen v1.0.0")
        .with_stderr_contains("[COMPILING] leaf v1.0.0")
        .run();
}

#[cargo_test]
fn disabled_deviation_does_not_seed() {
    let (p, wt1) = setup();
    p.cargo("build")
        .cwd(&wt1)
        .env("CARGO_FORK_DISABLE", "shared-store")
        .with_stderr_does_not_contain("[SEEDED][..]")
        .with_stderr_contains("[COMPILING] leaf v1.0.0")
        .run();
}

#[cargo_test]
fn custom_target_dir_is_seeded() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `shared-store` deviation, which stock mode turns off");
        return;
    }
    let (p, wt1) = setup();
    let custom = paths::root().join("custom");
    if !SEEDS {
        p.cargo("build --target-dir").arg(&custom).cwd(&wt1).run();
        assert_runs(&custom.join("debug"), "2 3", "custom");
        return;
    }
    p.cargo("build --target-dir")
        .arg(&custom)
        .cwd(&wt1)
        .with_stderr_data(
            str![[r#"
[UPDATING] `dummy-registry` index
[LOCKING] 4 packages to highest compatible versions
[SEEDED] 6 units from [..]wt0 ([..])
[COMPILING] embeds v1.0.0
[COMPILING] local v0.5.0 ([ROOT]/wt1/local)
[COMPILING] foo v0.0.1 ([ROOT]/wt1)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
            .unordered(),
        )
        .run();
    let out_dir = out_dir_of(&custom.join("debug/build"), "gen");
    assert!(out_dir.starts_with(&custom), "{}", out_dir.display());
    assert_runs(&custom.join("debug"), "2 3", "custom");
    // And the worktree's own target dir is left alone.
    assert!(!wt1.join("target").exists());
}

#[cargo_test]
fn the_source_is_not_changed() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `shared-store` deviation, which stock mode turns off");
        return;
    }
    let (p, wt1) = setup();
    let wt0_build = p.root().join("target/debug/build");
    let before = out_dir_of(&wt0_build, "gen");
    // With `-v`, so a failure shows why nothing was seeded.
    let mut build = p.cargo("build -v");
    build.cwd(&wt1);
    if SEEDS {
        build.with_stderr_contains("[SEEDED] 6 units from [..]");
    }
    build.run();
    assert_eq!(out_dir_of(&wt0_build, "gen"), before);
    p.cargo("build")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn busy_source_is_not_seeded() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `shared-store` deviation, which stock mode turns off");
        return;
    }
    let (p, wt1) = setup();
    // Another build holds wt0's build directory.
    let lock = fs::File::open(p.root().join("target/debug/.cargo-build-lock")).unwrap();
    lock.lock().unwrap();
    p.cargo("build -v")
        .cwd(&wt1)
        .with_stderr_contains("[NOTE] not seeding: a build is running in [ROOT]/wt0/target")
        .with_stderr_contains("[COMPILING] leaf v1.0.0")
        .with_stderr_does_not_contain("[SEEDED][..]")
        .run();
    drop(lock);
}

#[cfg(unix)]
#[cargo_test]
fn seeding_error_falls_back_to_building() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `shared-store` deviation, which stock mode turns off");
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let (p, wt1) = setup();
    // A file of a seedable unit that can't be read.
    let build = p.root().join("target/debug/build/leaf");
    let unit = fs::read_dir(&build)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let rlib = fs::read_dir(unit.join("out"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "rlib"))
        .unwrap();
    fs::set_permissions(&rlib, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&rlib).is_ok() {
        // Running as root: permissions don't stop reads.
        return;
    }
    p.cargo("build -v")
        .cwd(&wt1)
        .with_stderr_contains(
            "[NOTE] not seeding the build directory from another checkout: failed to read [..]",
        )
        .with_stderr_contains("[COMPILING] leaf v1.0.0")
        .with_stderr_contains("[COMPILING] gen v1.0.0")
        .with_stderr_does_not_contain("[SEEDED][..]")
        .run();
    fs::set_permissions(&rlib, fs::Permissions::from_mode(0o644)).unwrap();
    assert_runs(&wt1.join("target/debug"), "2 3", "wt1");
}

#[cargo_test]
fn changed_dependency_is_rebuilt() {
    // wt1 is on a branch that uses a different version: nothing of `leaf`
    // 1.0.0 is used, and the new version is built.
    let (p, wt1) = setup();
    Package::new("leaf", "1.0.1")
        .file("src/lib.rs", "pub fn leaf() -> u32 { 5 }")
        .publish();
    p.cargo("update leaf").cwd(&wt1).run();
    p.cargo("build")
        .cwd(&wt1)
        .with_stderr_data(
            str![[r#"
[COMPILING] leaf v1.0.1
[COMPILING] gen v1.0.0
[COMPILING] embeds v1.0.0
[COMPILING] local v0.5.0 ([ROOT]/wt1/local)
[COMPILING] foo v0.0.1 ([ROOT]/wt1)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s
...
"#]]
            .unordered(),
        )
        .run();
    assert_runs(&wt1.join("target/debug"), "6 3", "wt1");
}

#[cargo_test]
fn not_a_worktree_is_not_seeded() {
    publish();
    let p = cargo_test_support::project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.0.1"
                edition = "2015"

                [dependencies]
                leaf = "1.0"
            "#,
        )
        .file("src/main.rs", "fn main() { leaf::leaf(); }")
        .build();
    p.cargo("build -v")
        .with_stderr_does_not_contain("[..]seed[..]")
        .run();
}
