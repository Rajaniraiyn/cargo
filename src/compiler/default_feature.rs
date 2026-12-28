//! Compiles a dependency only once with and without its `default` feature, if that is the same.
//!
//! `default` usually only turns on other features. `foo = "1"` and
//! `foo = { version = "1", default-features = false, features = ["all", "of", "them"] }` then
//! mean the same, but rustc gets a `--cfg feature="default"` in one case, which gives `foo` and
//! everything that depends on it another hash. This is why projects with the same dependencies
//! often can't share them.
//!
//! So `default` is left out of a unit's features if the package comes from a registry, and
//! nothing in the package can tell the difference. The features it turns on stay, as do the
//! optional dependencies.
//!
//! Other features aren't treated like this, although many have no effect of their own either: a
//! macro of another crate can expand to `cfg(feature = "std")`, which is about the crate that
//! uses the macro. The package's own files don't show that.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use cargo_util::collections::{HashMap, HashSet};
use cargo_util::paths;
use memchr::memmem;
use regex::bytes::Regex;
use tracing::debug;

use crate::resolver::Resolve;
use crate::util::{CargoResult, GlobalContext, fork};
use crate::workspace::{Package, PackageId, PackageSet};

/// Build dependencies which are known not to look at the features of the package.
const HARMLESS_BUILD_DEPENDENCIES: &[&str] = &[
    "autocfg",
    "cc",
    "cmake",
    "pkg-config",
    "rustc_version",
    "vcpkg",
    "version_check",
];

static FEATURE_DEFAULT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r##"feature\s*=\s*(r#*)?"default""##).unwrap());
static FEATURE_IN_MACRO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"feature\s*=\s*\$").unwrap());

/// A package that wasn't seen before.
struct Unknown {
    id: PackageId,
    key: String,
    root: PathBuf,
}

/// Finds the packages for which it makes no difference if `default` is activated.
///
/// Looking at all files of a package is slow, but packages in a registry never change. So the
/// answers are stored in a file.
pub fn find_unused(
    gctx: &GlobalContext,
    resolve: &Resolve,
    packages: &PackageSet<'_>,
) -> HashSet<PackageId> {
    let mut unused = HashSet::default();
    let Some(storage) = gctx.shared_storage_dir() else {
        return unused;
    };
    if !fork::enabled(gctx, "shared-units") {
        return unused;
    }
    let path = storage.join("default-features.json");
    // Whether `default` is used, by `package_key`.
    let mut known: HashMap<String, bool> = fork::read_json(&path).unwrap_or_default();
    let mut unknown = Vec::new();
    for pkg in packages.packages() {
        let id = pkg.package_id();
        if !id.source_id().is_registry()
            || !resolve.features(id).iter().any(|f| f.as_str() == "default")
            || has_unknown_build_dependencies(pkg)
        {
            continue;
        }
        let Some(key) = package_key(pkg) else {
            continue;
        };
        match known.get(&key) {
            Some(true) => {}
            Some(false) => {
                unused.insert(id);
            }
            None => unknown.push(Unknown {
                id,
                key,
                root: pkg.root().to_path_buf(),
            }),
        }
    }
    if unknown.is_empty() {
        return unused;
    }

    for (package, used) in unknown.iter().zip(scan(&unknown)) {
        if !used {
            unused.insert(package.id);
        }
        known.insert(package.key.clone(), used);
    }
    // Whatever another Cargo writes at the same time is only lost, and found out again.
    fork::write_json(&path, &known);
    unused
}

/// Whether each of `packages` looks at `default`.
fn scan(packages: &[Unknown]) -> Vec<bool> {
    let next = AtomicUsize::new(0);
    let results = packages
        .iter()
        .map(|_| AtomicBool::new(true))
        .collect::<Vec<_>>();
    let threads = thread::available_parallelism().map_or(1, |n| n.get());
    thread::scope(|scope| {
        for _ in 0..threads.min(packages.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(package) = packages.get(index) else {
                        break;
                    };
                    let used = mentioned_in(&package.root).unwrap_or_else(|e| {
                        debug!("failed to look for features in {}: {e:#}", package.key);
                        true
                    });
                    results[index].store(used, Ordering::Relaxed);
                }
            });
        }
    });
    results.into_iter().map(AtomicBool::into_inner).collect()
}

