//! Seeding a new checkout's build directory from another checkout of the same
//! repository (the first phase of [`Deviation::SharedStore`]).
//!
//! When a build finds the build directory of a profile missing or empty, it
//! looks for the other git worktrees of the repository, picks the one with the
//! most units this build can reuse, and copies those units in before any
//! fingerprint is computed. Cargo then judges each copied unit with its normal
//! freshness logic, exactly as if it had been built here.
//!
//! Only units whose result can't depend on where the checkout is are copied
//! ([`inspect`] has the rules):
//!
//! - registry and git packages whose sources are in this `CARGO_HOME`;
//! - whose dependencies are all copied too;
//! - and whose outputs, fingerprints and build-script output contain no path
//!   of the other checkout or its build directory. The exceptions are paths
//!   Cargo itself relocates: a build script's `OUT_DIR` in `run/stdout` and
//!   `run/root-output`, and rustc's `.d` files, which are rewritten.
//!
//! Workspace members and path dependencies inside the workspace are copied
//! too when both `content-freshness` and `portable-paths` are on and the unit
//! was built with the workspace root remapped ([`portable_paths`]). Their
//! directory name doesn't depend on the checkout path, and content freshness
//! makes Cargo compare the content of every source a copied unit was built
//! from, so a unit is reused exactly when its sources, flags and dependencies
//! match: keyed by content, not by path. Without content freshness (mtime
//! freshness) a source that differs between the checkouts but is older than
//! the copied unit would look fresh, so path units are never copied then.
//!
//! Other checkouts are the git worktrees of the repository, and any other
//! checkout of the same workspace that recorded itself in `CARGO_HOME`
//! (separate clones, copies without git; see [`siblings::Records`]).
//!
//! The other checkout's build directory is locked (shared) while it is read,
//! so a half-written unit is never copied. Units are staged next to the
//! destination and renamed into place, so a unit is either fully there or not.
//! Seeding never fails a build: any error stops it, and the build goes on.
//!
//! The pieces are kept apart so they can change independently: [`siblings`]
//! finds checkouts, [`inspect`] decides eligibility (content-based freshness
//! can relax it to path units with identical sources), and
//! [`crate::util::materialize`] copies files.

mod inspect;
mod siblings;

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use cargo_util::collections::HashMap;
use cargo_util::paths;

use self::inspect::{Inspected, Needles, Skip, Treatment};
use crate::compiler::portable_paths;
use crate::compiler::{BuildContext, BuildRunner, CompileKind, Unit};
use crate::fork::Deviation;
use crate::util::HumanBytes;
use crate::util::errors::CargoResult;
use crate::util::flock::{self, is_on_nfs_mount};
use crate::util::materialize::{Materializer, Totals};

/// The kinds (host, or a `--target`) whose build directory for this profile is
/// missing or empty. Must be called before the layouts are created.
pub fn pending(bcx: &BuildContext<'_, '_>) -> Vec<CompileKind> {
    let enabled = bcx
        .gctx
        .fork()
        .is_ok_and(|f| f.is_enabled(Deviation::SharedStore));
    if !enabled || bcx.ws.is_ephemeral() || bcx.ws.root_maybe().is_embedded() {
        return Vec::new();
    }
    let root = bcx.ws.build_dir().into_path_unlocked();
    let dest = bcx.profiles.get_dir_name();
    let mut kinds: Vec<CompileKind> = bcx
        .all_kinds
        .iter()
        .copied()
        .filter(|kind| {
            let mut dir = root.clone();
            if let CompileKind::Target(target) = kind {
                dir.push(target.short_name());
            }
            dir.push(dest.as_str());
            dir.push("build");
            fs::read_dir(&dir).map_or(true, |mut entries| entries.next().is_none())
        })
        .collect();
    kinds.sort();
    tracing::debug!("empty build dirs under {}: {kinds:?}", root.display());
    kinds
}

