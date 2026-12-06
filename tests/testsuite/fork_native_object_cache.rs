//! Tests for this fork's `native-object-cache` deviation: build scripts' C
//! compiles come from a machine-wide cache.
//!
//! Most tests use `fake-cc`, a toy compiler that logs every call, so they
//! don't depend on the installed toolchain. Its "objects" are the source
//! with `#include "..."` expanded, plus the working directory when given
//! `-g` (like `DW_AT_comp_dir`). One test uses the real `cc`.
//!
//! Each test sets `CARGO_FORK_MODE` itself, since the testsuite may run with
//! the fork in either mode (`__CARGO_FORK_TEST_MODE`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

const FAKE_CC_SRC: &str = r##"
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

fn expand(path: &Path, incs: &[PathBuf], deps: &mut Vec<String>) -> String {
    let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut out = String::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("#include \"").and_then(|l| l.strip_suffix('"')) {
            let dirs = std::iter::once(path.parent().unwrap().to_path_buf()).chain(incs.iter().cloned());
            let found = dirs.map(|d| d.join(name)).find(|p| p.exists())
                .unwrap_or_else(|| panic!("{name} not found"));
            deps.push(found.display().to_string());
            out.push_str(&expand(&found, incs, deps));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(log) = std::env::var_os("FAKECC_LOG") {
        let kind = if args.iter().any(|a| a == "-c") { "compile" } else { "other" };
        let mut f = fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
        writeln!(f, "{kind} {}", args.join(" ")).unwrap();
    }
    if args == ["-v"] {
        eprintln!("fake-cc version 1");
        return;
    }
    let (mut src, mut out, mut dep) = (None, None, None);
    let (mut incs, mut defs) = (Vec::new(), Vec::new());
    let (mut compile, mut md, mut debug) = (false, false, false);
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-c" => compile = true,
            "-g" => debug = true,
            "-MD" => md = true,
            "-o" => { i += 1; out = Some(args[i].clone()) }
            "-MF" => { i += 1; dep = Some(args[i].clone()) }
            _ if a.starts_with("-I") => incs.push(PathBuf::from(&a[2..])),
            _ if a.starts_with("-D") => defs.push(a.to_string()),
            _ if a.starts_with('-') => {}
            _ => src = Some(a.to_string()),
        }
        i += 1;
    }
    if args.iter().any(|a| a == "-E") && args.iter().any(|a| a == "-v") {
        // The cache asks for the compiler's own include directories: none.
        eprintln!("#include <...> search starts here:\nEnd of search list.");
        return;
    }
    if !compile {
        if let Some(src) = src {
            print!("{}", fs::read_to_string(src).unwrap());
        }
        return;
    }
    let src = src.expect("no source");
    let mut deps = vec![src.clone()];
    let text = expand(Path::new(&src), &incs, &mut deps);
    if text.contains("#error") {
        eprintln!("{src}: error: #error");
        std::process::exit(1);
    }
    if text.contains("#warning") {
        eprintln!("{src}: warning: careful");
    }
    let mut obj = format!("OBJ {}\n{text}", defs.join(" "));
    if debug {
        // Like gcc: `$PWD` if it names the working directory, else the real path.
        let cwd = std::env::current_dir().unwrap();
        let dir = std::env::var("PWD")
            .ok()
            .filter(|p| fs::canonicalize(p).ok() == fs::canonicalize(&cwd).ok())
            .unwrap_or_else(|| cwd.display().to_string());
        obj.push_str(&format!("DIR {dir}\n"));
    }
    let out = out.unwrap_or_else(|| "a.o".to_string());
    fs::write(&out, obj).unwrap();
    if md {
        fs::write(dep.expect("-MF"), format!("{out}: {}\n", deps.join(" "))).unwrap();
    }
}
"##;

