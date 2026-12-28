//! Skips running rustc when its exact inputs were already compiled on this machine.
//!
//! Upstream's [`SharedStorage`] stores the outputs of registry and git dependencies by
//! content, which saves disk space, but every checkout still has to compile them first.
//! This module adds the missing index, from *what goes into* a rustc invocation to the
//! stored outputs, so that another checkout, target directory or a build after
//! `cargo clean` links the outputs into place instead.
//!
//! # What identifies an invocation
//!
//! The key is computed right before rustc would run, from the final command line. At that
//! point build scripts have run and dependencies are on disk, so nothing is predicted:
//!
//! * the compiler: its path, size, modification time and `rustc -vV`;
//! * the arguments and the environment variables Cargo sets explicitly;
//! * the *contents* of the files passed as `--extern`. An `.rmeta` records the hashes of
//!   the crates it was built against, so this covers transitive dependencies as well.
//!   Units that link (proc macros and build scripts) also hash every library in their
//!   search path, as those end up in the output.
//!
//! Dependency contents are used, and not the dependencies' keys, because rustc refuses to
//! combine crates that were built against different builds of a shared dependency.
//!
//! Other environment variables a crate reads (`option_env!`) are only known after it was
//! compiled. They are recorded with the outputs and compared before those are used.
//!
//! # `OUT_DIR`
//!
//! A crate that includes generated code (`include!(concat!(env!("OUT_DIR"), ..))`) has the
//! path of `OUT_DIR` baked in, which would make it, and everything that depends on it,
//! different in every checkout. So `OUT_DIR` is copied to a directory named after its
//! contents, and rustc is given that path. Equal contents then mean an equal path.
//! Such a directory is never modified. The build script itself, and everything Cargo
//! reports about it, keeps using the `OUT_DIR` in the build directory.
//!
//! # When in doubt, compile
//!
//! Every function here answers "don't know" rather than guessing: anything that could make
//! the output depend on something outside the key makes the unit ineligible, and any error
//! means that rustc runs as usual.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, bail};
use cargo_util::collections::{HashMap, HashSet};
use cargo_util::{ProcessBuilder, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::CargoResult;
use crate::compiler::check_after_build;
use crate::compiler::fingerprint::parse_rustc_dep_info;
use crate::compiler::layout::SharedStorageLayout;
use crate::compiler::shared_storage::{SharedStorage, UnitOutputEntry, hash};
use crate::compiler::{
    BuildContext, BuildRunner, CompileKind, CompileMode, ExecStats, Executor, TargetInfo, Unit,
};
use crate::util::fork;
use crate::util::fork::is_recent;
use crate::util::hex::short_hash;
use crate::workspace::{PackageId, Target};

/// Bump when the meaning of a key or an [`Action`] changes.
const KEY_VERSION: &str = "2";

/// Build scripts with more output than this don't get their `OUT_DIR` shared.
const MAX_OUT_DIR_BYTES: u64 = 128 * 1024 * 1024;
const MAX_OUT_DIR_FILES: usize = 4096;

/// How long an `OUT_DIR` copy is safe from garbage collection after it was last used. This
/// only has to be longer than a build takes.
const OUT_DIR_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// How often to tell garbage collection what is used.
const USAGE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Variables that Cargo sets on rustc, but that aren't part of the key because they differ
/// between checkouts or invocations. If a crate does read one, it is compared like any
/// other variable from the environment.
const VOLATILE_ENV: &[&str] = &[
    "CARGO",
    "CARGO_MAKEFLAGS",
    "MAKEFLAGS",
    "MFLAGS",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_TARGET_TMPDIR",
];

/// Variables from the environment that change what rustc or the linker does.
const COMPILER_ENV: &[&str] = &[
    "RUSTC_BOOTSTRAP",
    "RUST_TARGET_PATH",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
];

/// Flags whose effect depends on files or hardware that the key doesn't see, or that write
/// something other than the usual outputs.
const UNSUPPORTED_FLAGS: &[&str] = &[
    "incremental",
    "profile-use",
    "profile-sample-use",
    "target-cpu=native",
    "tune-cpu=native",
    "save-temps",
    "self-profile",
    "plugins",
    "dump-",
    "llvm-time-trace",
    "remark-dir",
];

/// The stored result of one rustc invocation.
#[derive(Debug, Serialize, Deserialize)]
struct Action {
    /// Hash of the stored [`UnitOutputEntry`], which is what garbage collection tracks.
    unit_output: String,
    files: BTreeMap<PathBuf, StoredFile>,
    /// Variables the crate read that aren't part of the key.
    env: Vec<(String, Option<String>)>,
    /// The `OUT_DIR` copies the invocation used.
    out_dirs: Vec<String>,
    /// Diagnostics, as in the unit's message cache.
    messages: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredFile {
    hash: String,
    /// Size and modification time of the stored object. Objects can be hardlinked into
    /// build directories, so this notices if something modified one in place.
    len: u64,
    mtime: (i64, u32),
    executable: bool,
}

/// An invocation that can be looked up and, if rustc has to run, stored.
#[derive(Debug, Clone)]
pub struct ActionKey {
    hash: String,
    /// Names of the variables that are part of the key.
    keyed_env: HashSet<String>,
    out_dirs: Vec<String>,
}

/// What happened to the outputs of a unit.
enum Outcome {
    /// They weren't stored, so rustc runs.
    Missing {
        key: ActionKey,
        pkg_root: PathBuf,
        message_cache: PathBuf,
        library: Option<String>,
    },
    /// They were in the storage, as the [`Action::unit_output`] with this hash.
    Restored(String),
}

pub struct ActionCache {
    storage: Arc<SharedStorage>,
    cargo_home: PathBuf,
    ws_root: PathBuf,
    build_dir: PathBuf,
    sysroot: PathBuf,
    rustc: String,
    config_env: HashSet<String>,
    no_reflink: AtomicBool,
    /// Hashes of dependencies. A unit's outputs don't change after it was built, so within
    /// one Cargo process they need to be read only once.
    file_hashes: Mutex<HashMap<PathBuf, String>>,
    /// Maps `OUT_DIR`s to their copies.
    out_dirs: Mutex<HashMap<PathBuf, Arc<OnceLock<Option<PathBuf>>>>>,
    /// The part of a key for the libraries in a directory. A unit is only compiled when these
    /// are complete, and many units depend on the same ones.
    libraries: Mutex<HashMap<(PathBuf, bool), String>>,
    /// By the directory of the outputs, from when rustc would run until [`Self::finish`].
    outcomes: Mutex<HashMap<PathBuf, Outcome>>,
    /// Which libraries were compiled or restored, stored at the end.
    built: Mutex<check_after_build::Libraries>,
    /// Its modification time is when garbage collection was told what this build uses.
    usage_stamp: PathBuf,
    is_usage_recent: bool,
}

impl Drop for ActionCache {
    fn drop(&mut self) {
        let built = std::mem::take(&mut *self.built.lock().unwrap());
        check_after_build::remember(self.storage.layout(), built);
        if !self.storage.has_saved_outputs() {
            // The build failed, so what it compiled isn't known to be used yet.
            let _ = fs::remove_file(&self.usage_stamp);
        } else if !self.is_usage_recent {
            let _ = paths::create_dir_all(self.usage_stamp.parent().unwrap());
            let _ = paths::write(&self.usage_stamp, "");
        }
    }
}

/// A unit whose outputs can be shared.
pub struct CachedUnit {
    cache: Arc<ActionCache>,
    links: bool,
    out_dir: PathBuf,
    pkg_root: PathBuf,
    message_cache: PathBuf,
    /// See [`check_after_build::library_key`].
    library: Option<String>,
}

impl CachedUnit {
    pub fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<CachedUnit> {
        let files = build_runner.files();
        let cache = files.action_cache()?;
        cache.is_eligible(unit).then(|| CachedUnit {
            cache,
            links: unit.requires_upstream_objects(),
            out_dir: files.out_dir(unit),
            pkg_root: unit.pkg.root().to_path_buf(),
            message_cache: files.message_cache_path(unit),
            library: check_after_build::library_key(
                unit,
                &build_runner.bcx.rustc().verbose_version,
            ),
        })
    }

    /// Puts the outputs in place if they are stored. Then the result has to be used instead of
    /// running `rustc`.
    ///
    /// Either way, [`ActionCache::finish`] has to be called afterwards. This may change `rustc`
    /// to use a copy of `OUT_DIR`, see the module documentation.
    pub fn restore(self, rustc: &mut ProcessBuilder) -> CargoResult<Option<Arc<dyn Executor>>> {
        let Some(key) = self.cache.prepare(rustc, self.links) else {
            self.cache.remember_library(self.library, false);
            return Ok(None);
        };
        let action = self.cache.restore(&key, rustc, &self.out_dir)?;
        let (outcome, replay) = match action {
            Some(action) => {
                self.cache.remember_library(self.library, true);
                (
                    Outcome::Restored(action.unit_output),
                    Some(Arc::new(Replay(action.messages)) as Arc<dyn Executor>),
                )
            }
            None => (
                Outcome::Missing {
                    key,
                    pkg_root: self.pkg_root,
                    message_cache: self.message_cache,
                    library: self.library,
                },
                None,
            ),
        };
        let mut outcomes = self.cache.outcomes.lock().unwrap();
        outcomes.insert(self.out_dir, outcome);
        Ok(replay)
    }
}

/// Only prints the diagnostics that rustc printed when it ran.
struct Replay(String);

impl Executor for Replay {
    fn exec(
        &self,
        _cmd: &ProcessBuilder,
        _id: PackageId,
        _target: &Target,
        _mode: CompileMode,
        _on_stdout_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        on_stderr_line: &mut dyn FnMut(&str) -> CargoResult<()>,
        _capture_rusage: bool,
    ) -> (ExecStats, CargoResult<()>) {
        let result = self.0.lines().try_for_each(on_stderr_line);
        (ExecStats::default(), result)
    }
}

impl ActionCache {
    /// Returns `None` if this build's compiler can't be identified reliably.
    pub fn new(bcx: &BuildContext<'_, '_>, storage: Arc<SharedStorage>) -> Option<ActionCache> {
        let gctx = bcx.gctx;
        let rustc = bcx.rustc();
        // A wrapper can do anything, and is often a cache of its own.
        if rustc.wrapper.is_some() || gctx.cli_unstable().section_timings {
            return None;
        }
        // Locally built compilers can change without their version changing.
        if rustc.commit_hash.as_deref().is_none_or(|h| h == "unknown")
            || rustc.version.pre.as_str().starts_with("dev")
        {
            return None;
        }
        let exe = rustc_exe(bcx);
        let meta = fs::metadata(&exe).ok()?;
        let identity = format!(
            "{}\0{}\0{}\0{}",
            exe.display(),
            meta.len(),
            FileTime::from_last_modification_time(&meta),
            rustc.verbose_version,
        );
        let build = (
            &bcx.build_config.requested_kinds,
            bcx.profiles.get_dir_name(),
            bcx.roots
                .iter()
                .map(|unit| (unit.pkg.package_id(), &unit.target, unit.mode))
                .collect::<Vec<_>>(),
        );
        let build_dir = bcx.ws.build_dir().into_path_unlocked();
        let usage_stamp = build_dir.join(".storage-used").join(short_hash(&build));
        Some(ActionCache {
            storage,
            cargo_home: gctx.cargo_home().as_path_unlocked().to_path_buf(),
            ws_root: bcx.ws.root().to_path_buf(),
            build_dir,
            sysroot: host_info(bcx).sysroot.clone(),
            rustc: identity,
            config_env: gctx.env_config().ok()?.keys().cloned().collect(),
            no_reflink: AtomicBool::new(false),
            file_hashes: Default::default(),
            out_dirs: Default::default(),
            libraries: Default::default(),
            outcomes: Default::default(),
            built: Default::default(),
            is_usage_recent: is_recent(&usage_stamp, USAGE_INTERVAL),
            usage_stamp,
        })
    }

    /// Whether `unit` can be shared at all: its sources must be immutable.
    fn is_eligible(&self, unit: &Unit) -> bool {
        let source_id = unit.pkg.package_id().source_id();
        (source_id.is_registry() || source_id.is_git())
            && !unit.is_std
            && !unit.artifact.is_true()
            && !unit.mode.is_any_test()
            // Not vendored or otherwise replaced with something the user can edit.
            && unit.pkg.root().starts_with(&self.cargo_home)
    }

    /// Computes the key of an invocation, or `None` if its outputs can't be shared.
    fn prepare(&self, rustc: &mut ProcessBuilder, links: bool) -> Option<ActionKey> {
        match self.try_prepare(rustc, links) {
            Ok(key) => Some(key),
            Err(e) => {
                debug!("not sharing the output of `{rustc}`: {e:#}");
                None
            }
        }
    }

    fn try_prepare(&self, rustc: &mut ProcessBuilder, links: bool) -> CargoResult<ActionKey> {
        let out_dirs = self.share_out_dirs(rustc)?;

        let mut hasher = KeyHasher::new();
        hasher.str(KEY_VERSION);
        hasher.str(&self.rustc);
        hasher.os_str(rustc.get_program())?;
        hasher.str(if links { "links" } else { "compiles" });
        if let Some(cwd) = rustc.get_cwd() {
            hasher.os_str(cwd.as_os_str())?;
        }
        self.hash_args(&mut hasher, rustc, links)?;

        let mut keyed_env = HashSet::default();
        for (name, value) in rustc.get_envs() {
            if self.is_volatile(name) {
                continue;
            }
            hasher.str(name);
            match value {
                Some(value) => {
                    self.ensure_immutable(value)
                        .with_context(|| format!("environment variable `{name}`"))?;
                    hasher.str("=");
                    hasher.os_str(value)?;
                }
                None => hasher.str("unset"),
            }
            keyed_env.insert(name.clone());
        }
        hasher.str("compiler environment");
        for name in COMPILER_ENV {
            if let Some(value) = rustc.get_env(name) {
                hasher.str(name);
                hasher.os_str(&value)?;
            }
            keyed_env.insert(name.to_string());
        }

        Ok(ActionKey {
            hash: hasher.finish(),
            keyed_env,
            out_dirs,
        })
    }

    fn hash_args(
        &self,
        hasher: &mut KeyHasher,
        rustc: &ProcessBuilder,
        links: bool,
    ) -> CargoResult<()> {
        let mut emits = 0;
        let mut args = rustc.get_args();
        while let Some(arg) = args.next() {
            let arg = utf8(arg)?;
            let mut value =
                || -> CargoResult<&str> { utf8(args.next().context("argument without a value")?) };
            match arg {
                "--out-dir" => {
                    value()?;
                }
                "--extern" => {
                    let value = value()?;
                    hasher.str(arg);
                    match value.split_once('=') {
                        Some((name, path)) => {
                            hasher.str(name);
                            hasher.str(&self.file_hash(Path::new(path))?);
                        }
                        None => hasher.str(value),
                    }
                }
                "-L" => {
                    let value = value()?;
                    if let Some(dir) = value.strip_prefix("dependency=") {
                        let libraries = self.libraries_in(Path::new(dir), links)?;
                        if !libraries.is_empty() {
                            hasher.str("libraries");
                            hasher.str(&libraries);
                        }
                        continue;
                    }
                    let path = value.split_once('=').map_or(value, |(_kind, path)| path);
                    // The library may be copied into the output, so it has to be immutable.
                    if !Path::new(path).starts_with(&self.cargo_home) {
                        bail!("searches for native libraries in `{path}`");
                    }
                    hasher.str(arg);
                    hasher.str(value);
                }
                "--target" => {
                    let value = value()?;
                    if value.ends_with(".json") {
                        bail!("custom target `{value}`");
                    }
                    hasher.str(arg);
                    hasher.str(value);
                }
                // Only affects how diagnostics are wrapped.
                _ if arg.starts_with("--diagnostic-width") => {}
                _ => {
                    if arg.starts_with("--emit") {
                        emits += 1;
                    }
                    if arg.starts_with('@')
                        || arg == "-o"
                        || emits > 1
                        || (arg.starts_with("-L") || arg.starts_with("--extern="))
                        || UNSUPPORTED_FLAGS.iter().any(|flag| arg.contains(flag))
                            && !arg.starts_with("--check-cfg")
                            && !arg.starts_with("cfg(")
                            && !arg.starts_with("feature=")
                    {
                        bail!("unsupported argument `{arg}`");
                    }
                    self.ensure_immutable(OsStr::new(arg))
                        .with_context(|| format!("argument `{arg}`"))?;
                    hasher.str(arg);
                }
            }
        }
        Ok(())
    }

    /// Fails if `value` seems to name something in the workspace or the build directory.
    /// The contents of such paths can change without the path changing.
    fn ensure_immutable(&self, value: &OsStr) -> CargoResult<()> {
        let value = utf8(value)?;
        if value.contains(utf8(self.cargo_home.as_os_str())?) {
            return Ok(());
        }
        for dir in [&self.ws_root, &self.build_dir] {
            if value.contains(utf8(dir.as_os_str())?) {
                bail!("refers to `{}`", dir.display());
            }
        }
        Ok(())
    }

    fn is_volatile(&self, name: &str) -> bool {
        VOLATILE_ENV.contains(&name)
            || name == paths::dylib_path_envvar()
            || self.config_env.contains(name)
    }

    /// Describes the libraries in `dir`, empty if there are none.
    ///
    /// If the unit isn't linked, then only proc macros matter: metadata refers to other metadata
    /// by hash, but not to the code of proc macros which are used through another crate.
    fn libraries_in(&self, dir: &Path, links: bool) -> CargoResult<String> {
        let id = (dir.to_path_buf(), links);
        if let Some(libraries) = self.libraries.lock().unwrap().get(&id) {
            return Ok(libraries.clone());
        }
        let extensions: &[&str] = if links {
            &["rlib", "rmeta", "dll", "so", "dylib"]
        } else {
            &["dll", "so", "dylib"]
        };
        let mut hashes = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let is_library = path
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| extensions.contains(&ext));
            if is_library {
                hashes.push(self.file_hash(&path)?);
            }
        }
        hashes.sort();
        let libraries = hashes.join(",");
        self.libraries.lock().unwrap().insert(id, libraries.clone());
        Ok(libraries)
    }

    fn file_hash(&self, path: &Path) -> CargoResult<String> {
        if let Some(hash) = self.file_hashes.lock().unwrap().get(path) {
            return Ok(hash.clone());
        }
        let hash = hash(path)?.to_hex().to_string();
        self.remember_hash(path.to_path_buf(), &hash);
        Ok(hash)
    }

    fn remember_hash(&self, path: PathBuf, hash: &str) {
        self.file_hashes
            .lock()
            .unwrap()
            .insert(path, hash.to_owned());
    }

    /// Looks up `key` and puts its outputs into `out_dir`, which must be an empty directory.
    fn restore(
        &self,
        key: &ActionKey,
        rustc: &ProcessBuilder,
        out_dir: &Path,
    ) -> CargoResult<Option<Action>> {
        let Some(action) = fork::read_json::<Action>(&self.storage.layout().action(&key.hash))
        else {
            return Ok(None);
        };
        for (name, value) in &action.env {
            if rustc.get_env(name).as_deref() != value.as_deref().map(OsStr::new) {
                debug!("stored outputs were built with a different `{name}`");
                return Ok(None);
            }
        }
        for (path, file) in &action.files {
            if let Err(e) = self.restore_file(file, path, out_dir) {
                debug!("failed to restore `{}`: {e:#}", path.display());
                // Remove those that were.
                super::prepare_out_dir(out_dir, false)?;
                return Ok(None);
            }
        }
        // Dependents need the hashes for their keys. Only now, as rustc writes these files if
        // one of them couldn't be restored.
        for (path, file) in &action.files {
            self.remember_hash(out_dir.join(path), &file.hash);
        }
        Ok(Some(action))
    }

    fn restore_file(&self, file: &StoredFile, path: &Path, out_dir: &Path) -> CargoResult<()> {
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("invalid path");
        }
        let object = self.storage.layout().object(&file.hash);
        let (len, mtime) = stat(&object)?;
        if (len != file.len || mtime != file.mtime) && *hash(&object)?.to_hex() != *file.hash {
            // Someone modified a file that was hardlinked to the object.
            fs::remove_file(&object)?;
            bail!("stored object is corrupt");
        }
        let dst = out_dir.join(path);
        if path.components().count() > 1 {
            paths::create_dir_all(dst.parent().unwrap())?;
        }
        let reflinked = !self.no_reflink.load(Ordering::Relaxed) && {
            let result = reflink_copy::reflink(&object, &dst);
            if let Err(e) = &result {
                // ReFS allows only 8175 clones of a file. Others can still be cloned.
                let is_clone_limit = cfg!(windows) && e.raw_os_error() == Some(347);
                self.no_reflink.store(!is_clone_limit, Ordering::Relaxed);
                // It may have been created already.
                let _ = fs::remove_file(&dst);
            }
            result.is_ok()
        };
        // Hardlinks can fail as well, e.g. NTFS allows only 1023 per file.
        if !reflinked && fs::hard_link(&object, &dst).is_err() {
            fs::copy(&object, &dst)?;
        }
        #[cfg(unix)]
        if file.executable {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&dst)?.permissions();
            if permissions.mode() & 0o111 == 0 {
                permissions.set_mode(permissions.mode() | 0o111);
                fs::set_permissions(&dst, permissions)?;
            }
        }
        Ok(())
    }

    fn remember_library(&self, library: Option<String>, is_shared: bool) {
        if let Some(library) = library {
            self.built.lock().unwrap().insert(library, is_shared);
        }
    }

    /// Whether the last build like this one was not long ago, and told garbage collection what it
    /// uses. As that only deletes what wasn't used for days, it doesn't have to be told each time.
    pub fn is_usage_recent(&self) -> bool {
        self.is_usage_recent
    }

    /// Has to be called when the unit with this `out_dir` is done.
    ///
    /// `deduplicate` puts the outputs into the storage and returns their hash. It is only used if
    /// they didn't come from there. If rustc ran, then this stores what it did.
    pub fn finish(
        &self,
        out_dir: &Path,
        deduplicate: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        let outcome = self.outcomes.lock().unwrap().remove(out_dir);
        if let Some(Outcome::Restored(unit_output)) = outcome {
            return Some(unit_output);
        }
        let unit_output = deduplicate()?;
        if let Some(Outcome::Missing {
            key,
            pkg_root,
            message_cache,
            library,
        }) = outcome
        {
            let result = self.try_store(&key, &unit_output, &pkg_root, out_dir, &message_cache);
            self.remember_library(library, result.is_ok());
            if let Err(e) = result {
                debug!("not storing the output in `{}`: {e:#}", out_dir.display());
            }
        }
        Some(unit_output)
    }

    fn try_store(
        &self,
        key: &ActionKey,
        unit_output: &str,
        pkg_root: &Path,
        out_dir: &Path,
        message_cache: &Path,
    ) -> CargoResult<()> {
        let object = self.storage.layout().object(unit_output);
        let unit_output_entry: UnitOutputEntry = serde_json::from_slice(&fs::read(object)?)?;
        let mut files = BTreeMap::new();
        let mut env = None;
        for (path, hash) in unit_output_entry.objects {
            let local = out_dir.join(&path);
            if path.extension() == Some(OsStr::new("d")) {
                env = Some(self.read_inputs(key, &local, pkg_root)?);
            }
            let (len, mtime) = stat(&self.storage.layout().object(&hash))?;
            let executable = is_executable(&local)?;
            self.remember_hash(local, &hash);
            files.insert(
                path,
                StoredFile {
                    hash,
                    len,
                    mtime,
                    executable,
                },
            );
        }
        let action = Action {
            unit_output: unit_output.to_owned(),
            files,
            env: env.context("rustc didn't report its inputs")?,
            out_dirs: key.out_dirs.clone(),
            messages: match fs::read_to_string(message_cache) {
                Ok(messages) => messages,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.into()),
            },
        };
        let path = self.storage.layout().action(&key.hash);
        paths::create_dir_all(path.parent().unwrap())?;
        paths::write_atomic(path, serde_json::to_vec(&action)?)
    }

    /// Reads rustc's dep-info. Returns the variables that aren't covered by the key, and
    /// fails if a file isn't.
    fn read_inputs(
        &self,
        key: &ActionKey,
        dep_info: &Path,
        pkg_root: &Path,
    ) -> CargoResult<Vec<(String, Option<String>)>> {
        let dep_info = parse_rustc_dep_info(dep_info)?;
        for file in dep_info.files.keys() {
            let file = pkg_root.join(file);
            if ![pkg_root, &self.cargo_home, &self.sysroot]
                .iter()
                .any(|dir| file.starts_with(dir))
            {
                bail!("depends on `{}`", file.display());
            }
        }
        Ok(dep_info
            .env
            .into_iter()
            .filter(|(name, _)| !key.keyed_env.contains(name))
            .collect())
    }

    /// Replaces every `OUT_DIR` in the arguments and environment of `rustc` with its copy.
    ///
    /// Returns the names of the copies.
    fn share_out_dirs(&self, rustc: &mut ProcessBuilder) -> CargoResult<Vec<String>> {
        // Build scripts of dependencies can add paths too, usually to search for libraries.
        let mut local = Vec::new();
        let args = rustc.get_args().collect::<Vec<_>>();
        for pair in args.windows(2).filter(|pair| pair[0] == "-L") {
            let value = utf8(pair[1])?;
            if let Some((kind, path)) = value.split_once('=')
                && kind != "dependency"
            {
                local.extend(self.find_out_dir(Path::new(path)));
            }
        }
        for (name, value) in rustc.get_envs() {
            if (name == "OUT_DIR" || name.ends_with("_OUT_DIR"))
                && let Some(value) = value
            {
                local.extend(self.find_out_dir(Path::new(value)));
            }
        }
        local.sort();
        local.dedup();
        if local.is_empty() {
            return Ok(Vec::new());
        }

        let mut names = Vec::new();
        let mut replacements = Vec::new();
        for dir in local {
            let shared = self
                .shared_out_dir(&dir)
                .with_context(|| format!("can't share `{}`", dir.display()))?;
            names.push(utf8(shared.file_name().unwrap())?.to_owned());
            replacements.push((
                utf8(dir.as_os_str())?.to_owned(),
                utf8(shared.as_os_str())?.to_owned(),
            ));
        }
        let replace = |value: &OsStr| -> Option<OsString> {
            let value = value.to_str()?;
            let mut new = value.to_owned();
            for (from, to) in &replacements {
                new = new.replace(from, to);
            }
            (new != value).then(|| new.into())
        };
        let args = rustc
            .get_args()
            .map(|arg| replace(arg).unwrap_or_else(|| arg.clone()))
            .collect::<Vec<_>>();
        let env = rustc
            .get_envs()
            .iter()
            .filter_map(|(name, value)| Some((name.clone(), replace(value.as_deref()?)?)))
            .collect::<Vec<_>>();
        rustc.args_replace(&args);
        for (name, value) in env {
            rustc.env(&name, value);
        }
        Ok(names)
    }

    /// Finds the `OUT_DIR` in the build directory that contains `path`.
    fn find_out_dir(&self, path: &Path) -> Option<PathBuf> {
        path.ancestors()
            .take_while(|dir| dir.starts_with(&self.build_dir) && *dir != self.build_dir)
            // The last one, as build scripts can create directories with any name.
            .filter(|dir| {
                dir.file_name() == Some(OsStr::new("out")) && dir.with_file_name("run").is_dir()
            })
            .last()
            .map(|dir| dir.to_path_buf())
    }

    fn shared_out_dir(&self, dir: &Path) -> CargoResult<PathBuf> {
        let cell = Arc::clone(
            self.out_dirs
                .lock()
                .unwrap()
                .entry(dir.to_path_buf())
                .or_default(),
        );
        cell.get_or_init(|| {
            copy_out_dir(self.storage.layout(), dir)
                .inspect_err(|e| debug!("failed to share `{}`: {e:#}", dir.display()))
                .ok()
        })
        .clone()
        .context("failed to copy it")
    }
}