/// Seeds the units of `kinds` from another checkout, if there is one with
/// reusable units. Never fails: problems are reported with `-v`.
pub fn seed(build_runner: &BuildRunner<'_, '_>, kinds: &[CompileKind]) {
    if kinds.is_empty() {
        return;
    }
    let result = try_seed(build_runner, kinds);
    let ws_root = build_runner.bcx.ws.root();
    let mut shell = build_runner.bcx.gctx.shell();
    let _ = match result {
        Ok(Outcome::Seeded(report)) => shell
            .status("Seeded", report.summary(ws_root))
            .and_then(|()| shell.verbose(|s| s.note(report.details()))),
        Ok(Outcome::Nothing(why)) => shell.verbose(|s| s.note(format!("not seeding: {why}"))),
        // Most builds aren't in a worktree; don't add a note to all of them.
        Ok(Outcome::Quiet(why)) => {
            tracing::debug!("not seeding: {why}");
            Ok(())
        }
        Err(e) => shell.verbose(|s| {
            s.note(format!(
                "not seeding the build directory from another checkout: {e:#}"
            ))
        }),
    };
}

enum Outcome {
    Seeded(Report),
    /// There are other checkouts, but nothing was seeded from them.
    Nothing(String),
    /// There is nothing to seed from.
    Quiet(String),
}

struct Report {
    units: usize,
    from: PathBuf,
    totals: Totals,
    skipped: HashMap<&'static str, usize>,
    error: Option<String>,
}

impl Report {
    fn summary(&self, ws_root: &Path) -> String {
        let from = pathdiff::diff_paths(&self.from, ws_root).unwrap_or_else(|| self.from.clone());
        let t = &self.totals;
        let mut how = Vec::new();
        for (bytes, verb) in [
            (t.cloned, "cloned"),
            (t.linked, "hardlinked"),
            (t.copied, "copied"),
        ] {
            if bytes > 0 {
                how.push(format!("{:.1} {verb}", HumanBytes(bytes)));
            }
        }
        let how = if how.is_empty() {
            String::new()
        } else {
            format!(" ({})", how.join(", "))
        };
        let s = if self.units == 1 { "" } else { "s" };
        format!("{} unit{s} from {}{how}", self.units, from.display())
    }

    fn details(&self) -> String {
        let mut out = format!(
            "seeded {} unit{} ({} files) from {}",
            self.units,
            if self.units == 1 { "" } else { "s" },
            self.totals.files,
            self.from.display()
        );
        let mut skipped: Vec<_> = self.skipped.iter().collect();
        skipped.sort();
        for (why, n) in skipped {
            let _ = write!(out, "\n{n} not seeded: {why}");
        }
        if let Some(e) = &self.error {
            let _ = write!(out, "\nstopped seeding: {e}");
        }
        out
    }
}

/// A unit this build needs, and where it lives relative to a build dir.
struct Planned<'a> {
    unit: &'a Unit,
    /// `<profile>/build/<pkg>/<hash>`, relative to the build root.
    rel: PathBuf,
    /// The unit's directory here.
    dest: PathBuf,
}

/// Another checkout of this workspace.
struct Other {
    /// The top of its checkout: its git worktree, or else its workspace root.
    /// Units must not mention anything below it.
    checkout: PathBuf,
    /// Its workspace root.
    ws: PathBuf,
    /// Its build root, if recorded.
    build: Option<PathBuf>,
}

/// Another checkout's build root that could be seeded from.
struct Source {
    checkout: PathBuf,
    /// Its workspace root.
    ws: PathBuf,
    root: PathBuf,
    /// How many of the planned units it has.
    matches: usize,
    /// When its build directories last changed.
    modified: std::time::SystemTime,
}