/// A build script that compiles `src/native.c` with `fake-cc` (or
/// `$NATIVE_CC`), with extra flags from `$NATIVE_FLAGS`, and reports whether
/// the cache was set up for it.
const BUILD_RS: &str = r#"
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=NATIVE_FLAGS");
    println!("cargo:rerun-if-env-changed=NATIVE_PRE_FLAGS");
    println!("cargo:rerun-if-env-changed=NATIVE_EXTRA");
    println!("cargo:rerun-if-changed=inc/native.h");
    println!("cargo:rerun-if-changed=src/native.c");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let cc = env::var("NATIVE_CC").unwrap_or_else(|_| "fake-cc".to_string());
    std::fs::write(out.join("gen.h"), "int generated;\n").unwrap();
    let mut cmd = Command::new(&cc);
    cmd.arg("-c").arg("src/native.c").arg("-o").arg(out.join("native.o"));
    for flag in env::var("NATIVE_PRE_FLAGS").unwrap_or_default().split_whitespace() {
        cmd.arg(flag);
    }
    cmd.arg("-Iinc").arg(format!("-I{}", out.display()));
    for flag in env::var("NATIVE_FLAGS").unwrap_or_default().split_whitespace() {
        cmd.arg(flag);
    }
    assert!(cmd.status().unwrap().success(), "compile failed");
    if env::var_os("NATIVE_EXTRA").is_some() {
        // Invocations the cache must pass through.
        assert!(Command::new(&cc).arg("-E").arg("src/native.c").output().unwrap().status.success());
        assert!(Command::new(&cc).arg(out.join("native.o")).arg("-o").arg(out.join("lib")).status().unwrap().success());
        let both = Command::new(&cc).args(["-Iinc", "-c", "src/native.c", "src/native.c", "-o"]).arg(out.join("x.o")).status();
        assert!(both.unwrap().success());
    }
    // Cargo doesn't show dependencies' `cargo:warning`s, so report in a file.
    if let Some(report) = env::var_os("NATIVE_REPORT") {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(report).unwrap();
        writeln!(
            f,
            "objcache={} path0={}",
            env::var_os("__CARGO_OBJCACHE_DIR").is_some(),
            env::split_paths(&env::var_os("PATH").unwrap()).next().unwrap().display(),
        )
        .unwrap();
    }
}
"#;

const NATIVE_C: &str = "#include \"native.h\"\nint native(void) { return NATIVE; }\n";
const NATIVE_H: &str = "#define NATIVE 1\n";

struct FakeCc {
    root: PathBuf,
}

impl FakeCc {
    fn new() -> FakeCc {
        let root = paths::root().join("fake-cc");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let src = root.join("fake_cc.rs");
        fs::write(&src, FAKE_CC_SRC).unwrap();
        let exe = bin.join(format!("fake-cc{}", std::env::consts::EXE_SUFFIX));
        let status = Command::new("rustc")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .arg("--edition=2021")
            .status()
            .unwrap();
        assert!(status.success());
        FakeCc { root }
    }

    fn exe(&self) -> PathBuf {
        self.root
            .join("bin")
            .join(format!("fake-cc{}", std::env::consts::EXE_SUFFIX))
    }

    fn cargo(&self, p: &Project, cmd: &str, mode: &str) -> Execs {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.root.join("bin")).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let mut execs = p.cargo(cmd);
        execs
            .env("PATH", path)
            .env("CARGO_FORK_MODE", mode)
            .env("FAKECC_LOG", self.root.join("cc.log"))
            .env("NATIVE_REPORT", self.root.join("report.log"))
            .env("CARGO_FORK_OBJCACHE_LOG", self.root.join("objcache.log"));
        execs
    }

    /// The compiler's log lines since the last call, and the cache's.
    fn take_logs(&self) -> (Vec<String>, Vec<String>) {
        let take = |name: &str| -> Vec<String> {
            let path = self.root.join(name);
            let text = fs::read_to_string(&path).unwrap_or_default();
            let _ = fs::remove_file(&path);
            text.lines().map(|l| l.to_string()).collect()
        };
        // Leave out the cache's one-time probes of the compiler (`-v`, and
        // `-E -v` for its include directories).
        let mut cc = take("cc.log");
        cc.retain(|l| l != "other -v" && !l.ends_with("-E -dM -v -"));
        (cc, take("objcache.log"))
    }

    /// What the build script reported since the last call: whether the cache
    /// was set up for it, and the first `PATH` entry.
    fn take_report(&self) -> String {
        let path = self.root.join("report.log");
        let text = fs::read_to_string(&path).unwrap_or_default();
        let _ = fs::remove_file(&path);
        text
    }

    fn compiles(&self) -> usize {
        self.take_logs()
            .0
            .iter()
            .filter(|l| l.starts_with("compile"))
            .count()
    }
}

