//! What runs when cargo is started under a compiler's name.
//!
//! The shim finds the real compiler (the next one with its name on `PATH`,
//! skipping shim directories), decides whether the invocation is cacheable,
//! and then either replays a cached result or runs the compiler and stores
//! what it produced. Every failure of the cache itself falls back to running
//! the compiler, so the build sees exactly what it would have seen without
//! the cache, apart from timing.
//!
//! The shim runs before (and instead of) cargo proper, with no
//! `GlobalContext`, so it reads the environment and prints its few messages
//! directly.
#![allow(clippy::disallowed_methods, clippy::print_stderr)]

use cargo_util::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};

use filetime::FileTime;

use super::args::{self, Family, Invocation, Parsed};
use super::bases::{self, Bases};
use super::scan;
use super::search::{self, SearchPath};
use super::store::{Cache, Entry};
use super::{ENV_BASES, ENV_DIR, ENV_LOG, SHIM_MARKER};

/// Environment variables that change what the compiler reads or writes, or
/// its messages. Their values are part of the key.
const KEY_ENV: &[&str] = &[
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "OBJCPLUS_INCLUDE_PATH",
    "GCC_EXEC_PREFIX",
    "COMPILER_PATH",
    "SOURCE_DATE_EPOCH",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "TVOS_DEPLOYMENT_TARGET",
    "WATCHOS_DEPLOYMENT_TARGET",
    "XROS_DEPLOYMENT_TARGET",
    "SDKROOT",
    "DEVELOPER_DIR",
    "INCLUDE",
    "EXTERNAL_INCLUDE",
    "VSLANG",
];

/// Environment variables that make the compiler write extra files or take
/// extra options; their invocations aren't cached.
const PASS_ENV: &[&str] = &[
    "DEPENDENCIES_OUTPUT",
    "SUNPRO_DEPENDENCIES",
    "CCC_OVERRIDE_OPTIONS",
    "CL",
    "_CL_",
];

/// Compiler caches and distributors that the shim never wraps.
pub const KNOWN_WRAPPERS: &[&str] = &[
    "ccache",
    "sccache",
    "distcc",
    "icecc",
    "buildcache",
    "cachepot",
    "kache",
];

/// The pin role for an object that contains its own path.
const OUTPUT_PIN: &str = "@output";

/// Placeholder for the object path at the start of a dependency file.
const OUT_MARK: &str = "\u{3}out\u{3}";

/// Runs the shim for the compiler `name` and returns the exit code.
pub fn run(name: &str) -> i32 {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let Some(real) = resolve_real(name) else {
        eprintln!("error: `{name}` was not found on PATH (cargo's compiler cache shim)");
        return 127;
    };
    let Some(ctx) = Ctx::from_env() else {
        return pass(&real, &args);
    };
    if is_known_wrapper(&real) {
        ctx.log("pass", "compiler is a cache wrapper", "");
        return pass(&real, &args);
    }
    let family = args::family_for(name).unwrap_or(Family::Gnu);
    let inv = match args::parse(family, &args) {
        Parsed::Cacheable(inv) => inv,
        Parsed::PassThrough(why) => {
            ctx.log("pass", why, "");
            return pass(&real, &args);
        }
    };
    if io::stderr().is_terminal() {
        ctx.log("pass", "terminal output", &inv.source);
        return pass(&real, &args);
    }
    if let Some(var) = PASS_ENV.iter().find(|v| std::env::var_os(v).is_some()) {
        ctx.log("pass", var, &inv.source);
        return pass(&real, &args);
    }
    match prepare(&ctx, &real, &inv) {
        Ok(job) => job.run(&ctx, &real, &inv),
        Err(why) => {
            ctx.log("pass", why, &inv.source);
            pass(&real, &args)
        }
    }
}

/// What the shim learns from the environment Cargo gave the build script.
struct Ctx {
    cache: Cache,
    bases: Bases,
    log: Option<PathBuf>,
}

impl Ctx {
    fn from_env() -> Option<Ctx> {
        let dir = std::env::var_os(ENV_DIR).filter(|d| !d.is_empty())?;
        let bases = std::env::var(ENV_BASES).unwrap_or_default();
        Some(Ctx {
            cache: Cache::new(PathBuf::from(dir)),
            bases: Bases::decode(&bases),
            log: std::env::var_os(ENV_LOG)
                .filter(|l| !l.is_empty())
                .map(PathBuf::from),
        })
    }