fn try_seed<'a>(build_runner: &BuildRunner<'a, '_>, kinds: &[CompileKind]) -> CargoResult<Outcome> {
    let bcx = build_runner.bcx;
    let gctx = bcx.gctx;
    let ws_root = bcx.ws.root();
    let build_root = bcx.ws.build_dir().into_path_unlocked();
    if is_on_nfs_mount(&build_root) {
        return Ok(Outcome::Quiet("the build directory is on NFS".into()));
    }

    let fork = gctx.fork()?;
    // Workspace and path units need content freshness to be judged soundly,
    // and the workspace root remapped to be the same in every checkout.
    let path_units = build_runner.fork_content && fork.is_enabled(Deviation::PortablePaths);

    let checkout = siblings::find(ws_root);
    let (checkout_root, ws_rel) = match &checkout {
        Some(c) => match ws_root.strip_prefix(&c.root) {
            Ok(rel) => (c.root.clone(), rel.to_path_buf()),
            Err(_) => (ws_root.to_path_buf(), PathBuf::new()),
        },
        None => (ws_root.to_path_buf(), PathBuf::new()),
    };
    let ours = canonical(ws_root);
    let mut others: Vec<Other> = Vec::new();
    if let Some(checkout) = &checkout {
        for other in &checkout.others {
            others.push(Other {
                checkout: other.clone(),
                ws: other.join(&ws_rel),
                build: None,
            });
        }
    }
    let records = siblings::Records::new(
        &gctx
            .cargo_home()
            .as_path_unlocked()
            .join(".fork")
            .join("checkouts"),
        workspace_identity(bcx),
    );
    // Cargo's own testsuite builds many look-alike projects (same names, same
    // registry packages) side by side; only tests that ask for it see each
    // other, the way `paths::ancestors` keeps them out of git checkouts.
    let use_records = gctx.get_env_os("__CARGO_TEST_ROOT").is_none()
        || gctx.get_env_os("__CARGO_FORK_TEST_RECORDS").is_some();
    let recorded = if use_records {
        records.read()
    } else {
        Vec::new()
    };
    for recorded in recorded {
        let real = canonical(&recorded.ws);
        if real == ours {
            continue;
        }
        // A worktree git found already: keep its recorded build root, which
        // may be a custom target dir the other candidates miss.
        if let Some(known) = others.iter_mut().find(|o| canonical(&o.ws) == real) {
            if known.build.is_none() {
                known.build = Some(recorded.build);
            }
            continue;
        }
        let checkout = siblings::find(&recorded.ws)
            .map(|c| c.root)
            .filter(|top| recorded.ws.starts_with(top))
            .unwrap_or_else(|| recorded.ws.clone());
        others.push(Other {
            checkout,
            ws: recorded.ws,
            build: Some(recorded.build),
        });
    }
    // Let later checkouts of this workspace find this one. Only done for a
    // new build directory, so ordinary builds write nothing.
    if use_records && let Err(e) = records.record(ws_root, &build_root) {
        tracing::debug!("could not record this checkout: {e}");
    }
    if others.is_empty() {
        return Ok(Outcome::Quiet("no other checkout of this workspace".into()));
    }

    // Where packages from a registry or git live. A unit is only reusable if
    // its package comes from here.
    let pinned_roots: Vec<PathBuf> = [gctx.registry_source_path(), gctx.git_checkouts_path()]
        .iter()
        .flat_map(|fs| spellings(fs.as_path_unlocked()))
        .collect();

    // The units this build needs that could be seeded.
    let mut planned: HashMap<&'a Unit, Planned<'a>> = HashMap::default();
    let mut skipped: HashMap<&'static str, usize> = HashMap::default();
    for unit in bcx.unit_graph.keys() {
        if !kinds.contains(&unit.kind) {
            continue;
        }
        if unit.mode.is_doc() || unit.mode.is_doc_test() || unit.mode.is_doc_scrape() || unit.is_std
        {
            continue;
        }
        let source = unit.pkg.package_id().source_id();
        let pinned = (source.is_registry() || source.is_git())
            && pinned_roots.iter().any(|r| unit.pkg.root().starts_with(r));
        if !pinned {
            // A path package's unit directory is named after its path relative
            // to the workspace root, so it only matches inside the workspace.
            let why = if !path_units {
                Some("workspace or path package")
            } else if !source.is_path() || !unit.pkg.root().starts_with(ws_root) {
                Some("package outside the workspace and CARGO_HOME")
            } else {
                match portable_paths::applies(bcx, unit) {
                    Ok(()) => None,
                    Err(portable_paths::Skip::Debuginfo) => {
                        Some("workspace unit with debuginfo (see `portable-debuginfo`)")
                    }
                    Err(_) => Some("workspace unit built without portable paths"),
                }
            };
            if let Some(why) = why {
                *skipped.entry(why).or_default() += 1;
                continue;
            }
        }
        let fingerprint = build_runner.files().fingerprint_dir(unit);
        let Some(dest) = fingerprint.parent() else {
            continue;
        };
        let Ok(rel) = dest.strip_prefix(&build_root) else {
            continue;
        };
        planned.insert(
            unit,
            Planned {
                unit,
                rel: rel.to_path_buf(),
                dest: dest.to_path_buf(),
            },
        );
    }
    if planned.is_empty() {
        return Ok(Outcome::Nothing("no units that can be reused".into()));
    }

    // Every build root of every other checkout that has some of those units.
    let manifest_name = bcx
        .ws
        .root_manifest()
        .file_name()
        .unwrap_or_default()
        .to_owned();
    let profile_rels: Vec<PathBuf> = kinds
        .iter()
        .filter_map(|&kind| {
            let build = build_runner.files().layout(kind).build_dir().build();
            Some(
                build
                    .parent()?
                    .strip_prefix(&build_root)
                    .ok()?
                    .to_path_buf(),
            )
        })
        .collect();
    let ours = canonical(&build_root);
    let mut sources: Vec<Source> = Vec::new();
    for other in &others {
        let other_ws = &other.ws;
        if !other_ws.join(&manifest_name).is_file() {
            continue;
        }
        let mut candidates = Vec::new();
        candidates.extend(other.build.clone());
        if let Ok(rel) = build_root.strip_prefix(&checkout_root) {
            candidates.push(other.checkout.join(rel));
        }
        if let Ok(Some(dir)) = gctx.build_dir(&other_ws.join(&manifest_name)) {
            candidates.push(dir.into_path_unlocked());
        }
        candidates.push(other_ws.join("target"));
        for root in candidates {
            let real = canonical(&root);
            if real == ours || sources.iter().any(|s| canonical(&s.root) == real) {
                continue;
            }
            let matches = planned
                .values()
                .filter(|p| root.join(&p.rel).join("fingerprint").is_dir())
                .count();
            if matches == 0 {
                continue;
            }
            let modified = profile_rels
                .iter()
                .filter_map(|rel| fs::metadata(root.join(rel).join("build")).ok())
                .filter_map(|md| md.modified().ok())
                .max()
                .unwrap_or(std::time::UNIX_EPOCH);
            sources.push(Source {
                checkout: other.checkout.clone(),
                ws: other_ws.clone(),
                root,
                matches,
                modified,
            });
        }
    }
    if sources.is_empty() {
        return Ok(Outcome::Nothing(
            "no other checkout has built any of the units this build needs".into(),
        ));
    }
    // The most units, then the most recently built.
    sources.sort_by(|a, b| (b.matches, b.modified).cmp(&(a.matches, a.modified)));

    let mut busy = Vec::new();
    for source in &sources {
        match lock_source(&source.root, &profile_rels)? {
            Some(locks) => {
                let report = seed_from(
                    build_runner,
                    source,
                    &planned,
                    skipped,
                    &profile_rels,
                    path_units,
                )?;
                drop(locks);
                return Ok(report);
            }
            None => busy.push(source.root.display().to_string()),
        }
    }
    Ok(Outcome::Nothing(format!(
        "a build is running in {}",
        busy.join(", ")
    )))
}

