//! Tests for the fork's `early-cutoff` deviation: a unit dirty only because a
//! dependency was rebuilt isn't recompiled when the dependency's outputs are
//! byte-for-byte what it was compiled against.
//!
//! See `src/compiler/early_cutoff.rs` and `fork/design/attempts/early-cutoff.md`.
//! Tests that need the deviation return early in stock mode
//! (`__CARGO_FORK_TEST_MODE=stock`); the others check that whatever must be
//! rebuilt is rebuilt, in both modes.

use crate::prelude::*;
use cargo_test_support::{Project, basic_manifest, fork_stock_mode, project, str};

/// `top` -> `mid` -> `leaf`, all libraries. With `build_rs_output`, `leaf`
/// has a build script that prints it and reruns when `EC_FLAVOR` changes.
fn chain(build_rs_output: Option<&str>) -> Project {
    let mut p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "top"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                mid = { path = "mid" }
            "#,
        )
        .file("src/lib.rs", "pub fn top() -> u32 { mid::mid() + 1 }")
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                leaf = { path = "../leaf" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn mid() -> u32 { leaf::leaf() * 2 }")
        .file(
            "leaf/Cargo.toml",
            r#"
                [package]
                name = "leaf"
                version = "0.1.0"
                edition = "2021"
            "#,
        )
        .file(
            "leaf/src/lib.rs",
            r#"
                fn helper(x: u32) -> u32 { x + 1 }
                pub fn leaf() -> u32 { helper(20) }
            "#,
        );
    if let Some(output) = build_rs_output {
        p = p.file(
            "leaf/build.rs",
            &format!(
                r#"
                    fn main() {{
                        println!("cargo::rerun-if-changed=build.rs");
                        println!("cargo::rerun-if-env-changed=EC_FLAVOR");
                        {output}
                    }}
                "#
            ),
        );
    }
    p.build()
}