    /// Appends `outcome<TAB>detail<TAB>source` to the log, if one was asked for.
    fn log(&self, outcome: &str, detail: &str, source: &str) {
        let Some(path) = &self.log else { return };
        let line = format!("{outcome}\t{detail}\t{source}\n");
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(line.as_bytes()));
    }
}

/// The real compiler: the first file named `name` on `PATH` that isn't in a
/// shim directory and isn't this executable.
fn resolve_real(name: &str) -> Option<PathBuf> {
    let me = std::env::current_exe()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if !candidate.is_file() || dir.join(SHIM_MARKER).exists() {
            continue;
        }
        if me.is_some() && fs::canonicalize(&candidate).ok() == me {
            continue;
        }
        return Some(candidate);
    }
    None
}

fn is_known_wrapper(real: &Path) -> bool {
    let resolved = fs::canonicalize(real).unwrap_or_else(|_| real.to_path_buf());
    resolved
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| KNOWN_WRAPPERS.contains(&s.to_ascii_lowercase().as_str()))
}

/// `PATH` without shim directories, so that nothing the compiler runs finds a shim.
fn path_without_shims() -> Option<OsString> {
    let path = std::env::var_os("PATH")?;
    let kept: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|d| d.as_os_str().is_empty() || !d.join(SHIM_MARKER).exists())
        .collect();
    std::env::join_paths(kept).ok()
}

/// The environment of every process the shim starts: as the build script
/// had it, minus the shim.
fn child_env(cmd: &mut Command) {
    if let Some(path) = path_without_shims() {
        cmd.env("PATH", path);
    }
    cmd.env_remove(ENV_DIR).env_remove(ENV_BASES);
}

/// Runs the real compiler unchanged.
fn pass(real: &Path, args: &[OsString]) -> i32 {
    let mut cmd = Command::new(real);
    cmd.args(args);
    child_env(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!("error: could not run `{}`: {err}", real.display());
        127
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => exit_code(status),
        Err(err) => {
            eprintln!("error: could not run `{}`: {err}", real.display());
            127
        }
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// A file's content hash, and what the cache must know about its text.
#[derive(Clone)]
struct FileInfo {
    hash: String,
    /// Uses `__DATE__`, `__TIME__` or `__TIMESTAMP__`.
    time_macro: bool,
    /// Has an assembler directive that reads another file.
    asm_include: bool,
}

#[derive(Default)]
struct Hasher {
    memo: HashMap<PathBuf, Option<FileInfo>>,
}

impl Hasher {
    fn info(&mut self, path: &Path) -> Option<FileInfo> {
        self.memo
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let data = fs::read(path).ok()?;
                let has = |needle: &[u8]| memchr::memmem::find(&data, needle).is_some();
                Some(FileInfo {
                    hash: blake3::hash(&data).to_hex().to_string(),
                    time_macro: has(b"__DATE__") || has(b"__TIME__"),
                    asm_include: has(b".incbin") || has(b".include"),
                })
            })
            .clone()
    }
}

/// A cacheable invocation, ready to look up.
struct Job {
    /// When the shim started on this job, for the log.
    started: Instant,
    key: String,
    compiler: String,
    env: Vec<(String, String)>,
    cwd: PathBuf,
    /// [`effective_pwd`].
    pwd: Option<String>,
    msvc: bool,
    hasher: Hasher,
}