/// Takes shared locks on the build directories of a source, so no build writes
/// to them while they are read. `None` if a build holds them.
fn lock_source(root: &Path, profile_rels: &[PathBuf]) -> CargoResult<Option<Vec<File>>> {
    if is_on_nfs_mount(root) {
        // No locks to take there, and so no way to know a unit is complete.
        return Ok(None);
    }
    let mut held = Vec::new();
    for rel in profile_rels {
        let dir = root.join(rel);
        // `.cargo-build-lock` is held by builds of this version; `.cargo-lock`
        // exclusively by older ones (and by this one in the artifact dir).
        for name in [".cargo-build-lock", ".cargo-lock"] {
            let Ok(file) = File::open(dir.join(name)) else {
                continue;
            };
            match flock::try_lock_shared(&file) {
                Ok(()) => held.push(file),
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(e)) => {
                    return Err(anyhow::Error::from(e)
                        .context(format!("failed to lock {}", dir.join(name).display())));
                }
            }
        }
    }
    Ok(Some(held))
}

fn seed_from<'a>(
    build_runner: &BuildRunner<'a, '_>,
    source: &Source,
    planned: &HashMap<&'a Unit, Planned<'a>>,
    mut skipped: HashMap<&'static str, usize>,
    profile_rels: &[PathBuf],
    path_units: bool,
) -> CargoResult<Outcome> {
    let bcx = build_runner.bcx;
    let build_root = bcx.ws.build_dir().into_path_unlocked();
    let mut needle_paths = spellings(&source.checkout);
    needle_paths.extend(spellings(&source.root));
    let needles = Needles::new(&needle_paths);
    let pinned_roots: Vec<PathBuf> = [
        bcx.gctx.registry_source_path(),
        bcx.gctx.git_checkouts_path(),
    ]
    .iter()
    .flat_map(|fs| spellings(fs.as_path_unlocked()))
    .collect();
    let generated_roots = spellings(&source.root);
    let workspace_roots = if path_units {
        spellings(&source.ws)
    } else {
        Vec::new()
    };
    let roots = Roots {
        pinned: &pinned_roots,
        generated: &generated_roots,
        workspace: &workspace_roots,
        rel_base: path_units.then_some(source.ws.as_path()),
    };

    // Decide every unit before copying anything, so an error leaves nothing
    // half-done. A unit is seeded only if its dependencies are.
    let mut decided: HashMap<&'a Unit, Option<(Inspected, Vec<File>)>> = HashMap::default();
    let mut order: Vec<&'a Unit> = planned.keys().copied().collect();
    order.sort();
    for unit in order {
        decide(
            unit,
            build_runner,
            planned,
            source,
            &needles,
            &roots,
            &mut decided,
            &mut skipped,
        )?;
    }

    let mut materializer = Materializer::new();
    let staging_root = build_root
        .join(profile_rels.first().cloned().unwrap_or_default())
        .join(format!(".cargo-seed-{}", std::process::id()));
    let _cleanup = RemoveOnDrop(staging_root.clone());
    let mut units = 0;
    let mut error = None;
    let mut seeded: Vec<(&Unit, &Inspected)> = decided
        .iter()
        .filter_map(|(u, d)| d.as_ref().map(|(i, _)| (*u, i)))
        .collect();
    seeded.sort_by_key(|(u, _)| *u);
    for (unit, inspected) in seeded {
        let plan = &planned[unit];
        let from = source.root.join(&plan.rel);
        let out_dir = unit
            .mode
            .is_run_custom_build()
            .then(|| build_runner.files().out_dir(unit));
        let rewrite = Rewrite {
            out_dir: out_dir.as_deref(),
            source_roots: &generated_roots,
            build_root: &build_root,
            source_workspaces: &workspace_roots,
            workspace: bcx.ws.root(),
        };
        let staged = staging_root.join(&plan.rel);
        match copy_unit(&mut materializer, &from, &staged, inspected, &rewrite)
            .and_then(|()| publish(&staged, &plan.dest))
        {
            Ok(true) => units += 1,
            Ok(false) => *skipped.entry("already built here").or_default() += 1,
            Err(e) => {
                error = Some(format!("{}: {e}", from.display()));
                break;
            }
        }
    }
    drop(decided);
    if units == 0 {
        return Ok(Outcome::Nothing(match error {
            Some(e) => e,
            None => {
                let mut why: Vec<_> = skipped.iter().map(|(k, v)| format!("{v} {k}")).collect();
                why.sort();
                format!(
                    "no unit of {} can be reused ({})",
                    source.root.display(),
                    why.join(", ")
                )
            }
        }));
    }
    Ok(Outcome::Seeded(Report {
        units,
        from: source.checkout.clone(),
        totals: materializer.totals,
        skipped,
        error,
    }))
}