/// Copies `dir` to a directory named after its contents, unless that already exists.
fn copy_out_dir(layout: &SharedStorageLayout, dir: &Path) -> CargoResult<PathBuf> {
    let mut hasher = KeyHasher::new();
    let mut entries = Vec::new();
    let mut size = 0;
    for entry in walkdir::WalkDir::new(dir).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        let relative = entry.path().strip_prefix(dir)?.to_path_buf();
        hasher.os_str(relative.as_os_str())?;
        if entry.file_type().is_dir() {
            hasher.str("dir");
        } else if entry.file_type().is_file() {
            size += entry.metadata()?.len();
            if size > MAX_OUT_DIR_BYTES || entries.len() > MAX_OUT_DIR_FILES {
                bail!("too large");
            }
            hasher.str("file");
            hasher.str(&hash(entry.path())?.to_hex());
        } else {
            bail!("contains a link");
        }
        entries.push((relative, entry.file_type().is_dir()));
    }
    let shared = layout.out_dirs.join(hasher.finish());
    // Tells garbage collection that this is in use, so it has to come first.
    paths::create_dir_all(&layout.out_dirs)?;
    let used = last_used_file(&shared);
    if !is_recent(&used, OUT_DIR_GRACE / 24) {
        paths::write(&used, "")?;
    }
    if shared.is_dir() {
        return Ok(shared);
    }

    paths::create_dir_all(&layout.staging)?;
    let staging = tempfile::tempdir_in(&layout.staging)?;
    let staged = staging.path().join("out");
    paths::create_dir_all(&staged)?;
    for (relative, is_dir) in entries {
        let dst = staged.join(&relative);
        if is_dir {
            paths::create_dir_all(&dst)?;
        } else {
            // Not a hardlink: the build script may modify its files when it runs again.
            fs::copy(dir.join(&relative), &dst)?;
            // Cargo rebuilds crates that include a file which is newer than they are. With a
            // fixed time that doesn't happen if the copy is deleted and created again.
            paths::set_file_time_no_err(&dst, FileTime::from_unix_time(1_000_000_000, 0));
        }
    }
    match fs::rename(&staged, &shared) {
        Ok(()) => {}
        // Another process was faster.
        Err(_) if shared.is_dir() => {}
        Err(e) => return Err(e.into()),
    }
    Ok(shared)
}