fn prepare(ctx: &Ctx, real: &Path, inv: &Invocation) -> Result<Job, &'static str> {
    let started = Instant::now();
    let cwd = std::env::current_dir().map_err(|_| "no working directory")?;
    let env: Vec<(String, String)> = KEY_ENV
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    let (compiler, probe) = ctx
        .cache
        .compiler_identity(real, inv.family, &env)
        .ok_or("compiler probe failed")?;
    let msvc = inv.family == Family::Msvc;
    if msvc && probe.msvc_version.map_or(true, |v| v < (19, 27)) {
        return Err("cl.exe older than 19.27 (no /sourceDependencies)");
    }
    let mut hasher = Hasher::default();
    let source = hasher
        .info(&cwd.join(&inv.source))
        .ok_or("source file unreadable")?;

    let mut h = blake3::Hasher::new();
    let mut field = |bytes: &[u8]| {
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes);
    };
    field(b"cargo-objcache-v2");
    field(compiler.as_bytes());
    for (i, arg) in inv.args.iter().enumerate() {
        if Some(i) == inv.output_arg {
            // gcc and clang don't record the object's own path; if an object
            // does (MSVC's `S_OBJNAME`), its entry is pinned to the path.
            let attached = arg.len() > 3 && (arg.starts_with("-o") || arg.get(1..3) == Some("Fo"));
            field(if attached { b"-o<output>" } else { b"<output>" });
        } else if Some(i) == inv.depfile_arg {
            // Where the dependency file goes doesn't change what's in it.
            field(if arg.starts_with("-MF") && arg != "-MF" {
                b"-MF<depfile>"
            } else {
                b"<depfile>"
            });
        } else {
            field(ctx.bases.normalize(arg).as_bytes());
        }
    }
    field(b"cwd");
    field(ctx.bases.normalize(&cwd.to_string_lossy()).as_bytes());
    // gcc and clang record `$PWD` instead of the physical directory when it
    // names the working directory through a symlink.
    let pwd = effective_pwd(&cwd);
    field(pwd.as_deref().unwrap_or("").as_bytes());
    for (k, v) in &env {
        field(k.as_bytes());
        field(v.as_bytes());
    }
    field(source.hash.as_bytes());
    Ok(Job {
        started,
        key: h.finalize().to_hex().to_string(),
        compiler,
        env,
        cwd,
        pwd,
        msvc,
        hasher,
    })
}

/// `$PWD`, if it is another spelling of `cwd` (through a symlink).
fn effective_pwd(cwd: &Path) -> Option<String> {
    let pwd = std::env::var("PWD").ok()?;
    if Path::new(&pwd) == cwd {
        return None;
    }
    (fs::canonicalize(&pwd).ok()? == fs::canonicalize(cwd).ok()?).then_some(pwd)
}

impl Job {
    fn run(mut self, ctx: &Ctx, real: &Path, inv: &Invocation) -> i32 {
        if let Some((code, probes, probe_time)) = self.replay(ctx, inv) {
            let detail = format!(
                "probes={probes} probe_us={} hit_us={}",
                probe_time.as_micros(),
                self.started.elapsed().as_micros()
            );
            ctx.log("hit", &detail, &inv.source);
            return code;
        }
        self.compile(ctx, real, inv)
    }

    /// Replays a cached result, if one matches, with the number of
    /// negative probes it took and their time. `None` means compile.
    fn replay(&mut self, ctx: &Ctx, inv: &Invocation) -> Option<(i32, usize, Duration)> {
        let mut probes = 0;
        let mut probe_time = Duration::ZERO;
        for entry in ctx.cache.entries(&self.key) {
            if !self.pins_match(ctx, inv, &entry) || !self.deps_match(ctx, &entry) {
                continue;
            }
            probes += entry.absent.len();
            let t = Instant::now();
            let absent = self.still_absent(ctx, &entry);
            probe_time += t.elapsed();
            if !absent {
                continue;
            }
            let stdout = ctx.bases.expand(&entry.stdout)?;
            let stderr = ctx.bases.expand(&entry.stderr)?;
            let depfile = match (&inv.depfile, &entry.depfile) {
                (Some(_), Some(text)) => {
                    Some(ctx.bases.expand_with(text, bases::make_escape)?.replacen(
                        OUT_MARK,
                        &bases::make_escape(&inv.output),
                        1,
                    ))
                }
                (None, _) => None,
                (Some(_), None) => continue,
            };
            let output = self.cwd.join(&inv.output);
            if restore(&ctx.cache.blob_path(&entry.obj), &output).is_err() {
                return None;
            }
            if let (Some(path), Some(text)) = (&inv.depfile, depfile) {
                if fs::write(self.cwd.join(path), text).is_err() {
                    let _ = fs::remove_file(&output);
                    return None;
                }
            }
            let _ = io::stdout().write_all(stdout.as_bytes());
            let _ = io::stderr().write_all(stderr.as_bytes());
            ctx.cache.touch(&self.key, &entry);
            return Some((0, probes, probe_time));
        }
        None
    }