#[allow(clippy::too_many_arguments)]
fn decide<'a>(
    unit: &'a Unit,
    build_runner: &BuildRunner<'a, '_>,
    planned: &HashMap<&'a Unit, Planned<'a>>,
    source: &Source,
    needles: &Needles,
    roots: &Roots<'_>,
    decided: &mut HashMap<&'a Unit, Option<(Inspected, Vec<File>)>>,
    skipped: &mut HashMap<&'static str, usize>,
) -> CargoResult<bool> {
    if let Some(d) = decided.get(unit) {
        return Ok(d.is_some());
    }
    // Mark it first: the unit graph has no cycles, but be safe.
    decided.insert(unit, None);
    let Some(plan) = planned.get(unit) else {
        return Ok(false);
    };
    let mut deps_ok = true;
    for dep in &build_runner.bcx.unit_graph[unit] {
        if !decide(
            &dep.unit,
            build_runner,
            planned,
            source,
            needles,
            roots,
            decided,
            skipped,
        )? {
            deps_ok = false;
        }
    }
    let skip = |why: Skip, skipped: &mut HashMap<&'static str, usize>| {
        *skipped.entry(why.describe()).or_default() += 1;
        Ok(false)
    };
    let from = source.root.join(&plan.rel);
    if !from.join("fingerprint").is_dir() {
        return skip(Skip::Missing, skipped);
    }
    if plan.dest.exists() {
        return skip(Skip::Present, skipped);
    }
    if !deps_ok {
        return skip(Skip::Dependency, skipped);
    }
    // With per-unit locks (`-Zfine-grain-locking`) a build may be writing
    // this unit even though the build directory lock is shared.
    let mut locks = Vec::new();
    if let Ok(file) = File::open(from.join(".lock")) {
        match flock::try_lock_shared(&file) {
            Ok(()) => locks.push(file),
            Err(_) => return skip(Skip::Busy, skipped),
        }
    }
    // Generated code is named relative to the workspace only if the unit was
    // remapped and the other build dir is inside the other workspace.
    let generated_remapped = portable_paths::applies(build_runner.bcx, unit).is_ok()
        && (source.root.starts_with(&source.ws)
            || canonical(&source.root).starts_with(canonical(&source.ws)));
    let inspected = inspect::inspect(&from, plan.unit, needles, roots, generated_remapped)
        .with_context(|| format!("failed to read {}", from.display()))?;
    match inspected {
        Ok(inspected) => {
            decided.insert(unit, Some((inspected, locks)));
            Ok(true)
        }
        Err(why) => skip(why, skipped),
    }
}

