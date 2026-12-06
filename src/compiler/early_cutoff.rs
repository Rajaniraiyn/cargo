//! Not recompiling units whose dependencies' outputs didn't change: the
//! fork's `early-cutoff` deviation.
//!
//! Stock Cargo decides freshness from *inputs* before anything runs: once a
//! dependency is dirty, every unit above it is dirty too, and is recompiled
//! even if the dependency's rebuild produced exactly the files it produced
//! before. Build systems with early cutoff (Bazel, Buck2, Shake, Salsa)
//! instead compare a dependency's *outputs*.
//!
//! # What this does
//!
//! A unit is a *candidate* if, while planning, its fingerprint matched and it
//! was dirty only because a dependency was (`StaleDepFingerprint` /
//! `StaleDependency`), and it doesn't link upstream object code: a `check`
//! unit, or a library compiled only as an `rlib`. When the job queue is about
//! to start a candidate, all of its dependencies have finished, and it is
//! turned into a fresh unit if
//!
//! - every file rustc reads from a dependency (the `.rmeta`, or the `rlib` or
//!   proc-macro dylib, exactly the paths `--extern` names; a build script's
//!   `output`) has the same BLAKE3 digest as when the unit was last compiled,
//!   recorded next to its fingerprint in [`RECORD`],
//! - the unit's outputs are the ones the compilation that wrote the record
//!   left (same size, mtime and file identity), so the record describes
//!   them, and
//! - the unit's own inputs (dep-info files and env vars, `rerun-if` items)
//!   are still fresh, checked again now that build scripts have run.
//!
//! A cut-off unit replays its cached diagnostics, writes its fingerprint
//! (with the new generations of its dependencies, fork `content-freshness`)
//! and moves its invocation timestamp to now, so its dependents, and the
//! next build, see it as newer than the rebuilt dependency.
//!
//! # Why this is sound
//!
//! rustc compiling a unit reads its sources (covered by its dep-info), its
//! flags and environment (covered by the fingerprint, which matched), and,
//! from its dependencies, only the files named by `--extern` and the crates
//! those refer to. Every crate a dependency's metadata refers to is recorded
//! there with its SVH, and any change to a crate changes its SVH, so a
//! changed transitive dependency changes the metadata of the direct
//! dependency that refers to it (or that dependency is cut off as well,
//! which by induction means nothing it reads changed). With byte-identical
//! inputs, the compilation would produce what it produced before.
//!
//! What is not covered, and so is never a candidate: units that link
//! (binaries, tests, dylibs, proc macros, build scripts), which read the
//! object code of every transitive dependency; documentation; artifact
//! dependencies; and, for `rlib`s, build scripts that pass native libraries
//! (`rustc-link-lib` and friends), whose files rustc bundles into the rlib
//! without listing them in dep-info.
//!
//! How often this fires, and what was tried to make it fire more often, is
//! in `fork/design/attempts/early-cutoff.md`: rustc's metadata names the
//! SVH, the hash of every source file and the byte offset of every span, so
//! most source edits change the `.rmeta` of the edited crate.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cargo_util::collections::HashMap;
use tracing::debug;

use super::build_runner::BuildRunner;
use super::fingerprint::{DirtyReason, FsStatus};
use super::job_queue::Work;
use super::layout::LockingMode;
use super::unit::Unit;
use super::{FileFlavor, fingerprint, unit_locks};
use crate::util::errors::CargoResult;

/// File in a unit's fingerprint directory listing the digest of every
/// dependency output the unit was last compiled against.
pub const RECORD: &str = "fork-dep-digests";

/// First line of [`RECORD`]; bump when the format or what it covers changes.
const RECORD_VERSION: &str = "early-cutoff v2";

/// Digests of build outputs, computed at most once per file per build.
///
/// Outputs of a unit only change while that unit runs, and a unit's
/// dependencies are always finished (or, when pipelined, their `.rmeta` is)
/// before anyone digests their outputs. The file's size, mtime and identity
/// are part of the key anyway.
#[derive(Default)]
pub struct DigestCache {
    map: Mutex<HashMap<PathBuf, (fingerprint::FileStat, blake3::Hash)>>,
}