fn native_package(name: &str) -> Package {
    let mut pkg = Package::new(name, "0.1.0");
    pkg.file("build.rs", BUILD_RS)
        .file("src/lib.rs", "")
        .file("src/native.c", NATIVE_C)
        .file("inc/native.h", NATIVE_H);
    pkg
}

fn user_of(name: &str, dep: &str) -> Project {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            &format!(
                r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                {dep} = "0.1"
                "#
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build()
}

/// A project whose own build script compiles C, for changing sources and headers.
fn local_native() -> Project {
    project()
        .file("build.rs", BUILD_RS)
        .file("src/main.rs", "fn main() {}")
        .file("src/native.c", NATIVE_C)
        .file("inc/native.h", NATIVE_H)
        .build()
}

fn find_object(target: &Path) -> PathBuf {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.file_name().is_some_and(|n| n == "native.o") {
                out.push(p);
            }
        }
    }
    let mut found = Vec::new();
    walk(target, &mut found);
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap()
}

#[cargo_test]
fn hit_across_projects_and_target_dirs() {
    native_package("native").publish();
    let cc = FakeCc::new();
    let a = user_of("a", "native");
    let b = user_of("b", "native");

    cc.cargo(&a, "build", "default").run();
    let report = cc.take_report();
    let shims = paths::cargo_home().join(".fork/objcache/shims");
    assert!(report.starts_with("objcache=true path0="), "{report}");
    assert!(
        Path::new(
            report
                .trim_end()
                .strip_prefix("objcache=true path0=")
                .unwrap()
        )
        .starts_with(&shims),
        "{report}"
    );
    let (cc_log, cache_log) = cc.take_logs();
    assert_eq!(
        cc_log.iter().filter(|l| l.starts_with("compile")).count(),
        1
    );
    assert!(
        cache_log.iter().any(|l| l.starts_with("miss\tstored")),
        "{cache_log:?}"
    );

    // Another project with the same dependency.
    cc.cargo(&b, "build", "default").run();
    let (cc_log, cache_log) = cc.take_logs();
    assert!(
        !cc_log.iter().any(|l| l.starts_with("compile")),
        "{cc_log:?}"
    );
    assert_eq!(cache_log.len(), 1, "{cache_log:?}");
    assert!(cache_log[0].starts_with("hit"), "{cache_log:?}");

    // Another target dir. (A release build misses: the build script passes
    // `-I$OUT_DIR`, which differs per profile.)
    cc.cargo(&a, "build --target-dir t2", "default").run();
    assert_eq!(cc.compiles(), 0);

    // The replayed objects are what the compiler wrote.
    let first = fs::read(find_object(&a.root().join("target/debug"))).unwrap();
    for obj in [
        find_object(&b.root().join("target/debug")),
        find_object(&a.root().join("t2")),
    ] {
        assert_eq!(fs::read(&obj).unwrap(), first, "{}", obj.display());
    }
}

#[cargo_test]
fn misses_when_header_flags_or_compiler_change() {
    let cc = FakeCc::new();
    let p = local_native();
    cc.cargo(&p, "build", "default").run();
    assert_eq!(cc.compiles(), 1);

    // A header changes.
    p.change_file("inc/native.h", "#define NATIVE 2\n");
    cc.cargo(&p, "build", "default").run();
    assert_eq!(cc.compiles(), 1);
    let obj = fs::read_to_string(find_object(&p.root().join("target"))).unwrap();
    assert!(obj.contains("#define NATIVE 2"), "{obj}");

    // ...and changes back: the first result is still cached.
    p.change_file("inc/native.h", NATIVE_H);
    cc.cargo(&p, "build", "default").run();
    assert_eq!(cc.compiles(), 0);
    let obj = fs::read_to_string(find_object(&p.root().join("target"))).unwrap();
    assert!(obj.contains("#define NATIVE 1"), "{obj}");

    // A flag changes.
    cc.cargo(&p, "build", "default")
        .env("NATIVE_FLAGS", "-DEXTRA")
        .run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&p, "build --target-dir t2", "default")
        .env("NATIVE_FLAGS", "-DEXTRA")
        .run();
    assert_eq!(cc.compiles(), 0);

    // The compiler changes (a new binary has a new modification time).
    filetime::set_file_mtime(
        cc.exe(),
        filetime::FileTime::from_unix_time(1_000_000_000, 0),
    )
    .unwrap();
    cc.cargo(&p, "build --target-dir t3", "default")
        .env("NATIVE_FLAGS", "-DEXTRA")
        .run();
    assert_eq!(cc.compiles(), 1);
}

