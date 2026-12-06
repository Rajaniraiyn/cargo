//! Reusing units across commands: the fork's `cross-command-reuse` deviation.
//!
//! `cargo check` compiles every library with `--emit=metadata`, `cargo build`
//! with `--emit=metadata,link`. They are different units (`-C metadata`
//! includes the compile mode), so `check` after `build` compiles everything a
//! second time, although the `build` units hold everything `check` needs:
//! an rlib carries the crate's full metadata (a superset of a check rmeta,
//! which leaves out the MIR that code generation needs).
//!
//! # What this does
//!
//! For a `check` (and `clippy`, and `doc`), every *check unit* gets a *twin*:
//! the unit `cargo build` (or `cargo test`, for `--tests`) would have used for
//! the same package, target, profile, features, flags and target platform.
//! The twin graph is the check graph with each check unit replaced by its
//! twin, which is a graph `cargo build` could have produced. Before compiling:
//!
//! 1. **Probe.** A side-effect-free pass computes the twins' fingerprints
//!    ([`fingerprint::is_up_to_date`]) and keeps the twins that are fresh,
//!    with every twin they depend on also fresh.
//! 2. **Substitute.** Each check unit with a fresh twin is replaced by the
//!    twin. Check units without one stay, and are compiled against the twins
//!    of their dependencies (rustc loads metadata from an rlib as from an
//!    rmeta). The graph is otherwise unchanged.
//! 3. **Verify.** The real run checks again, after it has locked every unit
//!    (fork `locking`), that each substituted twin is fresh. If one isn't
//!    (something changed in between), the command starts over with the
//!    original graph ([`Fallback`]): a twin must never be *built* in place of
//!    a check unit, because code generation can fail where checking doesn't
//!    (post-monomorphization errors, for example).
//!
//! A substituted twin is never uplifted (`check` doesn't write to
//! `target/debug`), and its JSON `compiler-artifact` message looks like the
//! check unit's: `profile.test` of the check unit, no `executable`, and
//! `filenames` listing the twin's `.rmeta` when it has one (its rlib
//! otherwise, or its executable for a binary, which has no metadata file).
//!
//! # Why this is sound
//!
//! A twin is used only if its fingerprint is fresh, and a fingerprint covers
//! everything the unit was compiled with (profile, features, flags, rustc,
//! dependencies, sources). A twin derived wrongly (say `cargo build` resolved
//! other features) simply has no fingerprint, so nothing is reused. Check
//! units compiled against twins have different `-C metadata` (their
//! dependencies differ) and so don't overwrite the plain check units; both
//! stay usable.
//!
//! What is *not* done, and why, is in `fork/design/attempts/cross-command.md`:
//! `build` can't use check units (no MIR, no object code); release and dev
//! host units differ in `debug_assertions`, `overflow_checks` and the
//! `PROFILE`/`OPT_LEVEL`/`DEBUG` that build scripts see; workspace members
//! under a `RUSTC_WORKSPACE_WRAPPER` (clippy) must really run the wrapper.

use std::collections::VecDeque;

use cargo_util::collections::{HashMap, HashSet};
use cargo_util_schemas::core::CrateType;
use tracing::debug;

use crate::compiler::build_runner::BuildRunner;
use crate::compiler::unit_graph::{UnitDep, UnitGraph};
use crate::compiler::{BuildContext, CompileMode, Unit, UnitIndex, UnitInterner, UserIntent};
use crate::fork::Deviation;
use crate::util::Unhashed;
use crate::util::errors::CargoResult;
use crate::util::log_message::LogMessage;
use crate::workspace::profiles::UnitFor;

use super::{custom_build, fingerprint, lto};

/// The substitutions made for one command, and how to undo them.
pub struct Plan {
    /// Each twin in the graph, and the check unit it stands in for.
    pub substitutes: HashMap<Unit, Unit>,
    original_roots: Vec<Unit>,
    original_graph: UnitGraph,
}

