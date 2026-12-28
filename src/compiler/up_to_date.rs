//! Finishes at once if a command is repeated and nothing changed in between.
//!
//! Normally, Cargo reads all manifests, resolves dependencies and computes the fingerprint of
//! every crate only to find out that there is nothing to do. When that is the result, [`finish`]
//! stores everything it depended on. If the same command is started again, [`skip`]
//! compares that, and the rest is skipped.
//!
//! This only decides that nothing changed, never what has to be compiled. Whatever is unusual
//! isn't recorded, and any difference means that Cargo runs as always:
//!
//! * the command line, the working directory, all environment variables and Cargo itself;
//! * the files that the fingerprints of the workspace's crates depend on, which is the whole package
//!   if its build script doesn't name them;
//! * manifests, `Cargo.lock`, and configuration files, also where there are none so far;
//! * directories in which a new file would be a new target or workspace member;
//! * the compiler, and the results of the command.
//!
//! Packages from registries and git don't change, which upstream relies on as well. Like there,
//! files are compared by modification time. As that isn't precise, nothing is recorded if
//! something was modified just before.
//!
//! Warnings are stored as well, and printed again. Commands that printed something else, like which
//! crates are compiled, aren't recorded.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use cargo_util::collections::HashSet;
use cargo_util::{ProcessBuilder, paths};
use filetime::FileTime;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::compiler::{BuildRunner, CompileKind, CompileTarget};
use crate::context::WarningHandling;
use crate::sources::path::list_files;
use crate::util::hex::short_hash;
use crate::util::{self, CargoResult, GlobalContext, fork};
use crate::workspace::{Package, Workspace};

/// Garbage collection has to know now and then that something is still used, for which Cargo has
/// to run completely.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// What was modified in this time before Cargo started could be modified again without another
/// modification time.
const PRECISION: Duration = Duration::from_secs(2);

/// Looking at more directories than this in a package may take longer than what it saves.
const MAX_DIRS: usize = 5000;

/// These differ each time, and mean nothing to a compiler.
const IGNORED_ENV: &[&str] = &["_", "OLDPWD", "SHLVL"];

/// Options with files or output that this doesn't know about.
const UNSUPPORTED_OPTIONS: &[&str] = &["-Z", "--config", "--lockfile-path", "--open", "--timings"];

/// Where to store the state. Only set for commands that support this.
static STATE_FILE: OnceLock<PathBuf> = OnceLock::new();

/// The state of a command that is still running.
static STATE: Mutex<Option<State>> = Mutex::new(None);

#[derive(Serialize, Deserialize)]
struct State {
    /// `None` if there is no such file.
    files: Vec<(PathBuf, Option<Stat>)>,
    /// Directories that a build script depends on, with everything in them.
    trees: Vec<(PathBuf, Time)>,
    warnings: String,
    profile_name: String,
    profile_description: String,
    /// What was printed after compiling, like where the documentation is.
    epilogue: String,
    /// What `cargo run` starts.
    program: Option<Program>,
}

/// A program with everything that is different from how Cargo itself was started.
#[derive(Serialize, Deserialize)]
struct Program {
    program: OsString,
    /// Without the ones after `--`, which may be different each time.
    args: Vec<OsString>,
    env: Vec<(String, Option<OsString>)>,
}

impl Program {
    fn process(self, gctx: &GlobalContext) -> ProcessBuilder {
        let mut process = ProcessBuilder::new(self.program);
        process
            .args(&self.args)
            .args(&split_args("run").1)
            .cwd(gctx.cwd());
        for (name, value) in &self.env {
            match value {
                Some(value) => process.env(name, value),
                None => process.env_remove(name),
            };
        }
        if let Some(client) = gctx.jobserver_from_env() {
            process.inherit_jobserver(client);
        }
        process
    }
}

/// Seconds and nanoseconds.
type Time = (i64, u32);