/// The object `fake-cc` wrote for the build in `target`.
fn object_text(p: &Project, target: &str) -> String {
    fs::read_to_string(find_object(&p.root().join(target))).unwrap()
}

#[cargo_test]
fn a_header_shadowed_in_an_earlier_include_dir_misses() {
    // `-Ishadow` comes before `-Iinc`, where `native.h` is found. A
    // `shadow/native.h` appearing later changes what the compiler reads
    // although no recorded header changed.
    let cc = FakeCc::new();
    let p = local_native();
    let build = |target: &str| {
        cc.cargo(&p, &format!("build --target-dir {target}"), "default")
            .env("NATIVE_PRE_FLAGS", "-Ishadow")
            .run();
    };
    build("t1");
    assert_eq!(cc.compiles(), 1);

    // Nothing shadows: a hit, which checked the probes.
    build("t2");
    let (cc_log, cache_log) = cc.take_logs();
    assert!(
        !cc_log.iter().any(|l| l.starts_with("compile")),
        "{cc_log:?}"
    );
    assert!(
        cache_log
            .iter()
            .any(|l| l.starts_with("hit\tprobes=") && !l.starts_with("hit\tprobes=0")),
        "{cache_log:?}"
    );

    // An unrelated file in the earlier directory changes nothing.
    fs::create_dir_all(p.root().join("shadow")).unwrap();
    fs::write(p.root().join("shadow/other.h"), "#define OTHER 1\n").unwrap();
    build("t3");
    assert_eq!(cc.compiles(), 0);

    // A shadowing header is a miss, and the object has the new header.
    fs::write(p.root().join("shadow/native.h"), "#define NATIVE 3\n").unwrap();
    build("t4");
    assert_eq!(cc.compiles(), 1);
    assert!(object_text(&p, "t4").contains("#define NATIVE 3"));

    // Without it, the first result is still good.
    fs::remove_file(p.root().join("shadow/native.h")).unwrap();
    build("t5");
    assert_eq!(cc.compiles(), 0);
    assert!(object_text(&p, "t5").contains("#define NATIVE 1"));
}

#[cargo_test]
fn a_header_next_to_the_source_shadows_include_dirs() {
    // `#include "native.h"` looks next to `src/native.c` before `-Iinc`.
    let cc = FakeCc::new();
    let p = local_native();
    cc.cargo(&p, "build --target-dir t1", "default").run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&p, "build --target-dir t2", "default").run();
    assert_eq!(cc.compiles(), 0);

    fs::write(p.root().join("src/native.h"), "#define NATIVE 4\n").unwrap();
    cc.cargo(&p, "build --target-dir t3", "default").run();
    assert_eq!(cc.compiles(), 1);
    assert!(object_text(&p, "t3").contains("#define NATIVE 4"));
}