impl Plan {
    /// Puts the original graph back, for [`Fallback`].
    pub fn restore(self, bcx: &mut BuildContext<'_, '_>) {
        bcx.roots = self.original_roots;
        bcx.unit_graph = self.original_graph;
    }
}

/// A substituted twin turned out not to be fresh when the real run looked;
/// run the original graph instead.
#[derive(Debug)]
pub struct Fallback(String);

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reused unit `{}` is no longer fresh", self.0)
    }
}

impl std::error::Error for Fallback {}

impl Fallback {
    /// Whether `err` is, or was caused by, a [`Fallback`].
    pub fn is(err: &anyhow::Error) -> bool {
        err.chain().any(|e| e.is::<Fallback>())
    }
}

/// Whether this command may reuse units of other commands at all.
fn applies(bcx: &BuildContext<'_, '_>) -> CargoResult<bool> {
    if !bcx.gctx.fork()?.is_enabled(Deviation::CrossCommandReuse) {
        return Ok(false);
    }
    let config = bcx.build_config;
    Ok(
        matches!(config.intent, UserIntent::Check { .. } | UserIntent::Doc { .. })
            && !config.force_rebuild
            && !config.dry_run
            && !config.unit_graph
            && !config.compile_time_deps_only
            // `-Zfine-grain-locking` keeps upstream's code paths untouched.
            && !bcx.gctx.cli_unstable().fine_grain_locking,
    )
}

/// The mode `cargo build`/`cargo test` would compile `unit` in, if `unit` is a
/// check unit that may be replaced by such a unit.
fn twin_mode(bcx: &BuildContext<'_, '_>, unit: &Unit) -> Option<CompileMode> {
    let mode = match unit.mode {
        CompileMode::Check { test: false } => CompileMode::Build,
        // Unit tests of a library, binary or example, and integration tests
        // (see `bin_deps`). Benches aren't built by `cargo test`.
        CompileMode::Check { test: true }
            if unit.target.is_lib()
                || unit.target.is_bin()
                || unit.target.is_example()
                || unit.target.is_test() =>
        {
            CompileMode::Test
        }
        _ => return None,
    };
    let target = &unit.target;
    let plain_crate = if target.is_test() {
        true
    } else if target.is_lib() {
        // An rlib only: dylibs, cdylibs and staticlibs are linked differently
        // and proc macros are compiled for real in every mode anyway.
        target
            .rustc_crate_types()
            .iter()
            .all(|ct| matches!(ct, CrateType::Lib | CrateType::Rlib))
    } else {
        target.is_bin() || target.is_exe_example()
    };
    let wrapped = bcx.rustc().workspace_wrapper.is_some() && bcx.ws.is_member(&unit.pkg);
    let ok = plain_crate
        // `clippy` must run clippy on workspace members.
        && !wrapped
        && !unit.is_std
        && !unit.artifact.is_true()
        && !unit.skip_non_compile_time_dep
        // `cargo rustc` arguments apply to one unit as requested.
        && !bcx.extra_compiler_args.contains_key(unit);
    ok.then_some(mode)
}

/// The twins of a graph's check units.
struct Twins {
    /// Each check unit that has a twin, and its twin.
    of: HashMap<Unit, Unit>,
    /// Dependencies a twin has that its check unit doesn't: under `cargo
    /// test`, an integration test depends on its package's binaries.
    extra_deps: HashMap<Unit, Vec<UnitDep>>,
}