#[derive(Serialize, Deserialize, PartialEq, Clone, Copy)]
struct Stat {
    modified: Time,
    /// Not used for directories.
    len: u64,
    is_dir: bool,
}

/// What is left to do for a command for which nothing changed.
pub enum Skipped {
    Nothing,
    /// `cargo run` still has to start the program.
    Run(ProcessBuilder),
}

/// Finds out whether a command has nothing to compile. If so, it has printed the same as always.
///
/// This must be called before the command does anything, and [`finish`] when it was successful.
pub fn skip(gctx: &GlobalContext, command: &str) -> Option<Skipped> {
    let (args, _) = split_args(command);
    let is_supported = match command {
        "build" | "check" | "doc" | "run" | "rustc" | "rustdoc" => true,
        // Otherwise there is more to do than to compile.
        "bench" | "test" => args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--no-run"),
        _ => false,
    };
    let is_unsupported = |arg: &OsString| {
        arg.to_str()
            .is_none_or(|arg| UNSUPPORTED_OPTIONS.iter().any(|o| arg.starts_with(o)))
    };
    if !is_supported || args.iter().any(is_unsupported) || !fork::enabled(gctx, "skip-unchanged") {
        return None;
    }
    let path = gctx
        .cargo_home()
        .as_path_unlocked()
        .join("storage/up-to-date")
        .join(short_hash(&(args, context(gctx))));
    let state = read(&path);
    let _ = STATE_FILE.set(path);

    let change = state.as_ref().map(find_change);
    if let Some(None) = change {
        debug!("nothing changed");
        let state = state?;
        let _ = gctx.shell().err().write_all(state.warnings.as_bytes());
        print_finished(gctx, &state.profile_name, &state.profile_description);
        let _ = gctx.shell().err().write_all(state.epilogue.as_bytes());
        return Some(match state.program {
            Some(program) => Skipped::Run(program.process(gctx)),
            None => Skipped::Nothing,
        });
    }
    debug!("changed: {change:?}");
    gctx.shell().start_recording(false);
    None
}

/// The arguments of Cargo, and for `cargo run` those of the program if there is a `--`.
fn split_args(command: &str) -> (Vec<OsString>, Vec<OsString>) {
    let mut args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let end = match args.iter().position(|arg| arg == "--") {
        Some(end) if command == "run" => end + 1,
        _ => args.len(),
    };
    let program_args = args.split_off(end);
    (args, program_args)
}

fn read(path: &Path) -> Option<State> {
    if !fork::is_recent(path, MAX_AGE) {
        return None;
    }
    fork::read_json(path)
}

fn print_finished(gctx: &GlobalContext, profile_name: &str, profile_description: &str) {
    let time_elapsed = util::elapsed(gctx.invocation_instant().elapsed());
    let profile_link = gctx
        .shell()
        .err_hyperlink("https://doc.rust-lang.org/cargo/reference/profiles.html#default-profiles");
    let message = format!(
        "{profile_link}`{profile_name}` profile [{profile_description}]{profile_link:#} target(s) in {time_elapsed}",
    );
    // It doesn't really matter if this fails.
    let _ = gctx.shell().status("Finished", message);
}

/// Prints that compiling is finished, and remembers the state if nothing was compiled and if
/// `can_skip`.
pub fn compiled(
    build_runner: &BuildRunner<'_, '_>,
    profile_name: &str,
    profile_description: &str,
    can_skip: bool,
) {
    let gctx = build_runner.bcx.gctx;
    // Compiling is announced, so then there is no recording.
    let recording = gctx.shell().stop_recording().filter(|_| can_skip);
    let state = recording.map(|warnings| {
        if !warnings.is_empty() && gctx.warning_handling()? == WarningHandling::Deny {
            anyhow::bail!("warnings are errors");
        }
        let (files, trees) = collect(build_runner)?;
        Ok(State {
            files,
            trees,
            warnings: String::from_utf8(warnings)?,
            profile_name: profile_name.to_owned(),
            profile_description: profile_description.to_owned(),
            epilogue: String::new(),
            program: None,
        })
    });
    print_finished(gctx, profile_name, profile_description);
    match state {
        Some(Ok(state)) => {
            *STATE.lock().unwrap() = Some(state);
            gctx.shell().start_recording(true);
        }
        Some(Err(e)) => debug!("not recorded: {e:#}"),
        None => {}
    }
}

