use cargo_util::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context as _;
use cargo_util::{ProcessBuilder, ProcessError, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::compiler::apply_env_config;
use crate::util::interning::InternedString;
use crate::util::{CargoResult, GlobalContext, StableHasher};

/// Information on the `rustc` executable
#[derive(Debug)]
pub struct Rustc {
    /// The location of the exe
    pub path: PathBuf,
    /// An optional program that will be passed the path of the rust exe as its first argument, and
    /// rustc args following this.
    pub wrapper: Option<PathBuf>,
    /// An optional wrapper to be used in addition to `rustc.wrapper` for workspace crates
    pub workspace_wrapper: Option<PathBuf>,
    /// Verbose version information (the output of `rustc -vV`)
    pub verbose_version: String,
    /// The rustc version (`1.23.4-beta.2`), this comes from `verbose_version`.
    pub version: semver::Version,
    /// The host tuple (arch-platform-OS), this comes from `verbose_version`.
    pub host: InternedString,
    /// The rustc full commit hash, this comes from `verbose_version`.
    pub commit_hash: Option<String>,
    /// Environment rustup's proxy would have set, when we skipped the proxy
    /// (the fork's `fast-rustc`, see [`crate::util::fast_rustc`]).
    extra_env: Vec<(&'static str, OsString)>,
    cache: Mutex<Cache>,
}

impl Rustc {
    /// Runs the compiler at `path` to learn various pieces of information about
    /// it, with an optional wrapper.
    ///
    /// If successful this function returns a description of the compiler along
    /// with a list of its capabilities.
    #[tracing::instrument(skip(gctx))]
    pub fn new(
        path: PathBuf,
        extra_env: Vec<(&'static str, OsString)>,
        shared_cache_dir: Option<PathBuf>,
        wrapper: Option<PathBuf>,
        workspace_wrapper: Option<PathBuf>,
        rustup_rustc: &Path,
        cache_location: Option<PathBuf>,
        gctx: &GlobalContext,
    ) -> CargoResult<Rustc> {
        let mut cache = Cache::load(
            wrapper.as_deref(),
            workspace_wrapper.as_deref(),
            &path,
            rustup_rustc,
            cache_location,
            shared_cache_dir,
            extra_env.iter().map(|(k, _)| *k).collect(),
            gctx,
        );

        let mut cmd = ProcessBuilder::new(&path)
            .wrapped(workspace_wrapper.as_ref())
            .wrapped(wrapper.as_deref());
        for (k, v) in &extra_env {
            cmd.env(k, v);
        }
        apply_env_config(gctx, &mut cmd)?;
        cmd.env(crate::CARGO_ENV, gctx.cargo_exe()?);
        cmd.arg("-vV");
        let verbose_version = cache.cached_output(&cmd, 0)?.0;

        let extract = |field: &str| -> CargoResult<&str> {
            verbose_version
                .lines()
                .find_map(|l| l.strip_prefix(field))
                .ok_or_else(|| {
                    anyhow::format_err!(
                        "`rustc -vV` didn't have a line for `{}`, got:\n{}",
                        field.trim(),
                        verbose_version
                    )
                })
        };

        let host = extract("host: ")?.into();
        let version = semver::Version::parse(extract("release: ")?).with_context(|| {
            format!(
                "rustc version does not appear to be a valid semver version, from:\n{}",
                verbose_version
            )
        })?;
        let commit_hash = extract("commit-hash: ").ok().map(|hash| {
            // Possible commit-hash values from rustc are SHA hex string and "unknown". See:
            // * https://github.com/rust-lang/rust/blob/531cb83fc/src/bootstrap/src/utils/channel.rs#L73
            // * https://github.com/rust-lang/rust/blob/531cb83fc/compiler/rustc_driver_impl/src/lib.rs#L911-L913
            #[cfg(debug_assertions)]
            if hash != "unknown" {
                debug_assert!(
                    hash.chars().all(|ch| ch.is_ascii_hexdigit()),
                    "commit hash must be a hex string, got: {hash:?}"
                );
                debug_assert!(
                    hash.len() == 40 || hash.len() == 64,
                    "hex string must be generated from sha1 or sha256 (i.e., it must be 40 or 64 characters long)\ngot: {hash:?}"
                );
            }
            hash.to_string()
        });

        Ok(Rustc {
            path,
            wrapper,
            workspace_wrapper,
            verbose_version,
            version,
            host,
            commit_hash,
            extra_env,
            cache: Mutex::new(cache),
        })
    }

    /// Gets a process builder set up to use the found rustc version, with a wrapper if `Some`.
    pub fn process(&self) -> ProcessBuilder {
        let mut cmd = ProcessBuilder::new(self.path.as_path()).wrapped(self.wrapper.as_ref());
        cmd.retry_with_argfile(true);
        self.apply_extra_env(&mut cmd);
        cmd
    }

    /// Sets the environment rustup's proxy would have set (see `fast-rustc`).
    pub fn apply_extra_env(&self, cmd: &mut ProcessBuilder) {
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
    }

    /// Gets a process builder set up to use the found rustc version, with a wrapper if `Some`.
    pub fn workspace_process(&self) -> ProcessBuilder {
        let mut cmd = ProcessBuilder::new(self.path.as_path())
            .wrapped(self.workspace_wrapper.as_ref())
            .wrapped(self.wrapper.as_ref());
        cmd.retry_with_argfile(true);
        self.apply_extra_env(&mut cmd);
        cmd
    }

    pub fn process_no_wrapper(&self) -> ProcessBuilder {
        let mut cmd = ProcessBuilder::new(&self.path);
        cmd.retry_with_argfile(true);
        self.apply_extra_env(&mut cmd);
        cmd
    }

    /// Gets the output for the given command.
    ///
    /// This will return the cached value if available, otherwise it will run
    /// the command and cache the output.
    ///
    /// `extra_fingerprint` is extra data to include in the cache fingerprint.
    /// Use this if there is other information about the environment that may
    /// affect the output that is not part of `cmd`.
    ///
    /// Returns a tuple of strings `(stdout, stderr)`.
    pub fn cached_output(
        &self,
        cmd: &ProcessBuilder,
        extra_fingerprint: u64,
    ) -> CargoResult<(String, String)> {
        self.cache
            .lock()
            .unwrap()
            .cached_output(cmd, extra_fingerprint)
    }
}

/// It is a well known fact that `rustc` is not the fastest compiler in the
/// world.  What is less known is that even `rustc --version --verbose` takes
/// about a hundred milliseconds! Because we need compiler version info even
/// for no-op builds, we cache it here, based on compiler's mtime and rustup's
/// current toolchain.
///
/// <https://github.com/rust-lang/cargo/issues/5315>
/// <https://github.com/rust-lang/rust/issues/49761>
#[derive(Debug)]
struct Cache {
    cache_location: Option<PathBuf>,
    dirty: bool,
    data: CacheData,
    shared: Option<SharedCache>,
}

/// The fork's `fast-rustc` cache shared by every workspace of this user
/// (`$CARGO_HOME/.fork/rustc-info/<fingerprint>.json`).
///
/// It holds the same kind of data as the per-target-dir cache, for the same
/// rustc fingerprint, so a new worktree or target dir doesn't re-probe rustc.
/// Entries are keyed by the command line plus the environment variables that
/// can change what rustc prints (`SHARED_ENV`).
#[derive(Debug)]
struct SharedCache {
    location: PathBuf,
    rustc_fingerprint: u64,
    /// Hash of the relevant environment, mixed into every cache key.
    salt: u64,
    /// Variables that are set on every command from the toolchain itself
    /// (so they are implied by the rustc fingerprint) and must not affect keys.
    ignored_env: Vec<&'static str>,
    /// Outputs computed by this process, to be added to the file on exit.
    new: HashMap<u64, Output>,
}

/// Environment variables, besides those set on the command, that can change
/// what `rustc --print ...` outputs.
const SHARED_ENV: &[&str] = &[
    "RUSTC_BOOTSTRAP",
    "RUSTUP_TOOLCHAIN",
    "RUSTUP_HOME",
    "RUST_TARGET_PATH",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
];

impl SharedCache {
    fn load(
        dir: PathBuf,
        rustc_fingerprint: u64,
        ignored_env: Vec<&'static str>,
        gctx: &GlobalContext,
    ) -> (SharedCache, CacheData) {
        let mut hasher = StableHasher::new();
        for var in SHARED_ENV {
            var.hash(&mut hasher);
            gctx.get_env_os(var).hash(&mut hasher);
        }
        let shared = SharedCache {
            location: dir.join(format!("{rustc_fingerprint:016x}.json")),
            rustc_fingerprint,
            salt: Hasher::finish(&hasher),
            ignored_env,
            new: HashMap::default(),
        };
        let data = shared.read();
        (shared, data)
    }

    fn read(&self) -> CacheData {
        let data = paths::read(&self.location)
            .ok()
            .and_then(|json| serde_json::from_str::<CacheData>(&json).ok())
            .filter(|data| data.rustc_fingerprint == self.rustc_fingerprint);
        data.unwrap_or_else(|| CacheData {
            rustc_fingerprint: self.rustc_fingerprint,
            ..CacheData::default()
        })
    }

    /// Commands whose output may depend on files we don't see (a target spec
    /// `.json` or an `@argfile`) aren't shared across workspaces.
    fn shareable(cmd: &ProcessBuilder) -> bool {
        cmd.get_args().all(|arg| {
            let arg = arg.to_string_lossy();
            !arg.contains(".json") && !arg.starts_with('@')
        })
    }

    /// Adds what this process learned to the file, merging with other cargos.
    fn save(&mut self) {
        if self.new.is_empty() {
            return;
        }
        let mut data = self.read();
        data.outputs.extend(self.new.drain());
        let result = (|| -> CargoResult<()> {
            let dir = self.location.parent().unwrap();
            paths::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            std::io::Write::write_all(&mut tmp, serde_json::to_string(&data)?.as_bytes())?;
            tmp.persist(&self.location)?;
            Ok(())
        })();
        match result {
            Ok(()) => info!("updated shared rustc info cache"),
            Err(e) => warn!("failed to update shared rustc info cache: {}", e),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Default)]
struct CacheData {
    rustc_fingerprint: u64,
    outputs: HashMap<u64, Output>,
    successes: HashMap<u64, bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Output {
    success: bool,
    status: String,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Cache {
    fn load(
        wrapper: Option<&Path>,
        workspace_wrapper: Option<&Path>,
        rustc: &Path,
        rustup_rustc: &Path,
        cache_location: Option<PathBuf>,
        shared_dir: Option<PathBuf>,
        ignored_env: Vec<&'static str>,
        gctx: &GlobalContext,
    ) -> Cache {
        let fingerprint = rustc_fingerprint(wrapper, workspace_wrapper, rustc, rustup_rustc, gctx);
        match fingerprint {
            Ok(rustc_fingerprint) => {
                let (shared, shared_data) = match shared_dir {
                    Some(dir) => {
                        let (s, d) = SharedCache::load(dir, rustc_fingerprint, ignored_env, gctx);
                        (Some(s), Some(d))
                    }
                    None => (None, None),
                };
                let empty = || CacheData {
                    rustc_fingerprint,
                    outputs: HashMap::default(),
                    successes: HashMap::default(),
                };
                let (mut data, dirty) = match &cache_location {
                    Some(cache_location) => match read(cache_location) {
                        Ok(data) if data.rustc_fingerprint == rustc_fingerprint => {
                            debug!("reusing existing rustc info cache");
                            (data, false)
                        }
                        Ok(_) => {
                            debug!("different compiler, creating new rustc info cache");
                            (empty(), true)
                        }
                        Err(e) => {
                            debug!("failed to read rustc info cache: {}", e);
                            (empty(), true)
                        }
                    },
                    None => {
                        debug!("rustc info cache disabled");
                        (empty(), false)
                    }
                };
                // Seed this cache with what other workspaces have learned.
                let mut dirty = dirty;
                if let Some(shared_data) = shared_data {
                    if !shared_data.outputs.is_empty() {
                        debug!("seeding rustc info cache from the shared cache");
                    }
                    for (k, v) in shared_data.outputs {
                        if let std::collections::hash_map::Entry::Vacant(e) = data.outputs.entry(k)
                        {
                            e.insert(v);
                            dirty |= cache_location.is_some();
                        }
                    }
                }
                return Cache {
                    cache_location,
                    dirty,
                    data,
                    shared,
                };

                fn read(path: &Path) -> CargoResult<CacheData> {
                    let json = paths::read(path)?;
                    Ok(serde_json::from_str(&json)?)
                }
            }
            Err(e) => {
                warn!("failed to calculate rustc fingerprint: {}", e);
                debug!("rustc info cache disabled");
                Cache {
                    cache_location: None,
                    dirty: false,
                    data: CacheData::default(),
                    shared: None,
                }
            }
        }
    }

    fn cached_output(
        &mut self,
        cmd: &ProcessBuilder,
        extra_fingerprint: u64,
    ) -> CargoResult<(String, String)> {
        let key = match &self.shared {
            Some(shared) => {
                process_fingerprint(cmd, extra_fingerprint, shared.salt, &shared.ignored_env)
            }
            None => process_fingerprint(cmd, extra_fingerprint, 0, &[]),
        };
        if let std::collections::hash_map::Entry::Vacant(e) = self.data.outputs.entry(key) {
            debug!("rustc info cache miss");
            debug!("running {}", cmd);
            let output = cmd.output()?;
            let stdout = String::from_utf8(output.stdout)
                .map_err(|e| anyhow::anyhow!("{}: {:?}", e, e.as_bytes()))
                .with_context(|| format!("`{}` didn't return utf8 output", cmd))?;
            let stderr = String::from_utf8(output.stderr)
                .map_err(|e| anyhow::anyhow!("{}: {:?}", e, e.as_bytes()))
                .with_context(|| format!("`{}` didn't return utf8 output", cmd))?;
            e.insert(Output {
                success: output.status.success(),
                status: if output.status.success() {
                    String::new()
                } else {
                    cargo_util::exit_status_to_string(output.status)
                },
                code: output.status.code(),
                stdout,
                stderr,
            });
            self.dirty = true;
            if let Some(shared) = &mut self.shared {
                if SharedCache::shareable(cmd) {
                    shared.new.insert(key, self.data.outputs[&key].clone());
                }
            }
        } else {
            debug!("rustc info cache hit");
        }
        let output = &self.data.outputs[&key];
        if output.success {
            Ok((output.stdout.clone(), output.stderr.clone()))
        } else {
            Err(ProcessError::new_raw(
                &format!("process didn't exit successfully: {}", cmd),
                output.code,
                &output.status,
                Some(output.stdout.as_ref()),
                Some(output.stderr.as_ref()),
            )
            .into())
        }
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        if let Some(shared) = &mut self.shared {
            shared.save();
        }
        if !self.dirty {
            return;
        }
        if let Some(ref path) = self.cache_location {
            let json = serde_json::to_string(&self.data).unwrap();
            match paths::write(path, json.as_bytes()) {
                Ok(()) => info!("updated rustc info cache"),
                Err(e) => warn!("failed to update rustc info cache: {}", e),
            }
        }
    }
}

fn rustc_fingerprint(
    wrapper: Option<&Path>,
    workspace_wrapper: Option<&Path>,
    rustc: &Path,
    rustup_rustc: &Path,
    gctx: &GlobalContext,
) -> CargoResult<u64> {
    let mut hasher = StableHasher::new();

    let hash_exe = |hasher: &mut _, path| -> CargoResult<()> {
        let path = paths::resolve_executable(path)?;
        path.hash(hasher);

        let meta = paths::metadata(&path)?;
        meta.len().hash(hasher);

        // Often created and modified are the same, but not all filesystems support the former,
        // and distro reproducible builds may clamp the latter, so we try to use both.
        FileTime::from_creation_time(&meta).hash(hasher);
        FileTime::from_last_modification_time(&meta).hash(hasher);
        Ok(())
    };

    hash_exe(&mut hasher, rustc)?;
    if let Some(wrapper) = wrapper {
        hash_exe(&mut hasher, wrapper)?;
    }
    if let Some(workspace_wrapper) = workspace_wrapper {
        hash_exe(&mut hasher, workspace_wrapper)?;
    }

    // Rustup can change the effective compiler without touching
    // the `rustc` binary, so we try to account for this here.
    // If we see rustup's env vars, we mix them into the fingerprint,
    // but we also mix in the mtime of the actual compiler (and not
    // the rustup shim at `~/.cargo/bin/rustup`), because `RUSTUP_TOOLCHAIN`
    // could be just `stable-x86_64-unknown-linux-gnu`, i.e, it could
    // not mention the version of Rust at all, which changes after
    // `rustup update`.
    //
    // If we don't see rustup env vars, but it looks like the compiler
    // is managed by rustup, we conservatively bail out.
    let maybe_rustup = rustup_rustc == rustc;
    match (
        maybe_rustup,
        gctx.get_env("RUSTUP_HOME"),
        gctx.get_env("RUSTUP_TOOLCHAIN"),
    ) {
        (_, Ok(rustup_home), Ok(rustup_toolchain)) => {
            debug!("adding rustup info to rustc fingerprint");
            rustup_toolchain.hash(&mut hasher);
            rustup_home.hash(&mut hasher);
            let real_rustc = Path::new(&rustup_home)
                .join("toolchains")
                .join(rustup_toolchain)
                .join("bin")
                .join("rustc")
                .with_extension(env::consts::EXE_EXTENSION);
            paths::mtime(&real_rustc)?.hash(&mut hasher);
        }
        (true, _, _) => anyhow::bail!("probably rustup rustc, but without rustup's env vars"),
        _ => (),
    }

    Ok(Hasher::finish(&hasher))
}

fn process_fingerprint(
    cmd: &ProcessBuilder,
    extra_fingerprint: u64,
    salt: u64,
    ignored_env: &[&'static str],
) -> u64 {
    let mut hasher = StableHasher::new();
    extra_fingerprint.hash(&mut hasher);
    if salt != 0 {
        salt.hash(&mut hasher);
    }
    cmd.get_args().for_each(|arg| arg.hash(&mut hasher));
    let mut env = cmd
        .get_envs()
        .iter()
        .filter(|(k, _)| !ignored_env.contains(&k.as_str()))
        .collect::<Vec<_>>();
    env.sort_unstable();
    env.hash(&mut hasher);
    Hasher::finish(&hasher)
}