/// The binaries `cargo test` makes the integration test `unit` depend on:
/// those of its package in the graph, as check units. `None` if one of them
/// has no twin.
///
/// `cargo test` uses every binary whose required features are enabled, and
/// `check --all-targets` checks exactly those; if this graph has fewer (say
/// `check --tests`), the twin's `-C metadata` won't match anything on disk
/// and nothing is reused.
fn bin_deps(
    bcx: &BuildContext<'_, '_>,
    interner: &UnitInterner,
    unit: &Unit,
    memo: &mut HashMap<Unit, Option<Unit>>,
    extra: &mut HashMap<Unit, Vec<UnitDep>>,
) -> Option<Vec<UnitDep>> {
    let mut bins: Vec<&Unit> = bcx
        .unit_graph
        .keys()
        .filter(|u| {
            u.pkg == unit.pkg
                && u.kind == unit.kind
                && u.mode == (CompileMode::Check { test: false })
                && u.target.is_bin()
        })
        .collect();
    bins.sort();
    let mut deps = Vec::new();
    for bin in bins {
        let twin = visit(bcx, interner, bin, memo, extra)?;
        deps.push(UnitDep {
            unit: twin,
            unit_for: UnitFor::new_normal(unit.kind),
            extern_crate_name: bin.target.crate_name().into(),
            dep_name: None,
            public: false,
            noprelude: false,
            nounused: false,
            manifest_deps: Unhashed(None),
        });
    }
    Some(deps)
}

/// The twin of `unit`, if it has one (see [`twins`]).
fn visit(
    bcx: &BuildContext<'_, '_>,
    interner: &UnitInterner,
    unit: &Unit,
    memo: &mut HashMap<Unit, Option<Unit>>,
    extra: &mut HashMap<Unit, Vec<UnitDep>>,
) -> Option<Unit> {
    if let Some(twin) = memo.get(unit) {
        return twin.clone();
    }
    // Breaks cycles through `bin_deps` (there are none in a unit graph, but
    // a wrong guess must not recurse forever).
    memo.insert(unit.clone(), None);
    let mut twin = twin_mode(bcx, unit);
    for dep in &bcx.unit_graph[unit] {
        let dep_twin = visit(bcx, interner, &dep.unit, memo, extra);
        if dep.unit.mode.is_check() && dep_twin.is_none() {
            twin = None;
        }
    }
    let mut extra_deps = None;
    if twin.is_some() && unit.target.is_test() {
        extra_deps = bin_deps(bcx, interner, unit, memo, extra);
        if extra_deps.is_none() {
            twin = None;
        }
    }
    let twin = twin.map(|mode| {
        interner.intern(
            &unit.pkg,
            &unit.target,
            unit.profile.clone(),
            unit.kind,
            mode,
            unit.features.clone(),
            unit.rustflags.clone(),
            unit.rustdocflags.clone(),
            unit.links_overrides.clone(),
            unit.is_std,
            unit.dep_hash,
            unit.artifact,
            unit.artifact_target_for_features,
            unit.skip_non_compile_time_dep,
        )
    });
    if let (Some(twin), Some(deps)) = (&twin, extra_deps) {
        extra.insert(twin.clone(), deps);
    }
    memo.insert(unit.clone(), twin.clone());
    twin
}

/// Every unit of the graph that has a twin, and its twin. A unit only has a
/// twin if every check unit it depends on has one too, as a build unit can't
/// depend on a check unit.
fn twins(bcx: &BuildContext<'_, '_>, interner: &UnitInterner) -> Twins {
    let mut memo = HashMap::default();
    let mut extra_deps = HashMap::default();
    let mut units: Vec<&Unit> = bcx.unit_graph.keys().collect();
    units.sort();
    for unit in units {
        visit(bcx, interner, unit, &mut memo, &mut extra_deps);
    }
    Twins {
        of: memo
            .into_iter()
            .filter_map(|(unit, twin)| Some((unit, twin?)))
            .collect(),
        extra_deps,
    }
}