/// Stores the state before `cargo run` replaces itself with `process`.
pub fn finish_with(gctx: &GlobalContext, process: &ProcessBuilder) -> CargoResult<()> {
    let args = process.get_args().cloned().collect::<Vec<_>>();
    let program = args
        .strip_suffix(&*split_args("run").1)
        .filter(|_| process.get_arg0().is_none())
        .map(|args| Program {
            program: process.get_program().to_owned(),
            args: args.to_vec(),
            env: process.get_envs().clone().into_iter().collect(),
        });
    if program.is_none() {
        return Ok(());
    }
    if let Some(state) = &mut *STATE.lock().unwrap() {
        state.program = program;
    }
    finish(gctx)
}

/// Stores the state when the command is done.
pub fn finish(gctx: &GlobalContext) -> CargoResult<()> {
    let recording = gctx.shell().stop_recording();
    let (Some(epilogue), Some(mut state)) = (recording, STATE.lock().unwrap().take()) else {
        return Ok(());
    };
    state.epilogue = String::from_utf8(epilogue)?;
    let path = STATE_FILE.get().unwrap();
    let dir = path.parent().unwrap();
    // It's only slower without this.
    let result = paths::create_dir_all(dir)
        .and_then(|()| paths::write_atomic(path, serde_json::to_vec(&state)?))
        .and_then(|()| remove_old(dir));
    if let Err(e) = result {
        debug!("not recorded: {e:#}");
    }
    Ok(())
}

fn remove_old(dir: &Path) -> CargoResult<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !fork::is_recent(&path, MAX_AGE) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

/// Everything about the process that can make a difference.
fn context(gctx: &GlobalContext) -> String {
    #[expect(clippy::disallowed_methods, reason = "needs all variables")]
    let mut env = std::env::vars_os()
        .filter(|(name, _)| !IGNORED_ENV.iter().any(|ignored| name == ignored))
        .collect::<Vec<_>>();
    env.sort();
    let exe = std::env::current_exe().ok();
    let shell = gctx.shell();
    let terminal = (
        shell.err_width().diagnostic_terminal_width(),
        shell.err_supports_color(),
        shell.err_unicode(),
        shell.hyperlinks(),
    );
    let exe_stat = exe.as_deref().and_then(stat);
    short_hash(&(
        env,
        terminal,
        exe,
        exe_stat.map(|stat| (stat.modified, stat.len)),
        crate::version().to_string(),
        gctx.cwd(),
    ))
}

fn stat(path: &Path) -> Option<Stat> {
    let meta = fs::metadata(path).ok()?;
    Some(Stat {
        modified: time(FileTime::from_last_modification_time(&meta)),
        len: if meta.is_dir() { 0 } else { meta.len() },
        is_dir: meta.is_dir(),
    })
}

fn time(time: FileTime) -> Time {
    (time.unix_seconds(), time.nanoseconds())
}

fn find_change<'a>(state: &'a State) -> Option<&'a Path> {
    let find = |files: &'a [(PathBuf, Option<Stat>)]| {
        let changed = files.iter().find(|(path, old)| stat(path) != *old);
        changed.map(|(path, _)| path.as_path())
    };
    // Threads are only worth it for many files.
    let size = 256.max(state.files.len().div_ceil(8));
    let changed = thread::scope(|scope| {
        let mut chunks = state.files.chunks(size);
        let first = chunks.next();
        let others = chunks
            .map(|files| scope.spawn(move || find(files)))
            .collect::<Vec<_>>();
        let first = first.and_then(find);
        others
            .into_iter()
            .fold(first, |found, thread| found.or(thread.join().unwrap()))
    });
    changed.or_else(|| {
        let mut trees = state.trees.iter();
        let changed =
            trees.find(|(path, old)| paths::mtime_recursive(path).ok().map(time) != Some(*old));
        changed.map(|(path, _)| path.as_path())
    })
}

