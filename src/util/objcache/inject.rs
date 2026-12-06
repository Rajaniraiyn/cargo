//! Putting the shims in front of the compilers a build script runs.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use cargo_util::ProcessBuilder;

use super::args::family_for;
use super::bases::Bases;
use super::shim::KNOWN_WRAPPERS;
use super::store::{Cache, parse_size};
use super::{DEFAULT_MAX_SIZE, ENV_BASES, ENV_DIR, ENV_MAX_SIZE, SHIM_MARKER};
use crate::GlobalContext;
use crate::compiler::{BuildRunner, CompileKind, Unit};
use crate::fork::Deviation;
use crate::util::errors::CargoResult;

/// Sets up `cmd`, a build script about to run for `unit`, to use the cache,
/// unless the deviation is off or the build already uses a compiler cache.
pub fn configure_build_script(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    cmd: &mut ProcessBuilder,
) -> CargoResult<()> {
    let bcx = build_runner.bcx;
    let gctx = bcx.gctx;
    if !gctx.fork()?.is_enabled(Deviation::NativeObjectCache) {
        return Ok(());
    }
    let triples = [
        bcx.target_data.short_name(&unit.kind).to_string(),
        bcx.host_triple().to_string(),
    ];
    if let Some(why) = user_cache(cmd, &triples) {
        tracing::debug!("native-object-cache: not used for {}: {why}", unit.pkg);
        return Ok(());
    }
    let root = gctx
        .cargo_home()
        .as_path_unlocked()
        .join(".fork")
        .join("objcache");
    let path = cmd.get_env("PATH").unwrap_or_default();
    let Some(shims) = shim_dir(gctx, &root, &path) else {
        return Ok(());
    };

    let files = build_runner.files();
    let host_root = files.layout(CompileKind::Host).build_dir().root();
    let unit_root = files.layout(unit.kind).build_dir().root();
    let artifact_root = files
        .layout(CompileKind::Host)
        .artifact_dir()
        .and_then(|a| a.dest().parent());
    let mut dirs: Vec<(&str, &Path)> = vec![
        ("build", host_root),
        ("manifest", unit.pkg.root()),
        ("workspace", bcx.ws.root()),
        ("home", gctx.cargo_home().as_path_unlocked()),
    ];
    if unit_root != host_root {
        dirs.push(("target-build", unit_root));
    }
    if let Some(a) = artifact_root.filter(|a| *a != host_root) {
        dirs.push(("artifact", a));
    }

    let mut paths = vec![shims];
    paths.extend(std::env::split_paths(&path));
    let Ok(path) = std::env::join_paths(paths) else {
        return Ok(());
    };
    cmd.env("PATH", path)
        .env(ENV_DIR, &root)
        .env(ENV_BASES, Bases::encode(dirs));
    Ok(())
}

/// Why the build already caches C compiles, if it does.
fn user_cache(cmd: &ProcessBuilder, triples: &[String]) -> Option<String> {
    let stem_of = |v: &OsString| -> Option<String> {
        let first = v.to_str()?.split_whitespace().next()?;
        Some(Path::new(first).file_stem()?.to_str()?.to_ascii_lowercase())
    };
    if let Some(w) = cmd.get_env("RUSTC_WRAPPER") {
        if stem_of(&w)
            .is_some_and(|s| ["sccache", "cachepot", "buildcache", "kache"].contains(&s.as_str()))
        {
            return Some("RUSTC_WRAPPER is a compiler cache that the cc crate also uses".into());
        }
    }
    for var in [
        "CC_KNOWN_WRAPPER_CUSTOM",
        "CMAKE_C_COMPILER_LAUNCHER",
        "CMAKE_CXX_COMPILER_LAUNCHER",
        "CMAKE_ASM_COMPILER_LAUNCHER",
        "CMAKE_OBJC_COMPILER_LAUNCHER",
        "CMAKE_OBJCXX_COMPILER_LAUNCHER",
    ] {
        if cmd.get_env(var).is_some_and(|v| !v.is_empty()) {
            return Some(format!("{var} is set"));
        }
    }
    let mut vars = Vec::new();
    for tool in ["CC", "CXX"] {
        vars.push(tool.to_string());
        vars.push(format!("HOST_{tool}"));
        vars.push(format!("TARGET_{tool}"));
        for t in triples {
            vars.push(format!("{tool}_{t}"));
            vars.push(format!("{tool}_{}", t.replace('-', "_")));
        }
    }
    for var in vars {
        if let Some(v) = cmd.get_env(&var) {
            if stem_of(&v).is_some_and(|s| KNOWN_WRAPPERS.contains(&s.as_str())) {
                return Some(format!("{var} starts with a compiler cache"));
            }
        }
    }
    None
}