/// `graph` with units replaced according to `map`, keeping only what is
/// reachable from `roots` (and `extra_roots`, the doc-scrape units).
fn substitute(
    graph: &UnitGraph,
    roots: &[Unit],
    extra_roots: &[Unit],
    map: &HashMap<Unit, Unit>,
    extra_deps: &HashMap<Unit, Vec<UnitDep>>,
) -> (Vec<Unit>, UnitGraph) {
    let mapped = |u: &Unit| map.get(u).unwrap_or(u).clone();
    // The twin of a unit has the deps of the unit, mapped.
    let original_of: HashMap<Unit, Unit> =
        map.iter().map(|(u, t)| (t.clone(), u.clone())).collect();
    let new_roots: Vec<Unit> = roots.iter().map(mapped).collect();
    let mut out = UnitGraph::default();
    let mut queue: VecDeque<Unit> = new_roots.iter().chain(extra_roots).cloned().collect();
    while let Some(unit) = queue.pop_front() {
        if out.contains_key(&unit) {
            continue;
        }
        // A twin that is in the graph already (built by this command anyway)
        // keeps its own dependencies.
        let source = if graph.contains_key(&unit) {
            &unit
        } else {
            &original_of[&unit]
        };
        let mut deps: Vec<UnitDep> = graph[source]
            .iter()
            .map(|dep| {
                let mut dep = dep.clone();
                dep.unit = mapped(&dep.unit);
                dep
            })
            .collect();
        if source != &unit {
            deps.extend(extra_deps.get(&unit).into_iter().flatten().cloned());
        }
        queue.extend(deps.iter().map(|d| d.unit.clone()));
        out.insert(unit, deps);
    }
    (new_roots, out)
}

/// Gives units new to the graph an index (for timings and build logs).
fn index_new_units(bcx: &mut BuildContext<'_, '_>) {
    let mut next = bcx
        .unit_to_index
        .values()
        .map(|i| i.0 + 1)
        .max()
        .unwrap_or(0);
    let mut new: Vec<Unit> = bcx
        .unit_graph
        .keys()
        .filter(|u| !bcx.unit_to_index.contains_key(*u))
        .cloned()
        .collect();
    new.sort();
    for unit in new {
        bcx.unit_to_index.insert(unit, UnitIndex(next));
        next += 1;
    }
}