/// How the paths in rewritten files change.
struct Rewrite<'a> {
    /// The build script's `OUT_DIR` here, for a build script run.
    out_dir: Option<&'a Path>,
    /// The spellings of the source build root.
    source_roots: &'a [PathBuf],
    /// This build root.
    build_root: &'a Path,
    /// The spellings of the source workspace root, when path units are seeded.
    source_workspaces: &'a [PathBuf],
    /// This workspace root.
    workspace: &'a Path,
}

fn copy_unit(
    m: &mut Materializer,
    from: &Path,
    to: &Path,
    inspected: &Inspected,
    rewrite: &Rewrite<'_>,
) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for dir in &inspected.dirs {
        fs::create_dir_all(to.join(dir))?;
    }
    for (rel, treatment) in &inspected.files {
        let src = from.join(rel);
        let dst = to.join(rel);
        match treatment {
            Treatment::Materialize(kind) => {
                m.materialize(&src, &dst, *kind)?;
            }
            Treatment::RootOutput => {
                let out_dir = rewrite
                    .out_dir
                    .ok_or_else(|| io::Error::other("no OUT_DIR for a build script output"))?;
                let bytes = paths::path2bytes(out_dir).map_err(io::Error::other)?;
                m.write_like(&src, &dst, bytes)?;
            }
            Treatment::ScriptOutput => {
                let old = inspected
                    .old_out_dir
                    .as_deref()
                    .ok_or_else(|| io::Error::other("no previous OUT_DIR"))?;
                let new = rewrite
                    .out_dir
                    .ok_or_else(|| io::Error::other("no OUT_DIR for a build script output"))?;
                let new = paths::path2bytes(new).map_err(io::Error::other)?;
                let data = replace_all(&fs::read(&src)?, old, new);
                m.write_like(&src, &dst, &data)?;
            }
            Treatment::DepInfo => {
                let data = fs::read(&src)?;
                let bytes = |p: &Path| paths::path2bytes(p).map(<[u8]>::to_vec);
                let mut pairs = Vec::new();
                let build_root = bytes(rewrite.build_root).map_err(io::Error::other)?;
                for old in rewrite.source_roots {
                    pairs.push((bytes(old).map_err(io::Error::other)?, build_root.clone()));
                }
                let ws = bytes(rewrite.workspace).map_err(io::Error::other)?;
                for old in rewrite.source_workspaces {
                    pairs.push((bytes(old).map_err(io::Error::other)?, ws.clone()));
                }
                m.write_like(&src, &dst, &replace_many(&data, &pairs))?;
            }
        }
    }
    Ok(())
}