/// The shim directory for this cargo executable and the compilers on `path`,
/// created on first use. Also enforces the cache's size budget now and then.
fn shim_dir(gctx: &GlobalContext, root: &Path, path: &std::ffi::OsStr) -> Option<PathBuf> {
    static MEMO: Mutex<Option<((PathBuf, OsString), Option<PathBuf>)>> = Mutex::new(None);
    let key = (root.to_path_buf(), path.to_os_string());
    let mut memo = MEMO.lock().unwrap();
    if let Some((k, dir)) = &*memo {
        if *k == key {
            return dir.clone();
        }
    }
    let dir = create_shim_dir(root, path);
    if dir.is_some() {
        let max = gctx
            .get_env(ENV_MAX_SIZE)
            .ok()
            .and_then(parse_size)
            .unwrap_or(DEFAULT_MAX_SIZE);
        let cache = Cache::new(root.to_path_buf());
        // Detached: a trim cut short by cargo exiting is harmless.
        let _ = std::thread::Builder::new()
            .name("objcache-trim".into())
            .spawn(move || cache.maybe_trim(max));
    }
    *memo = Some((key, dir.clone()));
    dir
}

/// Compiler names on `path` worth a shim, mapped to where they were found.
fn compilers_on(path: &std::ffi::OsStr) -> BTreeMap<String, PathBuf> {
    let mut found = BTreeMap::new();
    let mut seen = cargo_util::collections::HashSet::default();
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() || dir.join(SHIM_MARKER).exists() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if family_for(name).is_none() || !seen.insert(name.to_string()) {
                continue;
            }
            let full = dir.join(name);
            if !is_executable(&full) {
                seen.remove(name);
                continue;
            }
            // A ccache masquerade link (or similar) already caches.
            let resolved = fs::canonicalize(&full).unwrap_or_else(|_| full.clone());
            let is_wrapper = resolved
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| KNOWN_WRAPPERS.contains(&s.to_ascii_lowercase().as_str()));
            if !is_wrapper {
                found.insert(name.to_string(), full);
            }
        }
    }
    found
}

fn is_executable(path: &Path) -> bool {
    let Ok(md) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.is_file() && md.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        md.is_file()
    }
}

fn create_shim_dir(root: &Path, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let names = compilers_on(path);
    if names.is_empty() {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(exe.to_string_lossy().as_bytes());
    if cfg!(windows) {
        // Hard links and copies don't follow a rebuilt cargo.
        let md = fs::metadata(&exe).ok()?;
        h.update(&md.len().to_le_bytes());
        h.update(format!("{:?}", md.modified().ok()).as_bytes());
    }
    for name in names.keys() {
        h.update(name.as_bytes());
        h.update(b"\0");
    }
    let parent = root.join("shims");
    let dir = parent.join(&h.finalize().to_hex()[..16]);
    if dir.join(SHIM_MARKER).exists() {
        return Some(dir);
    }
    fs::create_dir_all(&parent).ok()?;
    let tmp = parent.join(format!(".tmp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let built = (|| -> std::io::Result<()> {
        fs::create_dir(&tmp)?;
        for name in names.keys() {
            link(&exe, &tmp.join(name))?;
        }
        fs::write(tmp.join(SHIM_MARKER), b"")
    })();
    if built.is_err() {
        let _ = fs::remove_dir_all(&tmp);
        return None;
    }
    if fs::rename(&tmp, &dir).is_err() {
        // Another cargo made it first.
        let _ = fs::remove_dir_all(&tmp);
    }
    dir.join(SHIM_MARKER).exists().then_some(dir)
}

#[cfg(unix)]
fn link(exe: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(exe, at)
}

#[cfg(not(unix))]
fn link(exe: &Path, at: &Path) -> std::io::Result<()> {
    fs::hard_link(exe, at).or_else(|_| fs::copy(exe, at).map(|_| ()))
}
