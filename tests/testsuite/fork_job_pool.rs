//! Tests for the fork's `job-pool` deviation: one machine-wide job pool shared
//! by every cargo process (see `src/util/job_pool.rs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::prelude::*;
use crate::utils::cargo_exe;
use cargo_test_support::{Project, fork_stock_mode, paths, project, str};

/// A build script that records how many copies of itself run at once.
///
/// Each run puts a file in `$JP_DIR/running`, watches how many files are there
/// for up to 3 seconds (stopping early once it sees 3), and writes the largest
/// count it saw to `$JP_DIR/max/<pkg>-<pid>`.
const COUNTING_BUILD_RS: &str = r#"
    use std::{env, fs, path::PathBuf, thread, time::{Duration, Instant}};

    fn main() {
        let dir = PathBuf::from(env::var("JP_DIR").unwrap());
        let name = format!("{}-{}", env::var("CARGO_PKG_NAME").unwrap(), std::process::id());
        let running = dir.join("running");
        fs::create_dir_all(&running).unwrap();
        fs::create_dir_all(dir.join("max")).unwrap();
        fs::write(running.join(&name), "").unwrap();
        let start = Instant::now();
        let mut max = 0;
        while start.elapsed() < Duration::from_secs(3) {
            let n = fs::read_dir(&running).unwrap().count();
            max = max.max(n);
            if n >= 3 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        fs::write(dir.join("max").join(&name), max.to_string()).unwrap();
        fs::remove_file(running.join(&name)).unwrap();
    }
"#;

/// A package `name` with four path dependencies that each run the counting
/// build script.
fn counting_project(name: &str) -> Project {
    let mut p = project().at(name).file(
        "Cargo.toml",
        &format!(
            r#"
                [package]
                name = "{name}"
                version = "0.0.1"
                edition = "2015"

                [dependencies]
                d1 = {{ path = "d1" }}
                d2 = {{ path = "d2" }}
                d3 = {{ path = "d3" }}
                d4 = {{ path = "d4" }}
            "#
        ),
    );
    p = p
        .file("src/lib.rs", "")
        .file("dbuild.rs", COUNTING_BUILD_RS);
    for d in ["d1", "d2", "d3", "d4"] {
        p = p
            .file(
                &format!("{d}/Cargo.toml"),
                &format!(
                    r#"
                        [package]
                        name = "{d}"
                        version = "0.0.1"
                        edition = "2015"
                        build = "../dbuild.rs"
                    "#
                ),
            )
            .file(&format!("{d}/src/lib.rs"), "");
    }
    p.build()
}

fn counter_dir() -> PathBuf {
    let dir = paths::root().join("counter");
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The most build scripts seen running at once.
fn max_concurrency(dir: &Path) -> usize {
    fs::read_dir(dir.join("max"))
        .unwrap()
        .map(|e| {
            fs::read_to_string(e.unwrap().path())
                .unwrap()
                .parse::<usize>()
                .unwrap()
        })
        .max()
        .unwrap()
}

fn pool_dir() -> PathBuf {
    paths::cargo_home().join(".fork-job-pool")
}

#[cargo_test]
fn pool_limits_concurrency() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `job-pool` deviation, which stock mode turns off");
        return;
    }
    let p = counting_project("foo");
    let dir = counter_dir();
    p.cargo("build -j4")
        .env("JP_DIR", &dir)
        .env("CARGO_FORK_JOB_POOL_SLOTS", "2")
        .run();
    let max = max_concurrency(&dir);
    assert!(max <= 2, "{max} build scripts ran at once with 2 slots");
    assert!(pool_dir().join("slot-0").exists());
}

#[cargo_test]
fn stock_mode_is_not_limited() {
    let p = counting_project("foo");
    let dir = counter_dir();
    p.cargo("build -j4")
        .env("JP_DIR", &dir)
        .env("CARGO_FORK_JOB_POOL_SLOTS", "1")
        .env("CARGO_FORK_MODE", "stock")
        .run();
    let max = max_concurrency(&dir);
    assert!(max >= 3, "only {max} build scripts ran at once with -j4");
    assert!(!pool_dir().exists());
}

#[cargo_test]
fn disabled_pool_is_not_used() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("build -j4")
        .env("CARGO_FORK_DISABLE", "job-pool")
        .run();
    assert!(!pool_dir().exists());
}

#[cargo_test]
fn single_job_does_not_use_pool() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("build -j1").run();
    assert!(!pool_dir().exists());
}