/// Finds the actions and `OUT_DIR` copies that are of no use without the deleted outputs.
///
/// `is_live` tells whether an object is kept.
pub fn garbage(
    layout: &SharedStorageLayout,
    is_live: impl Fn(&str) -> bool,
) -> CargoResult<Vec<PathBuf>> {
    let mut garbage = Vec::new();
    let mut live_out_dirs = HashSet::default();
    if layout.actions.is_dir() {
        for entry in walkdir::WalkDir::new(&layout.actions).min_depth(2) {
            let entry = entry?;
            match fork::read_json::<Action>(entry.path()) {
                Some(action) if is_live(&action.unit_output) => {
                    live_out_dirs.extend(action.out_dirs)
                }
                _ => garbage.push(entry.into_path()),
            }
        }
    }
    if !garbage.is_empty() {
        garbage.push(check_after_build::path(layout));
    }
    if layout.out_dirs.is_dir() {
        for entry in fs::read_dir(&layout.out_dirs)? {
            let path = entry?.path();
            let is_live = path
                .file_stem()
                .and_then(OsStr::to_str)
                .is_some_and(|name| live_out_dirs.contains(name));
            if !is_live && !is_recent(&last_used_file(&path), OUT_DIR_GRACE) {
                garbage.push(path);
            }
        }
    }
    Ok(garbage)
}