#[cargo_test]
fn objects_naming_their_directory_are_not_shared() {
    // With `-g`, fake-cc writes its working directory into the object, like
    // `DW_AT_comp_dir`. A local package's build script runs in the package
    // directory, so the object names the checkout and must not be reused by
    // another checkout; another target dir of the same checkout is fine.
    let cc = FakeCc::new();
    let a = local_native();
    cc.cargo(&a, "build", "default")
        .env("NATIVE_FLAGS", "-g")
        .run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&a, "build --target-dir t2", "default")
        .env("NATIVE_FLAGS", "-g")
        .run();
    assert_eq!(cc.compiles(), 0);

    let b = project()
        .at("other-checkout")
        .file("build.rs", BUILD_RS)
        .file("src/main.rs", "fn main() {}")
        .file("src/native.c", NATIVE_C)
        .file("inc/native.h", NATIVE_H)
        .build();
    cc.cargo(&b, "build", "default")
        .env("NATIVE_FLAGS", "-g")
        .run();
    assert_eq!(cc.compiles(), 1);
    let obj = fs::read_to_string(find_object(&b.root().join("target"))).unwrap();
    assert!(
        obj.contains(&format!("DIR {}", b.root().display())),
        "{obj}"
    );

    // Without `-g` the object names nothing, so the other checkout shares it,
    // even though the source path differs.
    cc.cargo(&a, "build --target-dir t3", "default").run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&b, "build --target-dir t3", "default").run();
    assert_eq!(cc.compiles(), 0);
}

#[cfg(unix)]
#[cargo_test]
fn working_directory_through_a_symlink() {
    // gcc writes `$PWD` as the compile directory when it is a symlinked
    // spelling of the working directory, which the object scan can't relate
    // to the checkout's real path. Such compiles are keyed by `$PWD`.
    let cc = FakeCc::new();
    let a = local_native();
    let link = paths::root().join("link-to-foo");
    std::os::unix::fs::symlink(a.root(), &link).unwrap();
    cc.cargo(&a, "build", "default")
        .env("NATIVE_FLAGS", "-g")
        .env("PWD", &link)
        .run();
    assert_eq!(cc.compiles(), 1);
    let obj = fs::read_to_string(find_object(&a.root().join("target"))).unwrap();
    assert!(obj.contains(&format!("DIR {}", link.display())), "{obj}");

    // The same checkout without the symlinked `$PWD` gets its own object.
    cc.cargo(&a, "build --target-dir t2", "default")
        .env("NATIVE_FLAGS", "-g")
        .env_remove("PWD")
        .run();
    assert_eq!(cc.compiles(), 1);
    let obj = fs::read_to_string(find_object(&a.root().join("t2"))).unwrap();
    assert!(
        obj.contains(&format!("DIR {}", a.root().display())),
        "{obj}"
    );
}

#[cargo_test]
fn header_in_out_dir() {
    // `gen.h` is written to OUT_DIR by the build script, so its path differs
    // per target dir; the dependency list stores it relative to the build dir.
    let cc = FakeCc::new();
    let p = project()
        .file("build.rs", BUILD_RS)
        .file("src/main.rs", "fn main() {}")
        .file(
            "src/native.c",
            "#include \"native.h\"\n#include \"gen.h\"\nint native(void) { return NATIVE; }\n",
        )
        .file("inc/native.h", NATIVE_H)
        .build();
    cc.cargo(&p, "build", "default").run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&p, "build --target-dir t2", "default").run();
    let (cc_log, cache_log) = cc.take_logs();
    assert!(
        !cc_log.iter().any(|l| l.starts_with("compile")),
        "{cc_log:?} {cache_log:?}"
    );
    let obj = fs::read_to_string(find_object(&p.root().join("t2"))).unwrap();
    assert!(obj.contains("int generated;"), "{obj}");
}

#[cargo_test]
fn unsupported_invocations_pass_through() {
    native_package("native").publish();
    let cc = FakeCc::new();
    let a = user_of("a", "native");
    cc.cargo(&a, "build", "default")
        .env("NATIVE_EXTRA", "1")
        .run();
    let (cc_log, _) = cc.take_logs();
    // The compile, `-E`, a link and a two-input compile.
    assert_eq!(cc_log.len(), 4, "{cc_log:?}");

    cc.cargo(&a, "build --target-dir t2", "default")
        .env("NATIVE_EXTRA", "1")
        .run();
    let (cc_log, cache_log) = cc.take_logs();
    assert_eq!(cc_log.len(), 3, "{cc_log:?}");
    assert!(cc_log[0].starts_with("other -E"), "{cc_log:?}");
    assert!(
        cc_log[2].contains("src/native.c src/native.c"),
        "{cc_log:?}"
    );
    let pass: Vec<_> = cache_log.iter().filter(|l| l.starts_with("pass")).collect();
    assert_eq!(pass.len(), 3, "{cache_log:?}");
    assert!(pass[0].contains("preprocess only"), "{pass:?}");
    assert!(pass[1].contains("no -c"), "{pass:?}");
    assert!(pass[2].contains("several input files"), "{pass:?}");
}

