//! This fork's deviations from stock Cargo, and which of them are on.
//!
//! Every behaviour that differs from stock Cargo is a [`Deviation`]. A deviation
//! is either on by default (users can opt out) or opt-in. `fork.mode = "stock"`
//! turns all of them off, and must then behave byte-for-byte like stock Cargo.
//!
//! Code that implements a deviation checks it with
//! [`GlobalContext::fork`](crate::GlobalContext::fork):
//!
//! ```ignore
//! if gctx.fork()?.is_enabled(Deviation::LeanWrites) { ... }
//! ```
//!
//! Configuration (`.cargo/config.toml`, or `CARGO_FORK_MODE` /
//! `CARGO_FORK_ENABLE` / `CARGO_FORK_DISABLE`, comma- or space-separated):
//!
//! ```toml
//! [fork]
//! mode = "default"            # or "stock"
//! disable = ["shared-store"]  # opt out of default deviations
//! enable = ["fast-deps"]      # opt in to opt-in deviations
//! ```
//!
//! The policy and the full registry are in `fork/design/deviations.md`.

use std::collections::BTreeSet;
use std::fmt;

use crate::GlobalContext;
use crate::context::CargoForkConfig;
use crate::util::errors::CargoResult;

/// Whether a deviation is on unless the user opts out, or off unless they opt in.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Tier {
    /// On by default; keeps behaviour, debugging and interfaces like stock Cargo.
    Default,
    /// Off by default; may change program behaviour or debugging, or break some builds.
    OptIn,
}