/// Decides which check units of `bcx` to replace by fresh build units, and
/// replaces them. Returns `None` if nothing was replaced (`bcx` is then as it
/// was).
pub fn plan(bcx: &mut BuildContext<'_, '_>, interner: &UnitInterner) -> CargoResult<Option<Plan>> {
    if !applies(bcx)? {
        return Ok(None);
    }
    let Twins {
        of: twins,
        extra_deps,
    } = twins(bcx, interner);
    if twins.is_empty() {
        return Ok(None);
    }
    // Reuse has to be strictly cheaper than the original graph (see below),
    // so if that compiles nothing, there is nothing to find out: skip the
    // probe, which costs a fingerprint pass over the twins.
    let original_cost = match cost(bcx) {
        Ok((0, 0)) => return Ok(None),
        Ok(original) => original,
        Err(e) => {
            debug!("cross-command: can't price the original graph: {e:?}");
            return Ok(None);
        }
    };
    let original_roots = bcx.roots.clone();
    let original_graph = bcx.unit_graph.clone();
    let scrape = bcx.scrape_units.clone();

    // The graph as if every twin were fresh: what `cargo build` would build.
    let (roots, graph) = substitute(
        &original_graph,
        &original_roots,
        &scrape,
        &twins,
        &extra_deps,
    );
    bcx.roots = roots;
    bcx.unit_graph = graph;
    index_new_units(bcx);

    // Twins this command builds anyway (say, a library that an artifact
    // dependency needs as a build unit) are always used: that doesn't depend
    // on what is on disk, so the plan is the same in every run.
    let in_graph: HashSet<Unit> = twins
        .values()
        .filter(|t| original_graph.contains_key(*t))
        .cloned()
        .collect();
    let fresh = match probe(bcx, &twins, &in_graph) {
        Ok(fresh) => fresh,
        Err(e) => {
            debug!("cross-command probe failed: {e:?}");
            HashSet::default()
        }
    };
    let chosen: HashMap<Unit, Unit> = twins
        .into_iter()
        .filter(|(_, twin)| fresh.contains(twin) || in_graph.contains(twin))
        .collect();
    if chosen.is_empty() {
        bcx.roots = original_roots;
        bcx.unit_graph = original_graph;
        return Ok(None);
    }
    debug!("cross-command: reusing {} units", chosen.len());
    let (roots, graph) = substitute(
        &original_graph,
        &original_roots,
        &scrape,
        &chosen,
        &extra_deps,
    );
    bcx.roots = roots;
    bcx.unit_graph = graph;

    // Reusing can still cost more than it saves: the check units that depend
    // on reused units are other units than the ones that depend on check
    // units, with their own incremental state. Say `clippy` ran before the
    // first `build`: afterwards, clippy on the workspace members against the
    // build units would start from scratch, while against the check units it
    // is incremental. So reuse only if that compiles fewer units that were
    // never built, then fewer units overall, than the original graph; on a
    // tie, keep the original.
    let reuse_is_cheaper = match cost(bcx) {
        Ok((0, 0)) => true,
        Ok(reuse) => {
            debug!("cross-command: (new, dirty) units {reuse:?} reusing, {original_cost:?} not");
            original_cost > reuse
        }
        Err(e) => {
            debug!("cross-command: can't compare plans: {e:?}");
            false
        }
    };
    if !reuse_is_cheaper {
        bcx.roots = original_roots;
        bcx.unit_graph = original_graph;
        return Ok(None);
    }

    // Only the reused twins stand in for check units; those in the graph
    // already are ordinary units of this command.
    let substitutes: HashMap<Unit, Unit> = chosen
        .into_iter()
        .filter(|(_, t)| !in_graph.contains(t))
        .map(|(u, t)| (t, u))
        .collect();
    log_new_units(bcx, &substitutes);
    Ok(Some(Plan {
        substitutes,
        original_roots,
        original_graph,
    }))
}

/// Tells the build log (`cargo report`) about the twins, as `create_bcx` does
/// for the units it made.
fn log_new_units(bcx: &BuildContext<'_, '_>, substitutes: &HashMap<Unit, Unit>) {
    let Some(logger) = bcx.logger else {
        return;
    };
    let mut twins: Vec<&Unit> = substitutes.keys().collect();
    twins.sort();
    for twin in twins {
        let dependencies = bcx.unit_graph[twin]
            .iter()
            .filter_map(|dep| bcx.unit_to_index.get(&dep.unit).copied())
            .collect();
        logger.log(LogMessage::UnitRegistered {
            package_id: twin.pkg.package_id().to_spec(),
            target: (&twin.target).into(),
            mode: twin.mode,
            platform: bcx.target_data.short_name(&twin.kind).to_owned(),
            index: bcx.unit_to_index[twin],
            features: twin
                .features
                .iter()
                .map(|s| s.as_str().to_owned())
                .collect(),
            requested: bcx.roots.contains(twin),
            dependencies,
        });
    }
}

/// A [`BuildRunner`] that only computes fingerprints (see [`probe`]).
fn probe_runner<'a, 'gctx>(
    bcx: &'a BuildContext<'a, 'gctx>,
) -> CargoResult<BuildRunner<'a, 'gctx>> {
    let mut runner = BuildRunner::new(bcx)?;
    runner.fork_probe = true;
    runner.lto = lto::generate(bcx)?;
    runner.prepare_units()?;
    Ok(runner)
}