#[cargo_test]
fn explicit_jobs_cap_the_share() {
    let p = counting_project("foo");
    let dir = counter_dir();
    p.cargo("build -j2")
        .env("JP_DIR", &dir)
        .env("CARGO_FORK_JOB_POOL_SLOTS", "8")
        .run();
    let max = max_concurrency(&dir);
    assert!(max <= 2, "{max} build scripts ran at once with -j2");
}

#[cargo_test]
fn background_leaves_reserve_for_foreground() {
    let p = counting_project("foo");
    let dir = counter_dir();
    // 4 slots, 1 of them reserved for foreground processes.
    p.cargo("build -j4")
        .env("JP_DIR", &dir)
        .env("CARGO_FORK_JOB_POOL_SLOTS", "4")
        .env("CARGO_FORK_JOB_CLASS", "background")
        .run();
    let max = max_concurrency(&dir);
    assert!(
        max <= 3,
        "{max} build scripts ran at once in the background"
    );
}

#[cargo_test]
fn ide_check_is_background() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `job-pool` deviation, which stock mode turns off");
        return;
    }
    let p = counting_project("foo");
    let dir = counter_dir();
    // `check` with JSON messages is what rust-analyzer runs.
    p.cargo("check -j4 --message-format=json")
        .env("JP_DIR", &dir)
        .env("CARGO_FORK_JOB_POOL_SLOTS", "4")
        .with_stdout_data(str![[r#"
...
"#]])
        .run();
    let max = max_concurrency(&dir);
    assert!(
        max <= 3,
        "{max} build scripts ran at once in the background"
    );
}

#[cargo_test]
fn pool_is_shared_between_processes() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `job-pool` deviation, which stock mode turns off");
        return;
    }
    let p1 = counting_project("one");
    let p2 = counting_project("two");
    let dir = counter_dir();
    let spawn = |p: &Project| {
        p.cargo("build -j4")
            .env("JP_DIR", &dir)
            .env("CARGO_FORK_JOB_POOL_SLOTS", "2")
            .build_command()
            .spawn()
            .unwrap()
    };
    let mut a = spawn(&p1);
    let mut b = spawn(&p2);
    assert!(a.wait().unwrap().success());
    assert!(b.wait().unwrap().success());
    // Two slots between both processes. The second process may still run its
    // first job without a slot if both are taken, like a `make` sub-process.
    let max = max_concurrency(&dir);
    assert!(max <= 3, "{max} build scripts ran at once across processes");
}

fn make_exe() -> &'static str {
    if cfg!(windows) {
        "mingw32-make"
    } else if cfg!(any(
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        "gmake"
    } else {
        "make"
    }
}

/// cargo#6747: a cargo blocked on a file lock lends its `make` token back, so
/// `make` can run other jobs meanwhile.
#[cargo_test]
fn lock_wait_lends_inherited_token() {
    if fork_stock_mode() {
        eprintln!("skipped: needs the `job-pool` deviation, which stock mode turns off");
        return;
    }
    let make = make_exe();
    if cfg!(windows) || Command::new(make).arg("--version").output().is_err() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"
                use std::{env, path::Path, thread, time::{Duration, Instant}};

                fn main() {
                    let marker = env::var("MARKER").unwrap();
                    let start = Instant::now();
                    while !Path::new(&marker).exists() {
                        if start.elapsed() > Duration::from_secs(30) {
                            panic!("the `third` make job never ran");
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            "#,
        )
        .file(
            "Makefile",
            "\
all: first second third

first:
\t+$(CARGO) build

second:
\t+$(CARGO) build

third:
\ttouch $(MARKER)
",
        )
        .build();
    let marker = paths::root().join("marker");
    // `-j2`: `first` and `second` take both tokens. One of them builds and
    // waits for `third`; the other waits for the build directory lock, and
    // must give its token to `third`.
    p.process(make)
        .env("CARGO", cargo_exe())
        .env("MARKER", &marker)
        .arg("-j2")
        .run();
    assert!(marker.exists());
}

#[cargo_test]
fn inherited_jobserver_skips_pool() {
    let make = make_exe();
    if cfg!(windows) || Command::new(make).arg("--version").output().is_err() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file("Makefile", "all:\n\t+$(CARGO) build\n")
        .build();
    p.process(make).env("CARGO", cargo_exe()).arg("-j2").run();
    assert!(!pool_dir().exists());
}
