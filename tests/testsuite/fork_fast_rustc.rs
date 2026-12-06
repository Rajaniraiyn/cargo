//! Tests for this fork's `fast-rustc` and `embed-metadata` deviations.
//!
//! Each test sets `CARGO_FORK_MODE` itself (the testsuite may run with the fork
//! in either mode, see `__CARGO_FORK_TEST_MODE`), and the
//! stock tests check that nothing changes without the deviation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::prelude::*;
use cargo_test_support::{Execs, Project, basic_manifest, paths, project};

// ---------------------------------------------------------------------------
// fast-rustc: skipping the rustup proxy
// ---------------------------------------------------------------------------

/// A pretend rustup installation: a `rustc` proxy next to a `rustup` binary of
/// the same size, and a toolchain with its own `bin/rustc`. Every invocation is
/// appended to a log, so tests can tell which one ran.
struct FakeRustup {
    root: PathBuf,
}

const PROXY_SRC: &str = r#"
use std::io::Write;
use std::process::Command;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os("FAKE_LOG").unwrap())
        .unwrap();
    if args.len() == 2 && args[0] == "--print" && args[1] == "sysroot" {
        writeln!(log, "proxy-sysroot").unwrap();
        println!("{}", std::env::var("FAKE_SYSROOT").unwrap());
        return;
    }
    writeln!(log, "proxy").unwrap();
    let status = Command::new(std::env::var_os("REAL_RUSTC").unwrap())
        .args(&args)
        .status()
        .unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
"#;

const DIRECT_SRC: &str = r#"
use std::io::Write;
use std::process::Command;

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::var_os("FAKE_LOG").unwrap())
        .unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let first = std::env::split_paths(&path).next().unwrap_or_default();
    writeln!(
        log,
        "direct toolchain={} home={} path0={}",
        std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_default(),
        std::env::var("RUSTUP_HOME").unwrap_or_default(),
        first.display(),
    )
    .unwrap();
    let status = Command::new(std::env::var_os("REAL_RUSTC").unwrap())
        .args(&args)
        .status()
        .unwrap();
    std::process::exit(status.code().unwrap_or(1));
}
"#;

fn compile(src: &str, out: &Path) {
    let dir = out.parent().unwrap();
    fs::create_dir_all(dir).unwrap();
    let src_path = out.with_extension("rs");
    fs::write(&src_path, src).unwrap();
    let status = Command::new("rustc")
        .arg(&src_path)
        .arg("-o")
        .arg(out)
        .arg("--edition=2021")
        .status()
        .unwrap();
    assert!(status.success());
}

impl FakeRustup {
    fn new() -> FakeRustup {
        let root = paths::root().join("fake-rustup");
        let bin = root.join("bin");
        let exe = std::env::consts::EXE_SUFFIX;
        let proxy = bin.join(format!("rustup{exe}"));
        compile(PROXY_SRC, &proxy);
        fs::copy(&proxy, bin.join(format!("rustc{exe}"))).unwrap();
        let toolchain_bin = root.join("home/toolchains/fake-toolchain/bin");
        compile(DIRECT_SRC, &toolchain_bin.join(format!("rustc{exe}")));
        FakeRustup { root }
    }

    fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    fn log_path(&self) -> PathBuf {
        self.root.join("log.txt")
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.log_path())
            .unwrap_or_default()
            .lines()
            .map(|l| l.to_string())
            .collect()
    }

    /// Runs `cargo <cmd>` with the fake proxy first on `PATH`, like a Cargo that
    /// wasn't started by rustup.
    fn cargo<'a>(&self, p: &'a Project, cmd: &str, mode: &str) -> Execs {
        let real_sysroot = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        let real_sysroot = String::from_utf8(real_sysroot.stdout).unwrap();
        let real_rustc = Path::new(real_sysroot.trim())
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(self.bin()).chain(std::env::split_paths(&path)))
                .unwrap();
        let mut execs = p.cargo(cmd);
        execs
            .env("PATH", path)
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("CARGO_FORK_MODE", mode)
            .env("FAKE_LOG", self.log_path())
            .env(
                "FAKE_SYSROOT",
                self.root
                    .join("home")
                    .join("toolchains")
                    .join("fake-toolchain"),
            )
            .env("REAL_RUSTC", real_rustc);
        execs
    }
}

fn count(log: &[String], prefix: &str) -> usize {
    log.iter().filter(|l| l.starts_with(prefix)).count()
}

