//! Build outputs that don't depend on where the checkout is (fork deviation
//! [`Deviation::PortablePaths`]).
//!
//! Cargo runs rustc for workspace members with the workspace root as its
//! working directory and source paths relative to it, so most paths rustc
//! records are already relative. The absolute ones are:
//!
//! - the working directory itself (DWARF `DW_AT_comp_dir`, and the directory
//!   rmeta resolves relative source paths against);
//! - files included by absolute path below the workspace root, most often a
//!   build script's output (`include!(concat!(env!("OUT_DIR"), ...))`) when
//!   the build directory is the default `<workspace>/target`.
//!
//! Both are covered by one rule, `--remap-path-prefix=<workspace root>=.`, in
//! every scope (rmeta only drops the local path when every scope is remapped).
//! The result names files relative to the workspace root: rustc's own
//! working directory for workspace members, which is where Cargo, rust-analyzer
//! and debuggers started there resolve them. Same rule as upstream
//! `trim-paths` uses for the workspace (RFC 3127), which is unstable in Cargo,
//! while `--remap-path-prefix` is stable in rustc.
//!
//! What is deliberately not remapped:
//!
//! - `CARGO_HOME` (registry and git sources): it is the same for every
//!   checkout on a machine, and keeping it lets debuggers step into
//!   dependencies.
//! - a build directory outside the workspace, and path dependencies outside
//!   it: the only portable spellings would be tokens (`/cargo/build-dir`) that
//!   neither debuggers nor IDEs can open. Units that embed them stay
//!   non-portable; seeding finds that out by looking for the path.
//! - values: `env!("CARGO_MANIFEST_DIR")`, `env!("OUT_DIR")` used as a string,
//!   `CARGO_BIN_EXE_*`. These are program behaviour; such units are detected
//!   as non-portable by the same path search.
//!
//! The remap is on by default only for units without debuginfo (`check`,
//! release builds, build scripts and proc macros in the dev profile), where it
//! changes nothing a debugger reads. With debuginfo, a relative
//! `DW_AT_comp_dir` makes gdb look for workspace sources relative to its own
//! working directory: it works when the debugger runs in the workspace root
//! (or with CodeLLDB, which resolves relative paths against the VS Code
//! folder), and needs `directory <workspace>` / a source map otherwise. That
//! is opt-in, [`Deviation::PortableDebuginfo`].
//!
//! Explicit settings win: no remap when the profile sets `trim-paths`, or when
//! RUSTFLAGS already remap paths or turn on coverage instrumentation.

use std::ffi::OsString;

use cargo_util_schemas::manifest::TomlTrimPaths;

use super::{BuildContext, Unit};
use crate::fork::Deviation;

/// Mixed into a unit's metadata hash when it is remapped, so remapped and
/// plain artifacts never share a directory or symbol names.
pub const METADATA_MARKER: &str = "fork-portable-paths-v1";

/// Why a unit is built without the remap, for `-v`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// The deviation is off (or stock mode).
    Disabled,
    /// The unit is documentation; rustdoc output is not shared.
    Doc,
    /// The unit has debuginfo and `portable-debuginfo` is off.
    Debuginfo,
    /// The profile sets `trim-paths`.
    TrimPaths,
    /// RUSTFLAGS (or `cargo rustc` arguments) remap paths or add coverage.
    UserFlags,
    /// rustc doesn't run in the workspace root (`-Zroot-dir`), or a
    /// bootstrap-specific workspace remap is set.
    Unusual,
}