impl DigestCache {
    pub fn digest(&self, path: &Path) -> io::Result<blake3::Hash> {
        let stat = fingerprint::FileStat::new(&fs::metadata(path)?);
        if let Some((s, h)) = self.map.lock().unwrap().get(path)
            && *s == stat
        {
            return Ok(*h);
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(fs::File::open(path)?)?;
        let hash = hasher.finalize();
        self.map
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), (stat, hash));
        Ok(hash)
    }
}

/// One dependency output a unit reads.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Input {
    /// How the unit refers to it (`--extern` name and options), so that a
    /// renamed dependency with the same output doesn't look unchanged.
    label: String,
    path: PathBuf,
    /// `path` as written to [`RECORD`].
    name: String,
    /// A build script's `output` that must not pass native libraries (the
    /// unit is an rlib, which bundles them; see the module docs).
    no_native_libs: bool,
}

/// What `early-cutoff` needs to know about one dirty unit.
pub struct Plan {
    inputs: Vec<Input>,
    /// The unit's own outputs. The record ends with their size, mtime and
    /// identity as the compilation that wrote it left them: if anything else
    /// rewrote them since (an older or stock Cargo, this Cargo with the
    /// deviation off, a build of the same unit in another process), the
    /// record no longer describes them and the unit isn't cut off. Without
    /// this, a dependency changing A -> B (unit recompiled against B without
    /// updating the record) -> A would match the record of A.
    outputs: Vec<PathBuf>,
    record: PathBuf,
    cache: Arc<DigestCache>,
}

/// Whether `unit` is the kind of unit that can be cut off: it reads only the
/// metadata of its library dependencies (see the module docs).
fn eligible_unit(unit: &Unit) -> bool {
    let compiles_without_linking = unit.mode.is_check()
        || (unit.mode == super::CompileMode::Build && !unit.requires_upstream_objects());
    compiles_without_linking && !unit.target.is_custom_build() && !unit.artifact.is_true()
}