type Inputs = (Vec<(PathBuf, Option<Stat>)>, Vec<(PathBuf, Time)>);

/// Finds everything that this build depended on. Fails if that isn't possible.
fn collect(build_runner: &BuildRunner<'_, '_>) -> CargoResult<Inputs> {
    let bcx = build_runner.bcx;
    let ws = bcx.ws;
    let gctx = bcx.gctx;
    let config = bcx.build_config;
    if config.emit_json()
        || config.timing_report
        || config.export_dir.is_some()
        || config.force_rebuild
        || !build_runner.checksum_cache.is_empty()
        || gctx.cli_unstable().rustdoc_mergeable_info
    {
        anyhow::bail!("unsupported options");
    }

    let mut inputs = HashSet::default();
    for unit in bcx.unit_graph.keys() {
        // Without `rerun-if-changed`, a build script depends on the whole package.
        if unit.mode.is_run_custom_build()
            && unit.pkg.package_id().source_id().is_path()
            && build_runner
                .build_explicit_deps
                .get(unit)
                .is_none_or(|deps| {
                    deps.rerun_if_changed.is_empty() && deps.rerun_if_env_changed.is_empty()
                })
        {
            add_all_files(ws, &unit.pkg, &mut inputs)?;
        }
        if matches!(unit.kind, CompileKind::Target(CompileTarget::Json { .. })) {
            anyhow::bail!("custom target");
        }
    }

    // Configuration, the workspace, and the toolchain are searched in parent directories.
    for dir in gctx.cwd().ancestors().chain(ws.root().ancestors()) {
        for name in [
            "Cargo.toml",
            ".cargo/config",
            ".cargo/config.toml",
            "rust-toolchain",
            "rust-toolchain.toml",
        ] {
            inputs.insert(dir.join(name));
        }
    }
    let home = gctx.cargo_home().as_path_unlocked();
    inputs.extend([home.join("config"), home.join("config.toml")]);
    for path in &inputs {
        let is_config = path.file_stem().is_some_and(|stem| stem == "config");
        if is_config && fs::read_to_string(path).is_ok_and(|text| text.contains("include")) {
            anyhow::bail!("`{}` may include other files", path.display());
        }
    }
    inputs.insert(ws.root_manifest().to_path_buf());
    inputs.insert(ws.lock_root().as_path_unlocked().join("Cargo.lock"));
    add_member_dirs(ws.root(), &mut inputs)?;

    // All packages in `Cargo.lock`, also those that aren't used by this command.
    let mut packages = ws
        .members()
        .map(|pkg| pkg.root().to_path_buf())
        .collect::<HashSet<_>>();
    packages.extend(
        bcx.packages
            .package_ids()
            .filter_map(|id| id.source_id().local_path()),
    );
    for patches in ws.root_patch()?.values() {
        packages.extend(
            patches
                .iter()
                .filter_map(|p| p.dep.source_id().local_path()),
        );
    }
    for root in packages {
        inputs.insert(root.join("Cargo.toml"));
        for dir in ["src/bin", "examples", "tests", "benches"] {
            add_with_subdirs(&root.join(dir), &mut inputs);
        }
        inputs.insert(root.join("src"));
        inputs.insert(root);
    }

    let rustc = bcx.rustc();
    let compiler = super::action_cache::rustc_exe(bcx);
    let started = paths::resolve_executable(&rustc.path)?;
    let has_len = |path: &Path| stat(path).map(|stat| stat.len);
    if gctx.get_env_os("RUSTUP_TOOLCHAIN").is_none() && has_len(&started) != has_len(&compiler) {
        anyhow::bail!("rustup may choose another compiler");
    }
    inputs.extend([compiler, started]);
    for wrapper in [&rustc.wrapper, &rustc.workspace_wrapper]
        .into_iter()
        .flatten()
    {
        inputs.insert(paths::resolve_executable(wrapper)?);
    }

    let mut files = inputs
        .into_iter()
        .map(|path| {
            let stat = stat(&path);
            (path, stat)
        })
        .collect::<Vec<_>>();
    let mut trees = Vec::new();
    // These were read before the build, so they could have changed since then.
    for (path, modified) in &build_runner.mtime_cache {
        let modified = time(*modified);
        match stat(path) {
            Some(stat) if stat.is_dir => trees.push((path.clone(), modified)),
            Some(stat) if stat.modified == modified => files.push((path.clone(), Some(stat))),
            _ => anyhow::bail!("`{}` was just modified", path.display()),
        }
    }
    let start = SystemTime::now() - gctx.invocation_instant().elapsed() - PRECISION;
    let start = time(FileTime::from_system_time(start));
    let times = files
        .iter()
        .filter_map(|(path, stat)| Some((path, (*stat)?.modified)))
        .chain(trees.iter().map(|(path, modified)| (path, *modified)));
    for (path, modified) in times {
        if modified >= start {
            anyhow::bail!("`{}` was just modified", path.display());
        }
    }

    // Only the results of the command. Cargo doesn't need the others until something changes.
    for unit in &bcx.roots {
        for output in build_runner.outputs(unit)?.iter() {
            for path in [Some(&output.path), output.hardlink.as_ref()]
                .into_iter()
                .flatten()
            {
                files.push((path.clone(), stat(path)));
            }
        }
    }
    Ok((files, trees))
}