macro_rules! deviations {
    ($($(#[$doc:meta])* $variant:ident = $name:literal, $tier:ident;)*) => {
        /// A behaviour of this fork that differs from stock Cargo.
        #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Deviation {
            $($(#[$doc])* $variant,)*
        }

        impl Deviation {
            /// Every deviation, in registry order.
            pub const ALL: &[Deviation] = &[$(Deviation::$variant,)*];

            /// The name used in `fork.enable` / `fork.disable`.
            pub fn name(self) -> &'static str {
                match self {
                    $(Deviation::$variant => $name,)*
                }
            }

            pub fn tier(self) -> Tier {
                match self {
                    $(Deviation::$variant => Tier::$tier,)*
                }
            }
        }
    };
}

deviations! {
    /// One machine-wide, memory-aware job pool shared by every cargo process.
    JobPool = "job-pool", Default;
    /// Longest-remaining-path scheduling from recorded unit timings.
    Scheduling = "scheduling", Default;
    /// Deadlock-free per-unit locks; `check` never waits on `build`.
    Locking = "locking", Default;
    /// Freshness by content hash with a stat cache instead of mtimes.
    ContentFreshness = "content-freshness", Default;
    /// Don't rebuild dependents whose dependency's metadata is unchanged.
    EarlyCutoff = "early-cutoff", Default;
    /// A machine-wide content-addressed store of build units.
    SharedStore = "shared-store", Default;
    /// Remap paths in artifacts so units are identical across checkouts.
    PortablePaths = "portable-paths", Default;
    /// Intermediates live outside the worktree by default.
    BuildDir = "build-dir", Default;
    /// Don't rewrite unchanged files or mtimes; prefer reflinks over copies.
    LeanWrites = "lean-writes", Default;
    /// Don't embed crate metadata in rlibs (`-Cembed-metadata=no`).
    EmbedMetadata = "embed-metadata", Default;
    /// `line-tables-only` debuginfo for dependencies in dev builds.
    NightlyDebuginfo = "nightly-debuginfo", Default;
    /// Overlapped, parallel download, extraction and compilation.
    Fetch = "fetch", Default;
    /// Resolve the real rustc once and cache its probes across workspaces.
    FastRustc = "fast-rustc", Default;
    /// Automatic garbage collection of build dirs and the store within a budget.
    Gc = "gc", Default;
    /// `cargo install` reuses the shared store and builds several crates at once.
    InstallReuse = "install-reuse", Default;
    /// Cache C/C++ objects compiled by build scripts (cc, cmake) across worktrees.
    NativeObjectCache = "native-object-cache", Default;
    /// `check`, `clippy` (dependencies) and `doc` (dependencies) use the
    /// units an earlier `build`/`test` left fresh instead of compiling their own.
    CrossCommandReuse = "cross-command-reuse", Default;

    /// No debuginfo for dependencies.
    LeanDeps = "lean-deps", OptIn;
    /// CI settings: no incremental, no dependency debuginfo, stripped test binaries.
    Ci = "ci", OptIn;
    /// Dependencies at opt-level 1; host-only units stay at opt-level 0.
    FastDeps = "fast-deps", OptIn;
    /// `hint-mostly-unused` for a curated list of very large crates.
    HintUnused = "hint-unused", OptIn;
    /// Cranelift for workspace crates, with an LLVM fallback list.
    CraneliftLocal = "cranelift-local", OptIn;
    /// Workspace-wide feature unification.
    Unify = "unify", OptIn;
    /// Resolver prefers versions already in the graph to compile fewer duplicates.
    DedupeDeps = "dedupe-deps", OptIn;
    /// Dev builds patch changed functions into the existing binary instead of relinking.
    HotPatch = "hot-patch", OptIn;
    /// `portable-paths` also for units with debuginfo: debuggers resolve
    /// workspace sources relative to their working directory.
    PortableDebuginfo = "portable-debuginfo", OptIn;
}

impl Deviation {
    pub fn from_name(name: &str) -> Option<Deviation> {
        Deviation::ALL.iter().copied().find(|d| d.name() == name)
    }
}

impl fmt::Display for Deviation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The deviations in effect for this invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkSettings {
    stock: bool,
    enabled: BTreeSet<Deviation>,
}

impl Default for ForkSettings {
    fn default() -> ForkSettings {
        ForkSettings::resolve(None, &[], &[]).0
    }
}

impl ForkSettings {
    /// Reads the `[fork]` table (and its `CARGO_FORK_*` environment variables).
    pub fn load(gctx: &GlobalContext) -> CargoResult<ForkSettings> {
        let config = gctx.get::<CargoForkConfig>(["fork"])?;
        let list = |l: &Option<crate::context::StringList>| -> Vec<String> {
            l.as_ref()
                .map(|l| {
                    l.as_slice()
                        .iter()
                        .flat_map(|s| s.split(','))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let (settings, warnings) = ForkSettings::resolve(
            config.mode.as_deref(),
            &list(&config.enable),
            &list(&config.disable),
        );
        for warning in warnings {
            gctx.shell().warn(warning)?;
        }
        Ok(settings)
    }

    /// Works out the settings from the raw config values, returning any warnings.
    ///
    /// Unknown names only warn, so a config written for a newer version of the
    /// fork still works with an older one.
    pub fn resolve(
        mode: Option<&str>,
        enable: &[String],
        disable: &[String],
    ) -> (ForkSettings, Vec<String>) {
        let mut warnings = Vec::new();
        let stock = match mode {
            None | Some("default") => false,
            Some("stock") => true,
            Some(other) => {
                warnings.push(format!(
                    "unknown `fork.mode` value `{other}`; expected `default` or `stock`"
                ));
                false
            }
        };
        let mut parse = |names: &[String], key: &str| -> Vec<Deviation> {
            names
                .iter()
                .filter_map(|name| {
                    let d = Deviation::from_name(name);
                    if d.is_none() {
                        warnings.push(format!("unknown deviation `{name}` in `fork.{key}`"));
                    }
                    d
                })
                .collect()
        };
        let enable = parse(enable, "enable");
        let disable = parse(disable, "disable");
        if stock {
            if !enable.is_empty() {
                warnings
                    .push("`fork.enable` is ignored because `fork.mode` is `stock`".to_string());
            }
            return (
                ForkSettings {
                    stock,
                    enabled: BTreeSet::new(),
                },
                warnings,
            );
        }
        let mut enabled: BTreeSet<Deviation> = Deviation::ALL
            .iter()
            .copied()
            .filter(|d| d.tier() == Tier::Default)
            .collect();
        enabled.extend(enable);
        for d in disable {
            enabled.remove(&d); // disabling wins over enabling
        }
        (ForkSettings { stock, enabled }, warnings)
    }

    /// Whether `deviation` is on.
    pub fn is_enabled(&self, deviation: Deviation) -> bool {
        self.enabled.contains(&deviation)
    }

    /// Whether every deviation is off (`fork.mode = "stock"`).
    pub fn is_stock(&self) -> bool {
        self.stock
    }

    /// The deviations that are on.
    pub fn enabled(&self) -> impl Iterator<Item = Deviation> + '_ {
        self.enabled.iter().copied()
    }

    /// A short description of how these settings differ from the defaults, if they do.
    pub fn summary(&self) -> Option<String> {
        if self.stock {
            return Some("stock mode".to_string());
        }
        let default = ForkSettings::default();
        let on: Vec<_> = self
            .enabled
            .difference(&default.enabled)
            .map(|d| format!("+{d}"))
            .collect();
        let off: Vec<_> = default
            .enabled
            .difference(&self.enabled)
            .map(|d| format!("-{d}"))
            .collect();
        let changes: Vec<_> = on.into_iter().chain(off).collect();
        (!changes.is_empty()).then(|| changes.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn names_are_unique_and_round_trip() {
        let mut seen = BTreeSet::new();
        for &d in Deviation::ALL {
            assert!(seen.insert(d.name()), "duplicate name {d}");
            assert_eq!(Deviation::from_name(d.name()), Some(d));
        }
    }

    #[test]
    fn default_mode_enables_default_tier_only() {
        let (s, warnings) = ForkSettings::resolve(None, &[], &[]);
        assert!(warnings.is_empty());
        assert!(!s.is_stock());
        for &d in Deviation::ALL {
            assert_eq!(s.is_enabled(d), d.tier() == Tier::Default, "{d}");
        }
        assert_eq!(s.summary(), None);
    }

    #[test]
    fn stock_mode_disables_everything() {
        let (s, warnings) = ForkSettings::resolve(Some("stock"), &names(&["fast-deps"]), &[]);
        assert!(s.is_stock());
        assert_eq!(s.enabled().count(), 0);
        assert_eq!(warnings.len(), 1);
        assert_eq!(s.summary().as_deref(), Some("stock mode"));
    }

    #[test]
    fn enable_and_disable() {
        let (s, warnings) = ForkSettings::resolve(
            Some("default"),
            &names(&["fast-deps", "lean-deps"]),
            &names(&["shared-store", "lean-deps"]),
        );
        assert!(warnings.is_empty());
        assert!(s.is_enabled(Deviation::FastDeps));
        assert!(!s.is_enabled(Deviation::LeanDeps), "disable wins");
        assert!(!s.is_enabled(Deviation::SharedStore));
        assert!(s.is_enabled(Deviation::JobPool));
        assert_eq!(s.summary().as_deref(), Some("+fast-deps -shared-store"));
    }

    #[test]
    fn unknown_values_warn() {
        let (s, warnings) =
            ForkSettings::resolve(Some("turbo"), &names(&["nope"]), &names(&["also-nope"]));
        assert_eq!(warnings.len(), 3);
        assert_eq!(s, ForkSettings::default());
    }
}