#[cargo_test]
fn failed_compiles_and_warnings() {
    let cc = FakeCc::new();
    let p = local_native();
    // Warnings are replayed on a hit.
    p.change_file("inc/native.h", "#define NATIVE 1\n#warning\n");
    cc.cargo(&p, "build -vv", "default")
        .with_stderr_contains("[..]careful[..]")
        .run();
    assert_eq!(cc.compiles(), 1);
    cc.cargo(&p, "build -vv --target-dir t2", "default")
        .with_stderr_contains("[..]careful[..]")
        .run();
    assert_eq!(cc.compiles(), 0);

    // Errors are never cached.
    p.change_file("inc/native.h", "#error\n");
    for _ in 0..2 {
        cc.cargo(&p, "build", "default")
            .with_status(101)
            .with_stderr_contains("[..]#error[..]")
            .run();
        assert_eq!(cc.compiles(), 1);
    }
}

#[cargo_test]
fn stock_mode_and_disabled_deviation_do_nothing() {
    native_package("native").publish();
    let cc = FakeCc::new();
    let a = user_of("a", "native");
    let path0 = cc.root.join("bin");
    for (i, (mode, disable)) in [("stock", ""), ("default", "native-object-cache")]
        .into_iter()
        .enumerate()
    {
        for j in 0..2 {
            cc.cargo(&a, &format!("build --target-dir t{i}{j}"), mode)
                .env("CARGO_FORK_DISABLE", disable)
                .run();
            let report = cc.take_report();
            assert!(report.starts_with("objcache=false "), "{report}");
            // On Windows, cargo puts the dylib search path first on `PATH`.
            if !cfg!(windows) {
                assert_eq!(
                    report.trim_end(),
                    format!("objcache=false path0={}", path0.display())
                );
            }
            let (cc_log, cache_log) = cc.take_logs();
            assert_eq!(cc_log.len(), 1, "{cc_log:?}");
            assert!(cache_log.is_empty(), "{cache_log:?}");
        }
    }
    assert!(!paths::cargo_home().join(".fork/objcache/v1").exists());
}

#[cargo_test]
fn existing_compiler_caches_are_respected() {
    native_package("native").publish();
    let cc = FakeCc::new();
    let a = user_of("a", "native");
    let host_cc = format!("CC_{}", cargo_test_support::rustc_host().replace('-', "_"));
    let cases: &[(&str, &str)] = &[
        ("CC", "ccache gcc"),
        ("CXX", "/usr/local/bin/sccache c++"),
        (&host_cc, "distcc cc"),
        ("CMAKE_C_COMPILER_LAUNCHER", "ccache"),
        ("CC_KNOWN_WRAPPER_CUSTOM", "mywrapper"),
    ];
    for (i, (var, value)) in cases.iter().enumerate() {
        // The build script runs `fake-cc` itself; only whether cargo set up
        // the cache matters here.
        cc.cargo(&a, &format!("build --target-dir t{i}"), "default")
            .env(var, value)
            .run();
        let report = cc.take_report();
        assert!(report.starts_with("objcache=false "), "{var}: {report}");
        assert_eq!(cc.compiles(), 1, "{var}");
    }
}