/// Moves a staged unit into place. `false` if something is already there.
fn publish(staged: &Path, dest: &Path) -> io::Result<bool> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        let _ = fs::remove_dir_all(staged);
        return Ok(false);
    }
    match fs::rename(staged, dest) {
        Ok(()) => Ok(true),
        // Another build created it in the meantime.
        Err(_) if dest.exists() => {
            let _ = fs::remove_dir_all(staged);
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Replaces every occurrence of each `from` with its `to` in one pass, the
/// longest match first, so a replacement is never replaced again (our path
/// may start with the other checkout's).
fn replace_many(data: &[u8], pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let best = pairs
            .iter()
            .filter(|(from, _)| !from.is_empty() && data[i..].starts_with(from))
            .max_by_key(|(from, _)| from.len());
        match best {
            Some((from, to)) => {
                out.extend_from_slice(to);
                i += from.len();
            }
            None => {
                out.push(data[i]);
                i += 1;
            }
        }
    }
    out
}

/// A hash of the workspace's members, shared by every copy of the workspace
/// (see [`siblings::Records`]).
fn workspace_identity(bcx: &BuildContext<'_, '_>) -> u64 {
    let root = bcx.ws.root();
    let mut members: Vec<(String, String, String)> = bcx
        .ws
        .members()
        .map(|p| {
            let rel = p
                .manifest_path()
                .strip_prefix(root)
                .unwrap_or(p.manifest_path());
            (
                p.name().to_string(),
                p.version().to_string(),
                rel.to_string_lossy().replace('\\', "/"),
            )
        })
        .collect();
    members.sort();
    crate::util::hash_u64(members)
}

/// Where the sources of a unit may be, in the other checkout.
pub struct Roots<'a> {
    /// `CARGO_HOME`'s registry and git sources.
    pub pinned: &'a [PathBuf],
    /// The other build root (generated sources).
    pub generated: &'a [PathBuf],
    /// The other workspace root, when path units are seeded.
    pub workspace: &'a [PathBuf],
    /// What relative paths in rustc's `.d` are relative to (rustc's working
    /// directory for path units), when path units are seeded.
    pub rel_base: Option<&'a Path>,
}

fn replace_all(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(i) = memchr::memmem::find(rest, from) {
        out.extend_from_slice(&rest[..i]);
        out.extend_from_slice(to);
        rest = &rest[i + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// The ways a path can be written: as given, and with links resolved.
fn spellings(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if let Ok(real) = fs::canonicalize(path) {
        if real != path {
            out.push(real);
        }
    }
    out
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{replace_all, replace_many};

    #[test]
    fn replaces_in_one_pass() {
        let pairs = [
            (b"/x/wt".to_vec(), b"/x/wt-2".to_vec()),
            (b"/x/wt/target".to_vec(), b"/x/wt-2/target".to_vec()),
        ];
        assert_eq!(
            replace_many(b"a /x/wt/src b /x/wt/target/c", &pairs),
            b"a /x/wt-2/src b /x/wt-2/target/c"
        );
        assert_eq!(replace_many(b"none", &pairs), b"none");
    }

    #[test]
    fn replaces_every_occurrence() {
        assert_eq!(replace_all(b"a/x b/x", b"/x", b"/yy"), b"a/yy b/yy");
        assert_eq!(replace_all(b"abc", b"", b"z"), b"abc");
        assert_eq!(replace_all(b"abc", b"q", b"z"), b"abc");
    }
}