/// What compiling `bcx` as it is would cost: how many of its check and doc
/// units were never built, and how many are not fresh.
fn cost(bcx: &BuildContext<'_, '_>) -> CargoResult<(usize, usize)> {
    let mut runner = probe_runner(bcx)?;
    custom_build::build_map(&mut runner)?;
    let mut units: Vec<&Unit> = bcx
        .unit_graph
        .keys()
        .filter(|u| u.mode.is_check() || u.mode.is_doc())
        .collect();
    units.sort();
    let (mut new, mut dirty) = (0, 0);
    for unit in units {
        if !runner.files().fingerprint_file_path(unit, "").exists() {
            new += 1;
            dirty += 1;
        } else if !fingerprint::is_up_to_date(&mut runner, unit)? {
            dirty += 1;
        }
    }
    Ok((new, dirty))
}

/// The twins that are fresh, along with every twin they depend on.
///
/// Nothing is locked here, so another process may be writing what this reads;
/// the real run checks again under its locks ([`verify`]).
fn probe(
    bcx: &BuildContext<'_, '_>,
    twins: &HashMap<Unit, Unit>,
    in_graph: &HashSet<Unit>,
) -> CargoResult<HashSet<Unit>> {
    let twin_set: HashSet<&Unit> = twins.values().filter(|t| !in_graph.contains(*t)).collect();
    let mut runner = probe_runner(bcx)?;
    // A twin that was never built has no fingerprint; most commands that
    // don't follow a build stop here.
    let built: HashSet<&Unit> = twin_set
        .iter()
        .copied()
        .filter(|t| runner.files().fingerprint_file_path(t, "").exists())
        .collect();
    let closed = |set: &HashSet<&Unit>, unit: &Unit| {
        bcx.unit_graph[unit]
            .iter()
            .all(|d| !twin_set.contains(&d.unit) || set.contains(&d.unit))
    };
    let mut candidates: Vec<&Unit> = built
        .iter()
        .copied()
        .filter(|t| closed(&built, t))
        .collect();
    if candidates.is_empty() {
        return Ok(HashSet::default());
    }
    candidates.sort();
    custom_build::build_map(&mut runner)?;
    let mut fresh: HashSet<&Unit> = HashSet::default();
    for twin in candidates {
        if fingerprint::is_up_to_date(&mut runner, twin)? {
            fresh.insert(twin);
        }
    }
    // A fresh unit's fingerprint covers its dependencies, so this only drops
    // something if the probe raced with another process.
    loop {
        let before = fresh.len();
        let keep: HashSet<&Unit> = fresh
            .iter()
            .copied()
            .filter(|t| closed(&fresh, t))
            .collect();
        fresh = keep;
        if fresh.len() == before {
            break;
        }
    }
    Ok(fresh.into_iter().cloned().collect())
}

/// A [`BuildRunner`] for `bcx`, which knows about the substitutions of `plan`.
pub fn runner<'a, 'gctx>(
    bcx: &'a BuildContext<'a, 'gctx>,
    plan: Option<&Plan>,
) -> CargoResult<BuildRunner<'a, 'gctx>> {
    let mut runner = BuildRunner::new(bcx)?;
    if let Some(plan) = plan {
        runner.substitutes = plan.substitutes.clone();
    }
    Ok(runner)
}

/// In the real run, once every unit is locked: fails with [`Fallback`] if a
/// substituted twin isn't fresh after all.
pub fn verify(build_runner: &mut BuildRunner<'_, '_>) -> CargoResult<()> {
    let mut twins: Vec<Unit> = build_runner.substitutes.keys().cloned().collect();
    twins.sort();
    // Lets the testsuite exercise the fallback, which otherwise needs a file
    // to change between planning and locking.
    if build_runner
        .bcx
        .gctx
        .get_env("__CARGO_TEST_FORK_CROSS_COMMAND_FALLBACK")
        .is_ok()
        && let Some(twin) = twins.first()
    {
        return Err(anyhow::Error::new(Fallback(twin.pkg.name().to_string())));
    }
    for twin in twins {
        if !fingerprint::is_up_to_date(build_runner, &twin)? {
            return Err(anyhow::Error::new(Fallback(twin.pkg.name().to_string())));
        }
    }
    Ok(())
}