#[cargo_test]
fn concurrent_builds_share_the_cache() {
    native_package("native").publish();
    let cc = FakeCc::new();
    let a = user_of("a", "native");
    // Several cargo processes miss and store the same key at once.
    let children: Vec<_> = (0..4)
        .map(|i| {
            cc.cargo(&a, &format!("build --target-dir t{i}"), "default")
                .build_command()
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let compiled = cc.compiles();
    assert!((1..=4).contains(&compiled), "{compiled}");
    cc.cargo(&a, "build --target-dir t9", "default").run();
    assert_eq!(cc.compiles(), 0);
    let first = fs::read(find_object(&a.root().join("t0"))).unwrap();
    for i in 1..4 {
        let obj = find_object(&a.root().join(format!("t{i}")));
        assert_eq!(fs::read(obj).unwrap(), first);
    }
}

#[cargo_test(requires = "cc")]
fn real_compiler_objects_are_identical() {
    // `a.c` only includes headers from the package (in CARGO_HOME), so with
    // `-g` its object is the same in every target dir. `b.c` includes a header
    // with a type from OUT_DIR, whose path ends up in the debug info, so it is
    // only reused within the same target dir.
    let build = r#"
        use std::env;
        use std::path::PathBuf;
        use std::process::Command;
        fn main() {
            let out = PathBuf::from(env::var("OUT_DIR").unwrap());
            std::fs::write(out.join("gen.h"), "struct gen { int v; };\nstatic inline int gen_v(struct gen g) { return g.v; }\n").unwrap();
            for name in ["a", "b"] {
                let status = Command::new("cc")
                    .args(["-c", "-g", "-O0", "-fPIC", "-Iinc"])
                    .arg(format!("-I{}", out.display()))
                    .arg(format!("src/{name}.c"))
                    .arg("-o")
                    .arg(out.join(format!("{name}.o")))
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        }
    "#;
    Package::new("realc", "0.1.0")
        .file("build.rs", build)
        .file("src/lib.rs", "")
        .file("inc/a.h", "struct a { int x; };\n")
        .file(
            "src/a.c",
            "#include \"a.h\"\n#include <stddef.h>\nint a_x(struct a v) { return v.x; }\n",
        )
        .file(
            "src/b.c",
            "#include \"gen.h\"\nint b(void) { struct gen g = {1}; return gen_v(g); }\n",
        )
        .publish();
    let p = user_of("user", "realc");
    let log = paths::root().join("objcache.log");
    let cargo = |args: &str, disable: &str| {
        p.cargo(args)
            .env("CARGO_FORK_MODE", "default")
            .env("CARGO_FORK_DISABLE", disable)
            .env("CARGO_FORK_OBJCACHE_LOG", &log)
            .run();
        let text = fs::read_to_string(&log).unwrap_or_default();
        let _ = fs::remove_file(&log);
        text
    };
    let first = cargo("build --target-dir t1", "");
    assert_eq!(first.matches("miss\tstored").count(), 2, "{first}");
    let second = cargo("build --target-dir t2", "");
    assert!(
        second.contains("hit\tprobes=") && second.contains("\tsrc/a.c"),
        "{second}"
    );
    assert!(!second.contains("miss\tstored\tsrc/a.c"), "{second}");
    // `b.c` includes a header from `OUT_DIR`, which differs per target dir.
    // With gcc on Linux its object names that directory, so it isn't shared;
    // Apple clang leaves it out, and sharing is then fine if the bytes match
    // (checked below).
    let b_shared = !second.contains("miss\tstored\tsrc/b.c");
    assert!(!(b_shared && cfg!(target_os = "linux")), "{second}");
    // What the compiler produces without the cache.
    cargo("build --target-dir t3", "native-object-cache");

    let obj = |t: &str, name: &str| -> Vec<u8> {
        let mut found = Vec::new();
        let mut stack = vec![p.root().join(t)];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().unwrap() == name {
                    found.push(path);
                }
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        fs::read(&found[0]).unwrap()
    };
    assert_eq!(obj("t2", "a.o"), obj("t3", "a.o"));
    assert_eq!(obj("t1", "a.o"), obj("t3", "a.o"));
    if b_shared {
        assert_eq!(obj("t2", "b.o"), obj("t3", "b.o"));
    }

    // A `stddef.h` in the package's `include` now comes before the
    // compiler's own: `a.c` misses.
    let src = fs::read_dir(paths::cargo_home().join("registry/src"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("realc-0.1.0"))
        .find(|p| p.exists())
        .unwrap();
    fs::write(
        src.join("inc/stddef.h"),
        "#include_next <stddef.h>\nstruct shadowed { int y; };\n",
    )
    .unwrap();
    let fourth = cargo("build --target-dir t4", "");
    assert!(fourth.contains("miss\tstored\tsrc/a.c"), "{fourth}");
}