    /// The normalized absolute path of the object, for [`OUTPUT_PIN`].
    fn output_pin(&self, ctx: &Ctx, inv: &Invocation) -> String {
        ctx.bases
            .normalize(&self.cwd.join(&inv.output).to_string_lossy())
    }

    fn pins_match(&self, ctx: &Ctx, inv: &Invocation, entry: &Entry) -> bool {
        entry.pins.iter().all(|(role, value)| {
            if role == OUTPUT_PIN {
                *value == self.output_pin(ctx, inv)
            } else {
                ctx.bases.get(role).is_some_and(|b| &b.given == value)
            }
        })
    }

    fn deps_match(&mut self, ctx: &Ctx, entry: &Entry) -> bool {
        entry.deps.iter().all(|(path, hash)| {
            let Some(path) = ctx.bases.expand(path) else {
                return false;
            };
            self.hasher
                .info(&self.cwd.join(path))
                .is_some_and(|i| &i.hash == hash)
        })
    }

    /// Whether no file has appeared that would shadow one of the entry's headers.
    fn still_absent(&self, ctx: &Ctx, entry: &Entry) -> bool {
        let mut paths = Vec::with_capacity(entry.absent.len());
        for p in &entry.absent {
            let Some(p) = ctx.bases.expand(p) else {
                return false;
            };
            paths.push(self.cwd.join(p));
        }
        search::all_absent(paths.iter().map(|p| p.as_path()))
    }

    /// Runs the compiler (asking it for the files it reads) and stores the result.
    fn compile(mut self, ctx: &Ctx, real: &Path, inv: &Invocation) -> i32 {
        let output_path = self.cwd.join(&inv.output);
        let ours = output_path.with_file_name(format!(
            ".{}.objcache-{}.d",
            output_path
                .file_name()
                .map_or_else(|| "out".into(), |n| n.to_string_lossy()),
            std::process::id()
        ));
        let mut cmd = Command::new(real);
        cmd.args(&inv.args);
        let deps_file = match (&inv.depfile, self.msvc) {
            (Some(user), _) => self.cwd.join(user),
            (None, false) => {
                cmd.arg("-MD").arg("-MF").arg(&ours);
                ours.clone()
            }
            (None, true) => {
                cmd.arg("/sourceDependencies").arg(&ours);
                ours.clone()
            }
        };
        child_env(&mut cmd);
        let start = SystemTime::now();
        let result = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        let out = match result {
            Ok(out) => out,
            Err(err) => {
                eprintln!("error: could not run `{}`: {err}", real.display());
                return 127;
            }
        };
        let _ = io::stdout().write_all(&out.stdout);
        let _ = io::stderr().write_all(&out.stderr);
        let code = exit_code(out.status);
        if code == 0 {
            match self.store(ctx, real, inv, &deps_file, start, &out.stdout, &out.stderr) {
                Ok(()) => ctx.log("miss", "stored", &inv.source),
                Err(why) => ctx.log("miss", &format!("not stored: {why}"), &inv.source),
            }
        } else {
            ctx.log("miss", "compiler failed", &inv.source);
        }
        let _ = fs::remove_file(&ours);
        code
    }

