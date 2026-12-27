//! Tests that fewer jobs run while memory is low, see `src/compiler/job_queue/memory.rs`.

use crate::prelude::*;
use cargo_test_support::{Project, basic_manifest, project};

/// Two dependencies whose build scripts wait for each other, and print whether they met.
fn meeting_build_scripts(wait_ms: u32) -> Project {
    let script = |me: &str, other: &str| {
        format!(
            r#"
                use std::path::Path;
                use std::time::{{Duration, Instant}};

                fn main() {{
                    let me = Path::new("../running-{me}");
                    std::fs::write(me, "").unwrap();
                    let start = Instant::now();
                    let mut met = false;
                    while !met && start.elapsed() < Duration::from_millis({wait_ms}) {{
                        met = Path::new("../running-{other}").exists();
                        std::thread::sleep(Duration::from_millis(10));
                    }}
                    // Give the other one time to notice.
                    std::thread::sleep(Duration::from_millis(100));
                    std::fs::remove_file(me).unwrap();
                    println!("cargo::warning={me} met the other: {{met}}");
                }}
            "#
        )
    };
    let manifest = |name| basic_manifest(name, "0.1.0");
    project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\n[dependencies]\na = {{ path = \"a\" }}\nb = {{ path = \"b\" }}\n",
                manifest("foo")
            ),
        )
        .file("src/lib.rs", "")
        .file("a/Cargo.toml", &manifest("a"))
        .file("a/build.rs", &script("a", "b"))
        .file("a/src/lib.rs", "")
        .file("b/Cargo.toml", &manifest("b"))
        .file("b/build.rs", &script("b", "a"))
        .file("b/src/lib.rs", "")
        .build()
}

// Elsewhere, the available memory is unknown.
#[cfg(any(windows, target_os = "linux"))]
#[cargo_test]
fn one_job_at_a_time_without_memory() {
    meeting_build_scripts(300)
        .cargo("check -j4")
        .env("CARGO_FORK_WATCH_MEMORY", "true")
        .env("__CARGO_TEST_LOW_MEMORY_CHECKS", "1000000")
        .with_stderr_contains("[WARNING] a@0.1.0: a met the other: false")
        .with_stderr_contains("[WARNING] b@0.1.0: b met the other: false")
        .run();
}

#[cargo_test]
fn uses_all_jobs_again_when_there_is_memory() {
    meeting_build_scripts(60_000)
        .cargo("check -j4")
        .env("CARGO_FORK_WATCH_MEMORY", "true")
        .env("__CARGO_TEST_LOW_MEMORY_CHECKS", "3")
        .with_stderr_contains("[WARNING] a@0.1.0: a met the other: true")
        .with_stderr_contains("[WARNING] b@0.1.0: b met the other: true")
        .run();
}