#[cargo_test]
fn build_script_rerun_with_same_output_cuts_off() {
    let p = chain(Some(r#"println!("cargo::rustc-cfg=leaf_cfg");"#));
    p.cargo("build").env("EC_FLAVOR", "a").run();
    let expected = if fork_stock_mode() {
        str![[r#"
[DIRTY] leaf v0.1.0 ([ROOT]/foo/leaf): the env variable EC_FLAVOR changed
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[RUNNING] `[ROOT]/foo/target/debug/build/leaf/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name leaf [..]`
[DIRTY] mid v0.1.0 ([ROOT]/foo/mid): info of dependency `leaf` changed
[COMPILING] mid v0.1.0 ([ROOT]/foo/mid)
[RUNNING] `rustc --crate-name mid [..]`
[DIRTY] top v0.1.0 ([ROOT]/foo): info of dependency `mid` changed
[COMPILING] top v0.1.0 ([ROOT]/foo)
[RUNNING] `rustc --crate-name top [..]`
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    } else {
        // The script ran again with the same output: `leaf` isn't recompiled,
        // so neither is anything above it.
        str![[r#"
[DIRTY] leaf v0.1.0 ([ROOT]/foo/leaf): the env variable EC_FLAVOR changed
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[RUNNING] `[ROOT]/foo/target/debug/build/leaf/[HASH]/out/build_script_build`
[FRESH] mid v0.1.0 ([ROOT]/foo/mid)
[FRESH] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    };
    p.cargo("build -v")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(expected)
        .run();
    // Everything is up to date afterwards: the cut-off units recorded the
    // rebuilt dependencies.
    p.cargo("build -v")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[FRESH] leaf v0.1.0 ([ROOT]/foo/leaf)
[FRESH] mid v0.1.0 ([ROOT]/foo/mid)
[FRESH] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn build_script_output_change_rebuilds() {
    let p = chain(Some(
        r#"println!("cargo::rustc-cfg=flavor=\"{}\"", std::env::var("EC_FLAVOR").unwrap());
           println!("cargo::rustc-check-cfg=cfg(flavor, values(\"a\", \"b\"))");"#,
    ));
    p.change_file(
        "leaf/src/lib.rs",
        r#"
            #[cfg(flavor = "a")] pub fn leaf() -> u32 { 1 }
            #[cfg(flavor = "b")] pub fn leaf() -> u32 { 2 }
        "#,
    );
    p.cargo("build").env("EC_FLAVOR", "a").run();
    p.cargo("build")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[COMPILING] mid v0.1.0 ([ROOT]/foo/mid)
[COMPILING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn native_libs_rule_out_rlib_cutoff() {
    // rustc bundles native libraries into an rlib without listing them in
    // dep-info, so an rlib whose build script passes any is rebuilt whenever
    // the script runs. Its dependents are then cut off as usual if its rmeta
    // didn't change. `check` reads no native libraries.
    if fork_stock_mode() {
        return;
    }
    let p = chain(Some(
        r#"println!("cargo::rustc-link-search=native=/nonexistent-ec");"#,
    ));
    p.cargo("build").env("EC_FLAVOR", "a").run();
    p.cargo("build -v")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[DIRTY] leaf v0.1.0 ([ROOT]/foo/leaf): the env variable EC_FLAVOR changed
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[RUNNING] `[ROOT]/foo/target/debug/build/leaf/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name leaf [..]`
[FRESH] mid v0.1.0 ([ROOT]/foo/mid)
[FRESH] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("check").env("EC_FLAVOR", "a").run();
    p.cargo("check -v")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[DIRTY] leaf v0.1.0 ([ROOT]/foo/leaf): the env variable EC_FLAVOR changed
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[RUNNING] `[ROOT]/foo/target/debug/build/leaf/[HASH]/out/build_script_build`
[FRESH] mid v0.1.0 ([ROOT]/foo/mid)
[FRESH] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

/// `chain` without a build script.
fn plain_chain() -> Project {
    chain(None)
}

#[cargo_test]
fn touch_with_mtime_freshness_cuts_off() {
    // Without content freshness a touched file rebuilds its crate. Without
    // incremental (release) rustc's output is deterministic: the `.rmeta` is
    // identical, so nothing above `leaf` is recompiled.
    if fork_stock_mode() {
        return;
    }
    let p = plain_chain();
    p.cargo("build --release")
        .env("CARGO_FORK_DISABLE", "content-freshness")
        .run();
    let later = filetime::FileTime::from_unix_time(filetime::FileTime::now().unix_seconds() + 5, 0);
    filetime::set_file_mtime(p.root().join("leaf/src/lib.rs"), later).unwrap();
    p.cargo("build --release -v")
        .env("CARGO_FORK_DISABLE", "content-freshness")
        .with_stderr_data(str![[r#"
[DIRTY] leaf v0.1.0 ([ROOT]/foo/leaf): the file `leaf/src/lib.rs` has changed ([TIME_DIFF_AFTER_LAST_BUILD])
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[RUNNING] `rustc --crate-name leaf [..]`
[FRESH] mid v0.1.0 ([ROOT]/foo/mid)
[FRESH] top v0.1.0 ([ROOT]/foo)
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn disabled_rebuilds_like_stock() {
    let p = plain_chain();
    p.cargo("build --release")
        .env("CARGO_FORK_DISABLE", "content-freshness,early-cutoff")
        .run();
    let later = filetime::FileTime::from_unix_time(filetime::FileTime::now().unix_seconds() + 5, 0);
    filetime::set_file_mtime(p.root().join("leaf/src/lib.rs"), later).unwrap();
    p.cargo("build --release")
        .env("CARGO_FORK_DISABLE", "content-freshness,early-cutoff")
        .with_stderr_data(str![[r#"
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[COMPILING] mid v0.1.0 ([ROOT]/foo/mid)
[COMPILING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn private_body_edit_rebuilds_dependents() {
    // The body is part of the SVH, which every dependent's metadata records:
    // dependents must be rebuilt (or later compilations fail with E0460).
    let p = plain_chain();
    p.cargo("build").run();
    p.change_file(
        "leaf/src/lib.rs",
        r#"
            fn helper(x: u32) -> u32 { x + 2 }
            pub fn leaf() -> u32 { helper(20) }
        "#,
    );
    p.cargo("build")
        .with_stderr_data(str![[r#"
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[COMPILING] mid v0.1.0 ([ROOT]/foo/mid)
[COMPILING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("check").run();
    p.change_file(
        "leaf/src/lib.rs",
        r#"
            fn helper(x: u32) -> u32 { x + 3 }
            pub fn leaf() -> u32 { helper(20) }
        "#,
    );
    p.cargo("check")
        .with_stderr_data(str![[r#"
[CHECKING] leaf v0.1.0 ([ROOT]/foo/leaf)
[CHECKING] mid v0.1.0 ([ROOT]/foo/mid)
[CHECKING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn binaries_relink_and_proc_macro_changes_rebuild_users() {
    // A proc macro's behaviour is its code: changing it rebuilds its users.
    // Binaries link every dependency's object code and are never cut off.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                user = { path = "user" }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("value {}", user::value()); }"#,
        )
        .file(
            "user/Cargo.toml",
            r#"
                [package]
                name = "user"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                pm = { path = "../pm" }
            "#,
        )
        .file("user/src/lib.rs", "pub fn value() -> u32 { pm::val!() }")
        .file(
            "pm/Cargo.toml",
            r#"
                [package]
                name = "pm"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "pm/src/lib.rs",
            r#"
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn val(_: TokenStream) -> TokenStream { "1".parse().unwrap() }
            "#,
        )
        .build();
    p.cargo("run")
        .with_stdout_data(str![[r#"
value 1

"#]])
        .run();
    p.change_file(
        "pm/src/lib.rs",
        r#"
            use proc_macro::TokenStream;
            #[proc_macro]
            pub fn val(_: TokenStream) -> TokenStream { "2".parse().unwrap() }
        "#,
    );
    p.cargo("run")
        .with_stderr_data(str![[r#"
[COMPILING] pm v0.1.0 ([ROOT]/foo/pm)
[COMPILING] user v0.1.0 ([ROOT]/foo/user)
[COMPILING] foo v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s
[RUNNING] `target/debug/foo`

"#]])
        .with_stdout_data(str![[r#"
value 2

"#]])
        .run();
}

#[cargo_test]
fn cut_off_unit_replays_warnings() {
    if fork_stock_mode() {
        return;
    }
    let p = chain(Some(r#"println!("cargo::rustc-cfg=leaf_cfg");"#));
    p.change_file(
        "src/lib.rs",
        "pub fn top() -> u32 { let unused = 1; mid::mid() + 1 }",
    );
    p.cargo("check").env("EC_FLAVOR", "a").run();
    p.cargo("check")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[WARNING] unused variable: `unused`
...
[WARNING] `top` (lib) generated 1 warning[..]
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn binary_above_cut_off_units_is_fresh_next_time() {
    // A cut-off unit's timestamp moves to "now", and a binary linked right
    // after must still be newer, or every later build relinks it.
    let p = chain(Some(r#"println!("cargo::rustc-cfg=leaf_cfg");"#));
    p.change_file("src/main.rs", "fn main() { println!(\"{}\", top::top()); }");
    p.cargo("build").env("EC_FLAVOR", "a").run();
    p.cargo("build").env("EC_FLAVOR", "b").run();
    p.cargo("build")
        .env("EC_FLAVOR", "b")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    p.cargo("run")
        .env("EC_FLAVOR", "b")
        .with_stdout_data(str![[r#"
43

"#]])
        .run();
}

/// The `.rmeta` of `leaf` in a release build.
fn leaf_rmeta(p: &Project) -> Vec<u8> {
    let path = walkdir::WalkDir::new(p.build_dir().join("release"))
        .into_iter()
        .filter_map(|e| e.ok())
        .map(|e| e.into_path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libleaf-") && n.ends_with(".rmeta"))
        })
        .expect("leaf's rmeta");
    std::fs::read(path).unwrap()
}

#[cargo_test]
fn record_left_by_a_build_without_the_deviation_is_not_trusted() {
    // `leaf` changes A -> B -> A. The build of B runs with the deviation off
    // (as stock or an older Cargo would), so `mid` is recompiled against B
    // without its record being updated; the record still describes A. When
    // `leaf` is back to A, `mid` must not be cut off: it was compiled against
    // B (the stale rlib would also fail to link: E0460). Content freshness is
    // off: with it, going back to A restores A's stashed outputs instead.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "top"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                mid = { path = "mid" }
            "#,
        )
        .file("src/main.rs", "fn main() { println!(\"{}\", mid::mid()); }")
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                leaf = { path = "../leaf" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn mid() -> u32 { leaf::LEAF * 2 }")
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file("leaf/src/lib.rs", "pub const LEAF: u32 = 1;")
        .build();
    p.cargo("run --release")
        .env("CARGO_FORK_DISABLE", "content-freshness")
        .with_stdout_data("2\n")
        .run();
    let a = leaf_rmeta(&p);

    p.change_file("leaf/src/lib.rs", "pub const LEAF: u32 = 2;");
    p.cargo("run --release")
        .env("CARGO_FORK_DISABLE", "content-freshness,early-cutoff")
        .with_stdout_data("4\n")
        .run();

    p.change_file("leaf/src/lib.rs", "pub const LEAF: u32 = 1;");
    p.cargo("run --release")
        .env("CARGO_FORK_DISABLE", "content-freshness")
        .with_stderr_data(str![[r#"
[COMPILING] leaf v0.1.0 ([ROOT]/foo/leaf)
[COMPILING] mid v0.1.0 ([ROOT]/foo/mid)
[COMPILING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `release` profile [optimized] target(s) in [ELAPSED]s
[RUNNING] `target/release/top[EXE]`

"#]])
        .with_stdout_data("2\n")
        .run();
    // What makes this a test of the record: `leaf` is back to the bytes the
    // record of `mid` names.
    assert!(leaf_rmeta(&p) == a, "leaf's rmeta isn't deterministic");
}

#[cargo_test]
fn rebuilt_dependency_a_crate_does_not_use_cuts_off_its_users() {
    // `mid` declares `leaf` but never refers to it, so its metadata doesn't
    // mention `leaf`: `mid` is recompiled (stock Cargo can't know) into the
    // same `.rmeta`, and `top` is cut off.
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "top"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                mid = { path = "mid" }
            "#,
        )
        .file(
            "src/lib.rs",
            "extern crate mid; pub fn top() -> u32 { mid::mid() }",
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                leaf = { path = "../leaf" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn mid() -> u32 { 1 }")
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file("leaf/src/lib.rs", "pub fn leaf() {}")
        .build();
    p.cargo("check").run();
    p.change_file("leaf/src/lib.rs", "pub fn leaf() { println!(); }");
    let expected = if fork_stock_mode() {
        str![[r#"
[CHECKING] leaf v0.1.0 ([ROOT]/foo/leaf)
[CHECKING] mid v0.1.0 ([ROOT]/foo/mid)
[CHECKING] top v0.1.0 ([ROOT]/foo)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    } else {
        str![[r#"
[CHECKING] leaf v0.1.0 ([ROOT]/foo/leaf)
[CHECKING] mid v0.1.0 ([ROOT]/foo/mid)
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    };
    p.cargo("check").with_stderr_data(expected).run();
    p.cargo("check")
        .with_stderr_data(str![[r#"
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}

#[cargo_test]
fn old_style_build_script_rerun_cuts_off_its_own_check() {
    // A build script without `rerun-if` reruns when any file of its package
    // changes; if it prints the same, the package's own `check` unit (whose
    // sources didn't change) isn't run again.
    let p = project()
        .file("src/lib.rs", "pub fn f() {}")
        .file(
            "build.rs",
            "fn main() { println!(\"cargo::rustc-cfg=from_script\"); }",
        )
        .build();
    p.cargo("check").run();
    p.change_file("notes.txt", "unrelated");
    let expected = if fork_stock_mode() {
        str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the precalculated components changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name foo [..]`
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    } else {
        str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): the precalculated components changed
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]]
    };
    p.cargo("check -v").with_stderr_data(expected).run();
    p.change_file("src/lib.rs", "pub fn f() {} pub fn g() {}");
    p.cargo("check -v")
        .with_stderr_data(str![[r#"
[DIRTY] foo v0.0.1 ([ROOT]/foo): [..]
[COMPILING] foo v0.0.1 ([ROOT]/foo)
[RUNNING] `[ROOT]/foo/target/debug/build/foo/[HASH]/out/build_script_build`
[RUNNING] `rustc --crate-name foo [..]`
[FINISHED] `dev` profile [unoptimized + full debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
}