    fn store(
        &mut self,
        ctx: &Ctx,
        real: &Path,
        inv: &Invocation,
        deps_file: &Path,
        start: SystemTime,
        stdout: &[u8],
        stderr: &[u8],
    ) -> Result<(), String> {
        let text = fs::read_to_string(deps_file).map_err(|_| "no dependency file")?;
        let listed = if self.msvc {
            parse_source_dependencies(&text).ok_or("unreadable /sourceDependencies output")?
        } else {
            parse_make_deps(&text)
        };
        if listed.is_empty() {
            return Err("empty dependency list".into());
        }
        let date_epoch = std::env::var_os("SOURCE_DATE_EPOCH").is_some();
        let mut deps = Vec::with_capacity(listed.len() + 1);
        for dep in std::iter::once(inv.source.clone()).chain(listed.iter().cloned()) {
            let abs = self.cwd.join(&dep);
            let modified = fs::metadata(&abs)
                .and_then(|m| m.modified())
                .map_err(|_| format!("dependency {dep} unreadable"))?;
            if modified >= start {
                return Err(format!("{dep} changed during the compile"));
            }
            let info = self
                .hasher
                .info(&abs)
                .ok_or_else(|| format!("dependency {dep} unreadable"))?;
            if info.time_macro && !date_epoch {
                return Err(format!("{dep} uses __DATE__ or __TIME__"));
            }
            if inv.assembly && info.asm_include {
                return Err(format!("{dep} has .incbin or .include"));
            }
            let entry = (ctx.bases.normalize(&dep), info.hash);
            if !deps.contains(&entry) {
                deps.push(entry);
            }
        }

        let search = SearchPath::new(&ctx.cache, real, &self.compiler, inv, &self.cwd, &self.env)?;
        let read = |p: &Path| fs::read(p).map_err(|_| format!("{} unreadable", p.display()));
        let absent = search::negatives(&search, &self.cwd, &inv.source, &listed, start, read)?
            .iter()
            .map(|p| ctx.bases.normalize(&p.to_string_lossy()))
            .collect();

        let output = self.cwd.join(&inv.output);
        let obj = fs::read(&output).map_err(|_| "object unreadable")?;
        let obj_hash = blake3::hash(&obj).to_hex().to_string();
        let scanned = scan::scan(&obj);
        let mut pins = Vec::new();
        for base in ctx.bases.iter() {
            let named = Bases::spellings(base)
                .iter()
                .any(|s| scan::contains(&scanned, s.as_bytes(), bases::IGNORE_CASE));
            if named {
                pins.push((base.role.clone(), base.given.clone()));
            }
        }
        let mut output_spellings = vec![output.to_string_lossy().into_owned(), inv.output.clone()];
        if let Ok(canon) = fs::canonicalize(&output) {
            output_spellings.push(canon.to_string_lossy().into_owned());
        }
        if cfg!(windows) {
            let alt: Vec<String> = output_spellings
                .iter()
                .flat_map(|s| [s.replace('\\', "/"), s.replace('/', "\\")])
                .collect();
            output_spellings.extend(alt);
        }
        let names_output = output_spellings
            .iter()
            .any(|s| scan::contains(&scanned, s.as_bytes(), bases::IGNORE_CASE));
        if names_output {
            pins.push((OUTPUT_PIN.to_string(), self.output_pin(ctx, inv)));
        }
        // The working directory spelled as `$PWD` stands for every directory
        // that contains it.
        let names_pwd = self
            .pwd
            .as_ref()
            .is_some_and(|p| scan::contains(&scanned, p.as_bytes(), bases::IGNORE_CASE));
        if names_pwd {
            let cwd = fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
            for base in ctx.bases.iter() {
                let contains_cwd = [Some(&base.given), base.canon.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|b| self.cwd.starts_with(b) || cwd.starts_with(b));
                if contains_cwd && !pins.iter().any(|(r, _)| *r == base.role) {
                    pins.push((base.role.clone(), base.given.clone()));
                }
            }
        }
        pins.sort();

        let depfile = match &inv.depfile {
            Some(path) => {
                let text = fs::read_to_string(self.cwd.join(path))
                    .map_err(|_| "requested dependency file unreadable")?;
                let target = format!("{}:", bases::make_escape(&inv.output));
                let text = match text.strip_prefix(&target) {
                    Some(rest) => format!("{OUT_MARK}:{rest}"),
                    None => text,
                };
                Some(ctx.bases.normalize_with(&text, bases::make_escape))
            }
            None => None,
        };
        let stdout = std::str::from_utf8(stdout).map_err(|_| "non-UTF-8 output")?;
        let stderr = std::str::from_utf8(stderr).map_err(|_| "non-UTF-8 output")?;

        ctx.cache
            .add_blob(&obj_hash, &output)
            .map_err(|e| format!("storing object: {e}"))?;
        ctx.cache
            .add_entry(
                &self.key,
                Entry {
                    deps,
                    pins,
                    obj: obj_hash,
                    stdout: ctx.bases.normalize(stdout),
                    stderr: ctx.bases.normalize(stderr),
                    depfile,
                    absent,
                },
            )
            .map_err(|e| format!("storing manifest: {e}"))
    }
}