/// Whether `unit` is compiled with the workspace root remapped.
pub fn applies(bcx: &BuildContext<'_, '_>, unit: &Unit) -> Result<(), Skip> {
    let fork = bcx.gctx.fork().map_err(|_| Skip::Disabled)?;
    if !fork.is_enabled(Deviation::PortablePaths) {
        return Err(Skip::Disabled);
    }
    if unit.mode.is_doc() || unit.mode.is_doc_test() || unit.mode.is_doc_scrape() {
        return Err(Skip::Doc);
    }
    // `cargo install` of a registry package: the "workspace root" is the
    // package in `CARGO_HOME`, whose diagnostics must keep naming it in full.
    // Scripts aren't shared either.
    if unit.is_std || bcx.ws.is_ephemeral() || bcx.ws.root_maybe().is_embedded() {
        return Err(Skip::Unusual);
    }
    if unit.profile.trim_paths != TomlTrimPaths::None {
        return Err(Skip::TrimPaths);
    }
    if bcx.gctx.cli_unstable().root_dir.is_some()
        || bcx
            .gctx
            .get_env(super::trim_paths::WS_REMAP_ENV)
            .is_ok_and(|v| !v.is_empty())
    {
        return Err(Skip::Unusual);
    }
    let extra = bcx.extra_args_for(unit);
    let user_flags = unit
        .rustflags
        .iter()
        .chain(extra.into_iter().flatten())
        .any(|f| touches_paths(f));
    if user_flags {
        return Err(Skip::UserFlags);
    }
    // `check` emits only metadata: no debuginfo whatever the profile says.
    let debuginfo = unit.profile.debuginfo.is_turned_on() && !unit.mode.is_check();
    if debuginfo {
        if !fork.is_enabled(Deviation::PortableDebuginfo) {
            return Err(Skip::Debuginfo);
        }
        // Split debuginfo on ELF names its `.dwo` files by path; relative to a
        // registry package's working directory that would point nowhere.
        // (Apple's `unpacked` keeps objects the linker records by absolute path.)
        let apple = bcx.target_data.short_name(&unit.kind).contains("apple");
        if unit.profile.split_debuginfo.is_some_and(|s| s != "off") && !apple {
            return Err(Skip::Debuginfo);
        }
    }
    Ok(())
}

/// Whether a user flag already deals with paths: remapping, coverage (whose
/// reports must find sources from wherever the tool runs), or PGO (the remap
/// changes symbol names, so a profile from an unremapped build wouldn't match).
fn touches_paths(flag: &str) -> bool {
    flag.starts_with("--remap-path")
        || flag.starts_with("-Zremap")
        || flag.contains("remap-cwd-prefix")
        || flag.contains("instrument-coverage")
        || flag.contains("profile-generate")
        || flag.contains("profile-use")
        || flag.contains("profile-sample-use")
}

/// The rustc arguments for a unit that [`applies`]: the workspace root, in
/// each spelling rustc might see it, remapped to `.`.
pub fn remap_args(bcx: &BuildContext<'_, '_>) -> Vec<OsString> {
    let root = bcx.ws.root();
    let mut spellings = vec![root.to_path_buf()];
    // rustc's working directory is the resolved path (`getcwd`), while paths
    // Cargo passes (`OUT_DIR`, `--extern`) keep the spelling it was given.
    if let Ok(real) = std::fs::canonicalize(root)
        && real != root
    {
        spellings.push(real);
    }
    spellings
        .into_iter()
        .map(|from| {
            let mut arg = OsString::from("--remap-path-prefix=");
            arg.push(from);
            arg.push("=.");
            arg
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::touches_paths;

    #[test]
    fn user_flags_that_win() {
        for f in [
            "--remap-path-prefix=/a=b",
            "--remap-path-scope=object",
            "-Zremap-cwd-prefix=.",
            "-Cinstrument-coverage",
            "instrument-coverage",
            "-Cprofile-generate=/tmp/pgo",
            "-Cprofile-use=/tmp/merged.profdata",
            "-Zprofile-sample-use=/tmp/a.prof",
        ] {
            assert!(touches_paths(f), "{f}");
        }
        for f in ["-Copt-level=1", "--cfg=remap", "-Ctarget-cpu=native"] {
            assert!(!touches_paths(f), "{f}");
        }
    }
}