fn package_key(pkg: &Package) -> Option<String> {
    let checksum = pkg.manifest().summary().checksum()?;
    Some(format!("{}-{}-{checksum}", pkg.name(), pkg.version()))
}

/// Libraries for build scripts can read `CARGO_FEATURE_*` as well, like `system-deps` does.
fn has_unknown_build_dependencies(pkg: &Package) -> bool {
    pkg.dependencies().iter().any(|dep| {
        dep.is_build() && !HARMLESS_BUILD_DEPENDENCIES.contains(&dep.package_name().as_str())
    })
}

/// Whether any file in `root` could depend on whether `default` is activated.
fn mentioned_in(root: &Path) -> CargoResult<bool> {
    // A macro with `cfg(feature = $name)` gets the name from somewhere else in the package.
    let mut has_name = false;
    let mut has_macro = false;
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let is_manifest = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("Cargo."));
        if is_manifest || path.extension().is_some_and(|ext| ext == "md") {
            continue;
        }
        let text = paths::read_bytes(path)?;
        has_name |= memmem::find(&text, b"\"default\"").is_some();
        has_macro |= FEATURE_IN_MACRO.is_match(&text);
        if is_mentioned(&text) || (has_name && has_macro) {
            debug!("the `default` feature may be used in `{}`", path.display());
            return Ok(true);
        }
    }
    Ok(false)
}

/// This may be `true` for unrelated text, but never `false` if the feature is used.
fn is_mentioned(text: &[u8]) -> bool {
    let contains = |needle: &str| memmem::find(text, needle.as_bytes()).is_some();
    if FEATURE_DEFAULT.is_match(text) || contains("CARGO_CFG_FEATURE") {
        return true;
    }
    // `CARGO_FEATURE_STD` is fine, but not `CARGO_FEATURE_DEFAULT` or `CARGO_FEATURE_{name}`.
    let prefix = "CARGO_FEATURE";
    if memmem::find_iter(text, prefix).any(|start| {
        let name = &text[start + prefix.len()..];
        let len = name
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
            .count();
        len < 2 || name[0] != b'_' || b"_DEFAULT".starts_with(&name[..len])
    }) {
        return true;
    }
    // Reads all variables, or puts their names together.
    contains("env::vars") || contains("vars_os()") || contains("vars()") || contains("\"CARGO_\"")
}

#[cfg(test)]
mod tests {
    use super::is_mentioned;

    #[test]
    fn mentions() {
        for text in [
            r#"#[cfg(feature = "default")]"#,
            r#"cfg!(any(feature="default", unix))"#,
            "#[cfg(feature\n=  r#\"default\"#)]",
            r#"env::var("CARGO_FEATURE_DEFAULT")"#,
            r#"env::var(format!("CARGO_FEATURE_{name}"))"#,
            r#"name.strip_prefix("CARGO_FEATURE")"#,
            r#"env::var("CARGO_CFG_FEATURE")"#,
            "for (k, v) in std::env::vars() {}",
            "use std::env::vars_os; vars_os()",
            r#"["CARGO_", "FEATURE_", "DEFAULT"].concat()"#,
        ] {
            assert!(is_mentioned(text.as_bytes()), "{text}");
        }
        for text in [
            r#"#[cfg(feature = "std")] fn default() {}"#,
            r#"env::var_os("CARGO_FEATURE_STD")"#,
            r#"env::var("CARGO_FEATURE_DEFAULT_TLS")"#,
            r#"env::var("CARGO_CFG_TARGET_OS")"#,
            "impl Default for Foo {}",
            r#"formatter.field("default", &self.default)"#,
        ] {
            assert!(!is_mentioned(text.as_bytes()), "{text}");
        }
    }
}