/// Puts a copy of `blob` at `output`, replacing what's there, with the
/// current time as its modification time, as a freshly compiled object has.
fn restore(blob: &Path, output: &Path) -> io::Result<()> {
    let dir = output
        .parent()
        .ok_or_else(|| io::Error::other("no parent"))?;
    let tmp = dir.join(format!(
        ".{}.objcache-{}",
        output
            .file_name()
            .map_or_else(|| "out".into(), |n| n.to_string_lossy()),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    let res = crate::util::materialize::Materializer::new()
        .materialize(blob, &tmp, crate::util::materialize::FileKind::Mutable)
        .and_then(|_| filetime::set_file_mtime(&tmp, FileTime::now()))
        .and_then(|_| fs::rename(&tmp, output));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// The prerequisites of the first rule in a Makefile-syntax dependency file.
pub fn parse_make_deps(text: &str) -> Vec<String> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let rule = joined.lines().next().unwrap_or("");
    // The target ends at the first `:` followed by whitespace or the end
    // (a drive letter's `:` is followed by a separator).
    let bytes = rule.as_bytes();
    let colon = (0..bytes.len())
        .find(|&i| bytes[i] == b':' && bytes.get(i + 1).map_or(true, |c| c.is_ascii_whitespace()));
    let Some(colon) = colon else {
        return Vec::new();
    };
    let mut deps = Vec::new();
    let mut cur = String::new();
    let mut chars = rule[colon + 1..].chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if matches!(chars.peek(), Some(' ' | '#')) => cur.push(chars.next().unwrap()),
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                cur.push('$');
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    deps.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        deps.push(cur);
    }
    deps
}

/// The files listed by `cl.exe /sourceDependencies` (JSON: `Data.Source`
/// and `Data.Includes`).
pub fn parse_source_dependencies(text: &str) -> Option<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let data = v.get("Data")?;
    let mut out = vec![data.get("Source")?.as_str()?.to_string()];
    for inc in data.get("Includes")?.as_array()? {
        out.push(inc.as_str()?.to_string());
    }
    if !data
        .get("ImportedModules")
        .and_then(|m| m.as_array())
        .map_or(true, |m| m.is_empty())
        || !data
            .get("ImportedHeaderUnits")
            .and_then(|m| m.as_array())
            .map_or(true, |m| m.is_empty())
    {
        return None;
    }
    Some(out)
}

/// The compiler name the shim is running as, if cargo was started as a shim.
pub fn shim_name(argv0: &OsStr) -> Option<String> {
    let name = if cfg!(windows) {
        // A hard link keeps its own name in `current_exe`; `argv[0]` may
        // lack the `.exe`.
        std::env::current_exe()
            .ok()?
            .file_name()?
            .to_str()?
            .to_string()
    } else {
        Path::new(argv0).file_name()?.to_str()?.to_string()
    };
    args::family_for(&name).map(|_| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_deps() {
        let text = "out/x.o: src/x.c /usr/include/stdio.h \\\n /w/my\\ dir/h.h \\\n  a$$b.h\n\
                    /usr/include/stdio.h:\n";
        assert_eq!(
            parse_make_deps(text),
            ["src/x.c", "/usr/include/stdio.h", "/w/my dir/h.h", "a$b.h"]
        );
        assert_eq!(
            parse_make_deps("C:/w/x.o: C:/w/x.c C:\\w\\h.h\n"),
            ["C:/w/x.c", "C:\\w\\h.h"]
        );
        assert!(parse_make_deps("").is_empty());
    }

    #[test]
    fn source_dependencies() {
        let json = r#"{"Version":"1.1","Data":{"Source":"c:\\w\\x.c","ProvidedModule":"",
            "Includes":["c:\\w\\x.h","c:\\vs\\include\\stdio.h"],"ImportedModules":[],"ImportedHeaderUnits":[]}}"#;
        assert_eq!(
            parse_source_dependencies(json).unwrap(),
            ["c:\\w\\x.c", "c:\\w\\x.h", "c:\\vs\\include\\stdio.h"]
        );
        assert_eq!(parse_source_dependencies("{}"), None);
    }
}