/// The early-cutoff plan for a dirty unit, if the deviation applies to it.
pub fn plan(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<Option<Plan>> {
    let Some(cache) = build_runner.early_cutoff.clone() else {
        return Ok(None);
    };
    if build_runner.fork_probe
        || build_runner.locking == LockingMode::UpstreamFineGrain
        || !eligible_unit(unit)
    {
        return Ok(None);
    }
    let mut inputs = Vec::new();
    for dep in build_runner.unit_deps(unit) {
        if dep.unit.artifact.is_true() {
            return Ok(None);
        }
        if dep.unit.mode.is_run_custom_build() {
            let Some(deps) = build_runner.build_explicit_deps.get(&dep.unit) else {
                return Ok(None);
            };
            inputs.push(Input {
                label: "build-script-output".to_string(),
                name: String::new(),
                path: build_runner
                    .files()
                    .build_script_run_dir(&dep.unit)
                    .join(&deps.build_script_output),
                no_native_libs: !unit.mode.is_check(),
            });
            continue;
        }
        // Like `extern_args`: rustc reads only libraries' outputs. (Binaries
        // a test depends on reach it as paths in `CARGO_BIN_EXE_*`.)
        if !dep.unit.target.is_linkable() || dep.unit.mode.is_doc() {
            continue;
        }
        let label = format!(
            "extern {} public={} noprelude={} nounused={}",
            dep.extern_crate_name, dep.public, dep.noprelude, dep.nounused
        );
        for path in extern_files(build_runner, unit, &dep.unit)? {
            inputs.push(Input {
                label: label.clone(),
                path,
                name: String::new(),
                no_native_libs: false,
            });
        }
    }
    inputs.sort();
    inputs.dedup();
    // The record names files relative to the build directory: units are
    // seeded into other checkouts (`shared-store`) only if none of their
    // files names a checkout.
    let build_dir = build_runner.bcx.ws.build_dir().into_path_unlocked();
    for input in &mut inputs {
        let rel = input.path.strip_prefix(&build_dir).unwrap_or(&input.path);
        input.name = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
    }
    let outputs = build_runner
        .outputs(unit)?
        .iter()
        .map(|o| o.path.clone())
        .collect();
    Ok(Some(Plan {
        inputs,
        outputs,
        record: build_runner.files().fingerprint_dir(unit).join(RECORD),
        cache,
    }))
}

/// The files of `dep` that rustc reads when compiling `unit`: what
/// [`super::extern_args`] passes with `--extern`.
fn extern_files(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    dep: &Unit,
) -> CargoResult<Vec<PathBuf>> {
    let no_embed_metadata = !build_runner
        .bcx
        .target_data
        .info(unit.kind)
        .should_embed_metadata();
    let outputs = build_runner.outputs(dep)?;
    let rmeta_only = build_runner.only_requires_rmeta(unit, dep) || dep.mode.is_check();
    Ok(outputs
        .iter()
        .filter(|o| {
            if rmeta_only {
                o.flavor == FileFlavor::Rmeta
            } else {
                o.flavor == FileFlavor::Linkable
                    || (no_embed_metadata && o.flavor == FileFlavor::Rmeta)
            }
        })
        .map(|o| o.path.clone())
        .collect())
}

/// Whether a unit dirty for `reason` is a candidate for being cut off:
/// nothing but its dependencies made it dirty. [`DirtyReason`] is the first
/// difference found, and dependencies are compared after everything that is
/// the unit's own (flags, profile, features, rustc, its `local` items), so
/// these reasons mean that all of that matched. The unit's own inputs on
/// disk weren't looked at; the probe checks them.
pub fn is_candidate(reason: &DirtyReason) -> bool {
    matches!(
        reason,
        DirtyReason::UnitDependencyInfoChanged { .. }
            | DirtyReason::FsStatusOutdated(
                FsStatus::StaleDepFingerprint { .. } | FsStatus::StaleDependency { .. }
            )
    )
}

/// Whether a build script's output passes native libraries or linker flags.
fn passes_native_libs(output: &[u8]) -> bool {
    output.split(|&b| b == b'\n').any(|line| {
        let line = line
            .strip_prefix(b"cargo::")
            .or(line.strip_prefix(b"cargo:"));
        line.is_some_and(|l| l.starts_with(b"rustc-link-") || l.starts_with(b"rustc-flags"))
    })
}

impl Plan {
    /// The current contents [`RECORD`] would have, or `None` if an input is
    /// missing or rules out a cutoff.
    fn current_record(&self) -> Option<String> {
        let mut out = format!("{RECORD_VERSION}\n");
        for input in &self.inputs {
            if input.no_native_libs {
                let output = fs::read(&input.path).ok()?;
                if passes_native_libs(&output) {
                    return None;
                }
            }
            let hash = self.cache.digest(&input.path).ok()?;
            writeln!(out, "{} {} {}", hash.to_hex(), input.label, input.name).unwrap();
        }
        Some(out)
    }

    /// The part of [`RECORD`] that names the unit's own outputs as they are
    /// now (see [`Plan::outputs`]). Missing outputs are listed as such.
    fn outputs_record(&self) -> String {
        let mut out = String::new();
        for (i, path) in self.outputs.iter().enumerate() {
            match fs::metadata(path) {
                Ok(meta) => writeln!(out, "output {i} {}", output_stamp(&meta)).unwrap(),
                Err(_) => writeln!(out, "output {i} missing").unwrap(),
            }
        }
        out
    }

    /// Wraps the work that builds the unit so that, once it succeeds, the
    /// digests of what it was compiled against are recorded.
    ///
    /// `before` runs first: for a candidate without per-unit locks, the
    /// generation stash and fingerprint truncation that stock Cargo does
    /// while planning (see [`fingerprint::prepare_target`]).
    pub fn wrap_build(&self, before: Option<Work>, build: Work, lean: bool) -> Work {
        let inputs = self.inputs.clone();
        let outputs = self.outputs.clone();
        let cache = Arc::clone(&self.cache);
        let record = self.record.clone();
        Work::new(move |state| {
            // The dependencies are finished: these are the files rustc reads.
            let plan = Plan {
                inputs,
                outputs,
                record,
                cache,
            };
            let current = plan.current_record();
            if let Some(before) = before {
                before.call(state)?;
            }
            // A record left from an earlier build must not outlive it.
            if plan.record.exists() {
                let _ = fs::remove_file(&plan.record);
            }
            build.call(state)?;
            if let Some(mut current) = current {
                current.push_str(&plan.outputs_record());
                // Only an optimization: failing to record is not an error.
                if let Err(e) =
                    fingerprint::write_maybe_lean(&plan.record, current.as_bytes(), lean)
                {
                    debug!("failed to write {}: {e:#}", plan.record.display());
                }
            }
            Ok(())
        })
    }

    /// The check the job queue runs on a candidate just before starting it:
    /// whether it can be cut off.
    pub fn probe(self) -> Box<dyn FnOnce(&mut BuildRunner<'_, '_>, &Unit) -> bool + Send> {
        Box::new(move |build_runner, unit| {
            let unchanged = match (fs::read_to_string(&self.record), self.current_record()) {
                (Ok(recorded), Some(mut current)) => {
                    current.push_str(&self.outputs_record());
                    recorded == current
                }
                _ => false,
            };
            if !unchanged {
                debug!("early cutoff: inputs of {} changed", unit.pkg);
                return false;
            }
            match fingerprint::own_inputs_fresh(build_runner, unit) {
                Ok(fresh) => {
                    debug!(
                        "early cutoff: dependencies of {} unchanged, own inputs fresh: {fresh}",
                        unit.pkg
                    );
                    fresh
                }
                Err(e) => {
                    debug!("early cutoff: can't check inputs of {}: {e:#}", unit.pkg);
                    false
                }
            }
        })
    }
}

/// Size, mtime and file identity of one of a unit's outputs. rustc writes
/// each output anew (to a temporary file it renames into place), so any
/// rebuild changes the identity, the mtime or both. Hard-linking (uplifts,
/// `shared-store`) changes neither. The change time is left out because it
/// does change when a hard link is added.
fn output_stamp(meta: &fs::Metadata) -> String {
    let mtime = filetime::FileTime::from_last_modification_time(meta);
    let stamp = format!(
        "{} {}.{:09}",
        meta.len(),
        mtime.unix_seconds(),
        mtime.nanoseconds()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{stamp} {} {}", meta.dev(), meta.ino())
    }
    // Untested: without a stable file id in std, size and mtime alone.
    #[cfg(not(unix))]
    stamp
}

/// Work done instead of compiling a unit that was cut off, after it has
/// replayed its diagnostics and uplifted its artifacts like a fresh unit:
/// see [`fingerprint::cutoff_bookkeeping`]. Only bookkeeping for the next
/// build, so failing never fails this one.
pub fn finish_cutoff(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Work {
    let bookkeeping = fingerprint::cutoff_bookkeeping(build_runner, unit);
    Work::new(move |_| {
        if let Err(e) = bookkeeping() {
            debug!("early cutoff: bookkeeping failed: {e:#}");
        }
        Ok(())
    })
}

/// Fork `locking`: a dirty unit isn't locked once planned (see
/// [`unit_locks::UnitLocks::record_dirty`]), so before it is cut off, the
/// probe claims it exclusively, and only if nobody touched it since
/// planning; the cut-off work then gives it back as a fresh unit holds it.
pub fn with_claim(
    locks: Arc<unit_locks::UnitLocks>,
    path: PathBuf,
    stamp: Vec<u8>,
    probe: Box<dyn FnOnce(&mut BuildRunner<'_, '_>, &Unit) -> bool + Send>,
    fresh: Work,
) -> (
    Box<dyn FnOnce(&mut BuildRunner<'_, '_>, &Unit) -> bool + Send>,
    Work,
) {
    let claim_locks = Arc::clone(&locks);
    let claim_path = path.clone();
    let probe = Box::new(move |build_runner: &mut BuildRunner<'_, '_>, unit: &Unit| {
        match claim_locks.try_claim(&claim_path, &stamp) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(e) => {
                debug!("early cutoff: can't claim {}: {e:#}", unit.pkg);
                return false;
            }
        }
        if probe(build_runner, unit) {
            return true;
        }
        if let Err(e) = claim_locks.abandon_claim(&claim_path) {
            debug!("early cutoff: can't release {}: {e:#}", unit.pkg);
        }
        false
    });
    let fresh = fresh.then(Work::new(move |_| locks.release_claim(&path)));
    (probe, fresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_lib_directives() {
        assert!(passes_native_libs(
            b"cargo:rustc-cfg=x\ncargo:rustc-link-lib=z\n"
        ));
        assert!(passes_native_libs(b"cargo::rustc-link-search=native=/x"));
        assert!(passes_native_libs(b"cargo:rustc-flags=-l z"));
        assert!(!passes_native_libs(
            b"cargo:rustc-cfg=x\ncargo:rustc-env=A=b\nnoise\n"
        ));
        assert!(!passes_native_libs(b""));
    }
}
