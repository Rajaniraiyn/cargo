//! Lets `cargo check` use the dependencies that `cargo build` compiled.
//!
//! Upstream compiles every dependency once with and once without code generation, as different
//! units. But a library contains everything that is needed to check the crates that use it.
//!
//! The [`ActionCache`](super::action_cache::ActionCache) stores which packages it has libraries
//! for. `cargo check` and `cargo clippy` then depend on these as `cargo build` does, see
//! [`BuiltPackages::load`], and get them from there. All other packages are only checked, as
//! usual, so nothing gets slower for those who never build.
//!
//! This is only about packages from registries and git. Whether they compile doesn't depend on
//! what is being worked on. A package that depends on a workspace member or another path, which
//! `[patch]` can cause, isn't included, because there would be two forms of that dependency.

use std::path::{Path, PathBuf};

use cargo_util::collections::{HashMap, HashSet};

use crate::compiler::layout::SharedStorageLayout;
use crate::compiler::{CompileKind, CompileMode, RustcTargetData, Unit, UserIntent};
use crate::resolver::Resolve;
use crate::resolver::features::{FeaturesFor, ResolvedFeatures};
use crate::util::hex::short_hash;
use crate::util::interning::InternedString;
use crate::util::{GlobalContext, fork};
use crate::workspace::PackageId;
use crate::workspace::profiles::{Profile, Profiles, UnitFor};

/// Whether the library of a package can be shared, for all that were compiled on this machine.
/// See [`key`].
pub type Libraries = HashMap<String, bool>;

/// Dependencies that were already built.
#[derive(Default)]
pub struct BuiltPackages(HashSet<PackageId>);

impl BuiltPackages {
    pub fn load(
        gctx: &GlobalContext,
        intent: UserIntent,
        kinds: &[CompileKind],
        profiles: &Profiles,
        target_data: &RustcTargetData<'_>,
        resolve: &Resolve,
        resolved_features: &ResolvedFeatures,
        unused_default: &HashSet<PackageId>,
    ) -> BuiltPackages {
        if !matches!(intent, UserIntent::Check { .. } | UserIntent::Doc { .. })
            || !fork::enabled(gctx, "shared-units")
        {
            return BuiltPackages::default();
        }
        let Some(storage) = gctx.shared_storage_dir() else {
            return BuiltPackages::default();
        };
        let libraries = read(&path(&SharedStorageLayout::new(&storage)));
        if libraries.is_empty() {
            return BuiltPackages::default();
        }
        let mut built = Vec::new();
        // Whether something can't be used, or depends on something that can't.
        let mut unusable = HashMap::default();
        for id in resolve.iter() {
            let source = id.source_id();
            if !(source.is_registry() || source.is_git()) {
                unusable.insert(id, true);
                continue;
            }
            let normal = FeaturesFor::NormalOrDev;
            // Not all packages are used on this target.
            let Some(mut features) = resolved_features.activated_features_unverified(id, normal)
            else {
                continue;
            };
            if unused_default.contains(&id) {
                features.retain(|feature| feature.as_str() != "default");
            }
            let library = |kind: &CompileKind| {
                let unit_for = UnitFor::new_normal(*kind);
                let profile = profiles.get_profile(id, None, false, false, unit_for, *kind);
                let rustflags = &target_data.info(*kind).rustflags;
                let rustc = &target_data.rustc.verbose_version;
                libraries.get(&key(id, &features, &profile, *kind, rustflags, rustc))
            };
            if kinds.iter().any(|kind| library(kind) == Some(&false)) {
                unusable.insert(id, true);
            } else if kinds.iter().all(|kind| library(kind) == Some(&true)) {
                built.push(id);
            }
        }
        let mut packages = HashSet::default();
        for id in built {
            if !is_unusable(id, resolve, &mut unusable) {
                add_with_dependencies(id, resolve, &mut packages);
            }
        }
        BuiltPackages(packages)
    }

    /// Replaces the `mode` for a dependency on `id` if it was built.
    pub fn mode(&self, id: PackageId, mode: CompileMode) -> CompileMode {
        if mode == (CompileMode::Check { test: false }) && self.0.contains(&id) {
            CompileMode::Build
        } else {
            mode
        }
    }
}

/// Identifies the library that `unit` creates. `None` if it isn't one that could be checked.
pub fn library_key(unit: &Unit, rustc: &str) -> Option<String> {
    (unit.mode == CompileMode::Build && unit.target.is_linkable() && !unit.target.for_host()).then(
        || {
            key(
                unit.pkg.package_id(),
                &unit.features,
                &unit.profile,
                unit.kind,
                &unit.rustflags,
                rustc,
            )
        },
    )
}

/// Doesn't have to be exact. If something is missing here, then a dependency is compiled where
/// checking it would have been enough.
fn key(
    id: PackageId,
    features: &[InternedString],
    profile: &Profile,
    kind: CompileKind,
    rustflags: &[String],
    rustc: &str,
) -> String {
    short_hash(&(id, features, profile, kind, rustflags, rustc))
}

/// Adds to what is stored about libraries.
pub fn remember(storage: &SharedStorageLayout, new: Libraries) {
    if new.is_empty() {
        return;
    }
    let path = path(storage);
    let mut libraries = read(&path);
    if new
        .iter()
        .all(|(key, value)| libraries.get(key) == Some(value))
    {
        return;
    }
    libraries.extend(new);
    // Whatever another Cargo writes at the same time is lost, then more is only checked.
    fork::write_json(&path, &libraries);
}

/// Where this is stored. It has to be deleted when libraries are.
pub fn path(storage: &SharedStorageLayout) -> PathBuf {
    storage.actions.with_file_name("libraries.json")
}

fn read(path: &Path) -> Libraries {
    fork::read_json(path).unwrap_or_default()
}

fn is_unusable(id: PackageId, resolve: &Resolve, known: &mut HashMap<PackageId, bool>) -> bool {
    if let Some(result) = known.get(&id) {
        return *result;
    }
    // Dependencies can only be circular through the dev-dependencies of workspace members.
    known.insert(id, false);
    let result = resolve
        .deps(id)
        .any(|(dep, _)| is_unusable(dep, resolve, known));
    known.insert(id, result);
    result
}

/// A dependency must not be used in both forms, as the types in them would be different ones.
/// `id` can have new dependencies since it was built, so these are built as well.
fn add_with_dependencies(id: PackageId, resolve: &Resolve, built: &mut HashSet<PackageId>) {
    if built.insert(id) {
        for (dep, _) in resolve.deps(id) {
            add_with_dependencies(dep, resolve, built);
        }
    }
}