fn hello() -> Project {
    project()
        .file("src/main.rs", r#"fn main() { println!("hello"); }"#)
        .build()
}

#[cargo_test]
fn fast_rustc_skips_the_proxy() {
    let fake = FakeRustup::new();
    let p = hello();
    fake.cargo(&p, "build", "default").run();

    let log = fake.log();
    // The proxy is asked once which toolchain it would run...
    assert_eq!(count(&log, "proxy-sysroot"), 1, "{log:#?}");
    // ...and never used for compiling.
    assert_eq!(log.iter().filter(|l| *l == "proxy").count(), 0, "{log:#?}");
    assert!(count(&log, "direct") >= 3, "{log:#?}");
    // Processes get what rustup's proxy would have set.
    let home = fake.root.join("home");
    for line in log.iter().filter(|l| l.starts_with("direct")) {
        assert!(line.contains("toolchain=fake-toolchain"), "{line}");
        assert!(line.contains(&format!("home={}", home.display())), "{line}");
        // On Windows cargo overwrites `PATH` (the dylib search path) for rustc,
        // so only the other two variables are set there.
        assert!(
            cfg!(windows)
                || line.contains(&format!(
                    "path0={}",
                    home.join("toolchains")
                        .join("fake-toolchain")
                        .join("bin")
                        .display()
                )),
            "{line}"
        );
    }
    p.process(&p.bin("foo")).with_stdout_contains("hello").run();
}

#[cargo_test]
fn fast_rustc_stock_mode_uses_the_proxy() {
    let fake = FakeRustup::new();
    let p = hello();
    fake.cargo(&p, "build", "stock").run();

    let log = fake.log();
    assert_eq!(count(&log, "proxy-sysroot"), 0, "{log:#?}");
    assert_eq!(count(&log, "direct"), 0, "{log:#?}");
    assert!(count(&log, "proxy") >= 3, "{log:#?}");
}

#[cargo_test]
fn fast_rustc_can_be_disabled_alone() {
    let fake = FakeRustup::new();
    let p = hello();
    fake.cargo(&p, "build", "default")
        .env("CARGO_FORK_DISABLE", "fast-rustc")
        .run();

    let log = fake.log();
    assert_eq!(count(&log, "proxy-sysroot"), 0, "{log:#?}");
    assert_eq!(count(&log, "direct"), 0, "{log:#?}");
}

#[cargo_test]
fn fast_rustc_respects_explicit_rustc() {
    let fake = FakeRustup::new();
    let p = hello();
    let rustc = fake
        .bin()
        .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    fake.cargo(&p, "build", "default").env("RUSTC", rustc).run();

    // An explicit RUSTC is used as given.
    let log = fake.log();
    assert_eq!(count(&log, "proxy-sysroot"), 0, "{log:#?}");
    assert_eq!(count(&log, "direct"), 0, "{log:#?}");
    assert!(count(&log, "proxy") >= 3, "{log:#?}");
}

#[cargo_test]
fn fast_rustc_ignores_what_is_not_rustup() {
    // `rustc` next to a `rustup` of a different size (a mise or asdf shim, or a
    // real compiler) is not a rustup proxy.
    let fake = FakeRustup::new();
    let exe = std::env::consts::EXE_SUFFIX;
    fs::copy(
        fake.root
            .join(format!("home/toolchains/fake-toolchain/bin/rustc{exe}")),
        fake.bin().join(format!("rustc{exe}")),
    )
    .unwrap();
    let p = hello();
    fake.cargo(&p, "build", "default").run();

    let log = fake.log();
    assert_eq!(count(&log, "proxy-sysroot"), 0, "{log:#?}");
    assert_eq!(count(&log, "proxy"), 0, "{log:#?}");
    assert!(count(&log, "direct") >= 3, "{log:#?}");
}

#[cargo_test]
fn fast_rustc_toolchain_override_is_not_changed() {
    // Which toolchain runs is whatever the proxy says, not what Cargo guesses.
    let fake = FakeRustup::new();
    let other = fake.root.join("home").join("toolchains").join("other");
    let exe = std::env::consts::EXE_SUFFIX;
    fs::create_dir_all(other.join("bin")).unwrap();
    fs::copy(
        fake.root
            .join(format!("home/toolchains/fake-toolchain/bin/rustc{exe}")),
        other.join(format!("bin/rustc{exe}")),
    )
    .unwrap();
    let p = hello();
    fake.cargo(&p, "build", "default")
        .env("FAKE_SYSROOT", &other)
        .run();

    let log = fake.log();
    for line in log.iter().filter(|l| l.starts_with("direct")) {
        assert!(line.contains("toolchain=other"), "{line}");
    }
}

// ---------------------------------------------------------------------------
// fast-rustc: probes shared across workspaces
// ---------------------------------------------------------------------------

const SEEDED: &str = "[..]seeding rustc info cache from the shared cache[..]";
const MISS: &str = "[..]rustc info cache miss[..]";

fn shared_cache_files() -> Vec<PathBuf> {
    match fs::read_dir(paths::cargo_home().join(".fork/rustc-info")) {
        Ok(dir) => dir.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[cargo_test]
fn rustc_info_is_shared_across_workspaces() {
    let a = project()
        .at("a")
        .file("src/main.rs", "fn main() {}")
        .build();
    a.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains(MISS)
        .run();
    assert_eq!(shared_cache_files().len(), 1);

    // A different workspace, with an empty target dir, doesn't ask rustc.
    let b = project()
        .at("b")
        .file("src/main.rs", "fn main() {}")
        .build();
    b.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains(SEEDED)
        .with_stderr_does_not_contain(MISS)
        .run();
    assert_eq!(shared_cache_files().len(), 1);

    // And a different target dir in the same workspace.
    a.cargo("build --target-dir other-target")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains(SEEDED)
        .with_stderr_does_not_contain(MISS)
        .run();
}

#[cargo_test]
fn rustc_info_is_keyed_on_flags() {
    // RUSTFLAGS change the probes' command lines, so they don't hit entries
    // made without them.
    let a = project()
        .at("a")
        .file("src/main.rs", "fn main() {}")
        .build();
    a.cargo("build").env("CARGO_FORK_MODE", "default").run();
    let b = project()
        .at("b")
        .file("src/main.rs", "fn main() {}")
        .build();
    b.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .env("RUSTFLAGS", "-Ctarget-cpu=native")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains(MISS)
        .run();
}

#[cargo_test]
fn rustc_info_is_not_shared_in_stock_mode() {
    let a = project()
        .at("a")
        .file("src/main.rs", "fn main() {}")
        .build();
    a.cargo("build").env("CARGO_FORK_MODE", "stock").run();
    assert!(shared_cache_files().is_empty());

    let b = project()
        .at("b")
        .file("src/main.rs", "fn main() {}")
        .build();
    b.cargo("build")
        .env("CARGO_FORK_MODE", "stock")
        .env("CARGO_LOG", "cargo::util::rustc=debug")
        .with_stderr_contains(MISS)
        .with_stderr_does_not_contain(SEEDED)
        .run();
    assert!(shared_cache_files().is_empty());
}

#[cargo_test]
fn rustc_info_is_not_shared_with_a_custom_rustc_or_wrapper() {
    // A custom rustc can answer differently depending on its own environment,
    // which the cache key doesn't see.
    let a = project()
        .at("a")
        .file("src/main.rs", "fn main() {}")
        .build();
    // Building the wrapper is itself a (shared) build.
    let wrapper = crate::utils::tools::echo_wrapper();
    fs::remove_dir_all(paths::cargo_home().join(".fork")).ok();
    a.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .env("RUSTC", "rustc")
        .run();
    assert!(shared_cache_files().is_empty());
    a.cargo("build --target-dir other")
        .env("CARGO_FORK_MODE", "default")
        .env("RUSTC_WRAPPER", wrapper)
        .run();
    assert!(shared_cache_files().is_empty());
}

#[cargo_test]
fn rustc_info_is_not_shared_when_caching_is_off() {
    let a = project()
        .at("a")
        .file("src/main.rs", "fn main() {}")
        .build();
    a.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_CACHE_RUSTC_INFO", "0")
        .run();
    assert!(shared_cache_files().is_empty());
}

// ---------------------------------------------------------------------------
// embed-metadata
// ---------------------------------------------------------------------------

/// Whether the rustc running the tests accepts the stable `-Cembed-metadata`.
fn rustc_supports_embed_metadata() -> bool {
    Command::new("rustc")
        .args(["-Cembed-metadata=no", "--print=sysroot"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn lib_project() -> Project {
    // A library big enough for its metadata to matter.
    let mut lib = String::new();
    for i in 0..300 {
        lib.push_str(&format!(
            "pub fn f{i}<T: Into<u64>>(x: T) -> u64 {{ x.into() + {i} }}\n"
        ));
    }
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"
                license = "MIT"
                description = "foo"

                [dependencies]
                bar = { path = "bar" }
                mac = { path = "mac" }
                dy = { path = "dy" }
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{} {} {}", bar::f7(1u8), mac::double!(21), dy::answer());
                }
            "#,
        )
        .file("bar/Cargo.toml", &basic_manifest("bar", "0.1.0"))
        .file("bar/src/lib.rs", &lib)
        .file(
            "mac/Cargo.toml",
            r#"
                [package]
                name = "mac"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "mac/src/lib.rs",
            r#"
                extern crate proc_macro;
                #[proc_macro]
                pub fn double(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    format!("({}) * 2", input).parse().unwrap()
                }
            "#,
        )
        .file(
            "dy/Cargo.toml",
            r#"
                [package]
                name = "dy"
                version = "0.1.0"
                edition = "2021"

                [lib]
                crate-type = ["dylib", "rlib"]
            "#,
        )
        .file("dy/src/lib.rs", "pub fn answer() -> u32 { 42 }")
        .build()
}

fn rlib_size(p: &Project, name: &str) -> u64 {
    let found: Vec<_> = p
        .glob(format!("target/debug/build/{name}/*/out/lib{name}-*.rlib"))
        .map(|e| e.unwrap())
        .collect();
    assert_eq!(found.len(), 1, "{name}: {found:?}");
    fs::metadata(&found[0]).unwrap().len()
}

#[cargo_test]
fn embed_metadata_is_off_when_rustc_cannot_do_it() {
    if rustc_supports_embed_metadata() {
        return;
    }
    let p = lib_project();
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_does_not_contain("[..]embed-metadata[..]")
        .run();
}

#[cargo_test]
fn embed_metadata_in_stock_mode_is_not_used() {
    let p = lib_project();
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "stock")
        .with_stderr_does_not_contain("[..]embed-metadata[..]")
        .run();
}

#[cargo_test]
fn embed_metadata_can_be_disabled_alone() {
    let p = lib_project();
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "default")
        .env("CARGO_FORK_DISABLE", "embed-metadata")
        .with_stderr_does_not_contain("[..]embed-metadata[..]")
        .run();
}

#[cargo_test]
fn embed_metadata_user_rustflags_win() {
    if !rustc_supports_embed_metadata() {
        return;
    }
    let p = lib_project();
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "default")
        .env("RUSTFLAGS", "-Cembed-metadata=yes")
        .with_stderr_does_not_contain("[..]-C embed-metadata=no[..]")
        .run();
}

#[cargo_test]
fn embed_metadata_shrinks_rlibs_and_everything_still_works() {
    if !rustc_supports_embed_metadata() {
        return;
    }
    // Stock first, to compare sizes.
    let stock = lib_project();
    stock.cargo("build").env("CARGO_FORK_MODE", "stock").run();
    let stock_size = rlib_size(&stock, "bar");

    let p = lib_project();
    p.cargo("build -v")
        // rlibs get the flag...
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_contains("[RUNNING] `rustc --crate-name bar [..]-C embed-metadata=no[..]")
        .with_stderr_contains("[RUNNING] `rustc --crate-name foo [..]")
        // ...dylibs keep their metadata (upstream defers them)...
        .with_stderr_does_not_contain("[RUNNING] `rustc --crate-name dy [..]embed-metadata[..]")
        // ...and proc macros and binaries never needed to split it.
        .with_stderr_does_not_contain("[RUNNING] `rustc --crate-name mac [..]embed-metadata[..]")
        .with_stderr_does_not_contain("[RUNNING] `rustc --crate-name foo [..]embed-metadata[..]")
        .run();
    assert!(
        rlib_size(&p, "bar") < stock_size,
        "{} !< {stock_size}",
        rlib_size(&p, "bar")
    );
    // Linking works: the binary runs.
    p.process(&p.bin("foo"))
        .with_stdout_contains("8 42 42")
        .run();

    // No-op rebuilds stay fresh.
    p.cargo("build")
        .env("CARGO_FORK_MODE", "default")
        .with_stderr_contains("[FINISHED] `dev` profile [..]")
        .with_stderr_does_not_contain("[COMPILING][..]")
        .run();

    // Switching deviation off rebuilds, rather than mixing artifacts.
    p.cargo("build -v")
        .env("CARGO_FORK_MODE", "stock")
        .with_stderr_contains("[COMPILING] bar v0.1.0 ([ROOT]/foo/bar)")
        .run();
}

#[cargo_test]
fn embed_metadata_doc_test_check_and_package() {
    if !rustc_supports_embed_metadata() {
        return;
    }
    let p = lib_project();
    let env = |mut e: Execs| {
        e.env("CARGO_FORK_MODE", "default");
        e
    };
    // rustdoc reads the .rmeta files.
    env(p.cargo("doc")).run();
    assert!(p.root().join("target/doc/bar/index.html").is_file());
    // Unit tests and doctests link the slim rlibs.
    env(p.cargo("test --workspace --all-targets")).run();
    env(p.cargo("test -p bar --doc")).run();
    // `cargo check` of the same dependency graph.
    env(p.cargo("check --all-targets")).run();
    // `cargo package` verifies by building the packaged crate.
    let q = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "pkg"
                version = "0.1.0"
                edition = "2021"
                license = "MIT"
                description = "pkg"
            "#,
        )
        .file("src/lib.rs", "pub fn one() -> u32 { 1 }")
        .file("src/main.rs", "fn main() { println!(\"{}\", pkg::one()); }")
        .build();
    env(q.cargo("package --allow-dirty --no-metadata")).run();
}