/// Adds the directories in which a new one can be another member of the workspace.
fn add_member_dirs(root: &Path, inputs: &mut HashSet<PathBuf>) -> CargoResult<()> {
    let manifest = fs::read_to_string(root.join("Cargo.toml"))?;
    let manifest: toml::Table = toml::from_str(&manifest)?;
    let members = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("members"))
        .and_then(|members| members.as_array());
    for member in members.into_iter().flatten() {
        let parts = member.as_str().unwrap_or_default().split(['/', '\\']);
        let parts = parts.collect::<Vec<_>>();
        match parts
            .iter()
            .position(|part| cargo_util::is_glob_pattern(part))
        {
            None => {}
            Some(position) if position + 1 == parts.len() => {
                let dir = parts[..position]
                    .iter()
                    .fold(root.to_path_buf(), |dir, part| dir.join(part));
                add_with_subdirs(&dir, inputs);
            }
            Some(_) => anyhow::bail!("complicated workspace members"),
        }
    }
    Ok(())
}

/// Adds what [`list_files`] returns, and all directories in which something new could appear.
fn add_all_files(
    ws: &Workspace<'_>,
    pkg: &Package,
    inputs: &mut HashSet<PathBuf>,
) -> CargoResult<()> {
    let files = list_files(pkg, ws.gctx())?;
    inputs.extend(files.into_iter().map(|file| file.into_path_buf()));
    let ignored = [ws.target_dir(), ws.build_dir()];
    let dirs = walkdir::WalkDir::new(pkg.root())
        .into_iter()
        .filter_entry(|entry| {
            entry.file_type().is_dir()
                && entry.file_name() != ".git"
                && ignored
                    .iter()
                    .all(|dir| dir.as_path_unlocked() != entry.path())
        });
    for (i, dir) in dirs.enumerate() {
        if i == MAX_DIRS {
            anyhow::bail!("`{pkg}` has too many directories");
        }
        inputs.insert(dir?.into_path());
    }
    Ok(())
}

fn add_with_subdirs(dir: &Path, inputs: &mut HashSet<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            inputs.insert(entry.path());
        }
    }
    inputs.insert(dir.to_path_buf());
}