/// The file whose modification time tells when an `OUT_DIR` copy was last used.
fn last_used_file(out_dir: &Path) -> PathBuf {
    out_dir.with_extension("used")
}

fn host_info<'a>(bcx: &'a BuildContext<'_, '_>) -> &'a TargetInfo {
    bcx.target_data.info(CompileKind::Host)
}

/// The compiler itself, even if `bcx.rustc()` is one that rustup provides.
pub(super) fn rustc_exe(bcx: &BuildContext<'_, '_>) -> PathBuf {
    host_info(bcx)
        .sysroot
        .join("bin")
        .join("rustc")
        .with_extension(std::env::consts::EXE_EXTENSION)
}

fn stat(path: &Path) -> CargoResult<(u64, (i64, u32))> {
    let meta = fs::metadata(path)?;
    let mtime = FileTime::from_last_modification_time(&meta);
    Ok((meta.len(), (mtime.unix_seconds(), mtime.nanoseconds())))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> CargoResult<bool> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)?.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> CargoResult<bool> {
    Ok(false)
}

fn utf8(value: &OsStr) -> CargoResult<&str> {
    value.to_str().context("not valid UTF-8")
}

/// Hashes a sequence of strings such that different sequences can't run together.
struct KeyHasher(blake3::Hasher);

impl KeyHasher {
    fn new() -> KeyHasher {
        KeyHasher(blake3::Hasher::new())
    }

    fn str(&mut self, value: &str) {
        self.0.update(&(value.len() as u64).to_le_bytes());
        self.0.update(value.as_bytes());
    }

    fn os_str(&mut self, value: &OsStr) -> CargoResult<()> {
        self.str(utf8(value)?);
        Ok(())
    }

    fn finish(self) -> String {
        self.0.finalize().to_hex().to_string()
    }
}
