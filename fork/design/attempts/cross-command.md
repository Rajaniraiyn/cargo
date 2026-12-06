# Attempts: `cross-command-reuse`

Goal: `build`, `check`, `clippy`, `test`, `doc`, `run` and rust-analyzer's
flycheck, run in one workspace in any order (or at once), don't compile the
same crate twice when one compilation would serve both, and don't invalidate
each other.

## The reuse matrix (2026-12-06, stock mode, measured)

Measured with `fork/bench`-style scripts: fresh target dir, command A, then
command B with `-v` and `CARGO_LOG=cargo::compiler::fingerprint=info`;
"calls" counts rustc/rustdoc/clippy-driver invocations of B. The fork binary
in `CARGO_FORK_MODE=stock` (the same as upstream here), `-j4`, rustc 1.100.1,
Linux btrfs. ripgrep 16.0.0 (pairs from clean); cargo at
`17f7fa48a` (one sequence in one target dir).

### ripgrep

| A → B | B calls | B time | what B compiles, and why |
|---|---|---|---|
| build → check | 37 | 4.0 s | every lib and the bin again as *check* units: `-C metadata` hashes the mode (`Check` vs `Build`), so every unit is new |
| check → build | 37 | 10.5 s | every unit as a *build* unit, same reason; can't be avoided (see below) |
| check → clippy | 10 | 2.4 s | the 9 workspace members and `ripgrep`'s build script: `RUSTC_WORKSPACE_WRAPPER` is hashed into members' metadata. Dependencies shared (fresh) |
| clippy → check | 10 | 2.7 s | the same members, as plain check units. Neither invalidates the other: both sets stay on disk |
| clippy → clippy | 0 | 0.7 s | — |
| build → test --no-run | 9 | 15.8 s | new units only: dev-dependencies (`serde_derive`, `syn`, …) and the test harnesses. Dependencies shared (no feature change in ripgrep) |
| test --no-run → build | 0 | 0.1 s | — |
| build → doc --no-deps | 37 | 9.0 s | `doc` depends on *check* units of every dependency (`check_or_build_mode`), so the same 36 check units as build → check, plus rustdoc |
| check → doc --no-deps | 1 | 0.7 s | only rustdoc: doc's dependency units are check's |
| build → build --release | 51 | 51.8 s | everything, including build scripts and proc macros (below) |
| build → run | 0 | 0.2 s | — |
| build → RA flycheck¹ | 76 | 12.1 s | all check units of the workspace (`--workspace` adds `grep-pcre2`, `pcre2-sys`, …) and `--all-targets` test/bench units |
| check → RA flycheck¹ | 39 | 8.3 s | only what `--workspace --all-targets` adds: member test units, `pcre2-sys` and its host build-deps, dev-deps |
| RA flycheck¹ → check | 0 | 0.1 s | — |
| RA flycheck¹ → build | 37 | 12.9 s | as check → build |
| test --no-run → RA flycheck¹ | 69 | 9.5 s | as build → RA |

¹ `check --workspace --all-targets --keep-going --message-format=json`.
`globset`'s bench needs nightly, so this command fails on stable, after
compiling everything else.

### cargo (one sequence, each step after all the previous ones)

| step | calls | time | what it compiles |
|---|---|---|---|
| build | 339 | 122 s | — |
| → check | 300 | 60 s | every library and binary as a check unit (258), **and 29 host units again** ("Compiling": proc macros like `async-trait`, `color-print-proc-macro`, build scripts and their dependencies): see "host units" below |
| → build | 0 | 0.6 s | — |
| → test --no-run | 25 | 53 s | **feature unification**: dev-dependencies turn on features of `gix`, `gix-protocol`, `gix-transport`, `gix-revision`, `annotate-snippets`, `cargo-util-config`, `cargo-util-terminal`, …; those crates and everything above them (the whole `cargo` lib) are compiled a second time with the other feature set. `build` afterwards is fresh: both sets coexist |
| → build | 0 | 0.7 s | — |
| → check | 0 | 0.2 s | (check units exist from step 2) |
| → clippy | 13 | 10.6 s | the 11 members (wrapper in metadata) and 2 member build scripts |
| → check | 0 | 0.2 s | clippy didn't invalidate check |
| → doc --no-deps | 1 | 2.7 s | only rustdoc |

### Root causes

- **Mode in `-C metadata`** (`compute_metadata` hashes `unit.mode`), and in
  the fingerprint's `profile` hash. `build`, `check` and `test` units of the
  same crate are distinct units. That is required where the artifacts differ
  (a check rmeta has no MIR for generic/inline functions and no object code,
  so `build` can't use it), but `check` could use a `build` unit's metadata.
- **`RUSTC_WORKSPACE_WRAPPER`** is hashed into members' metadata, so clippy
  and check keep separate member units. They don't invalidate each other, and
  dependencies are shared; that's the right behaviour (clippy must run on
  members).
- **Features.** Feature unification depends on the selected packages and
  targets: `test` and `--all-targets` add dev-dependencies, `--workspace` adds
  members. Different features → different units. Coexisting, not thrashing,
  but compiled twice (cargo: the whole `cargo` lib).
- **Profile for host units.** dev and release build scripts and proc macros
  differ in `debug_assertions` and `overflow_checks` (`build-override`
  inherits them from the profile), and build scripts see a different
  `PROFILE`, `OPT_LEVEL` and `DEBUG`. The profile name is also hashed.
- **Host-unit debuginfo depends on the mode.** `rebuild_unit_graph_shared`
  weakens a build dependency's (deferred) debuginfo to none, and then strips
  it, unless the same unit is also a runtime unit, so that the two can be
  shared. It looks for a runtime unit *of the same mode* (`Build`). Under
  `cargo build` many host dependencies of cargo (`proc-macro2`, `memchr`, …)
  are also runtime build units and keep `debuginfo=2`, so the proc macros
  depending on them keep `strip=none`; under `cargo check` the runtime
  counterparts are check units, nothing matches, everything is weakened and
  stripped. Result: 29 host units on cargo (0 on ripgrep, whose host deps
  aren't runtime deps) are different units under build and check, and each
  command recompiles them after the other.
- **RUSTFLAGS** go into `unit_id` (and the fingerprint), not `-C metadata`;
  identical across these commands unless the user changes them.
- Between dev `build`, `check`, `test` and `clippy`, build scripts and proc
  macros are already shared (they are `Build` units in every mode), unless
  features differ.

## Check uses build units' metadata (2026-12-06, branch `dev/cross-command`, adopted)

Status: adopted

- **Idea:** an rlib holds the crate's full metadata, a superset of a check
  rmeta. So `check` can type-check against the build units of its
  dependencies, and a check unit whose build unit is fresh needs no work at
  all (its diagnostics are replayed from the build's cache, as for any fresh
  unit). See the module docs of `src/compiler/cross_command.rs`. In short:
  derive each check unit's *twin* (same unit, mode `Build`, or `Test` for
  lib/bin unit tests); probe the twins' freshness without side effects;
  replace check units whose twin is fresh (and whose twin's dependencies are);
  re-verify under the unit locks and fall back to the original graph if a twin
  went stale in between; never uplift a twin or report it differently from a
  check unit in JSON.
- **Why it's sound:** a twin is used only when its fingerprint is fresh, and
  the fingerprint covers profile, features, flags, rustc, dependencies and
  sources. A wrongly derived twin (e.g. `build` resolved different features)
  simply has no fingerprint on disk. A twin is never *built* in place of a
  check unit: code generation can fail where checking doesn't
  (post-monomorphization errors), which would break policy item 2; hence the
  re-verification and fallback. Check units compiled against twins get their
  own `-C metadata` (their dependencies' metadata differs), so they never
  overwrite plain check units.
- **SVH / crate hash:** not a problem. rustc records each dependency's SVH
  in the dependent's metadata and finds transitive dependencies by SVH in
  `-L dependency=` dirs. A check unit compiled against a twin records the
  twin's SVH, and transitive lookups find the twin's rlib/rmeta (same
  directory tree). A graph never mixes the check unit and the twin of one
  crate for the same dependents: the substitution is a function of the unit.
- **Where:** `src/compiler/cross_command.rs` (new);
  `ops/cargo_compile::compile_ws` (plan, fallback loop);
  `BuildRunner::compile` (verify) and two fields;
  `fingerprint::is_up_to_date` (new, side-effect-free); one condition in
  `fingerprint::unit_generations` (the probe must not swap generations);
  `CompilationFiles::uplift_to` (no uplift for twins); `link_targets`
  (artifact message); `compute_metadata_for_doc_units` (a twin counts as the
  check unit whose `-C metadata` rustdoc must use).
- **Result:** see the table at the end.
- **Limits:**
  - Integration tests and benches aren't replaced (under `cargo test` they
    also depend on the package's binaries).
  - Members under `RUSTC_WORKSPACE_WRAPPER` (clippy) aren't replaced.
  - `--release` check after a dev build: different profile, no twin.
  - A check-only workflow pays for the probe: one more `BuildRunner`
    (metadata hashes) and a `stat` per twin fingerprint file; the fingerprints
    are only computed if some twin was built.

## Always reuse when a twin is fresh (2026-12-06, branch `dev/cross-command`, superseded)

Status: superseded by "reuse only when cheaper" below

- **Idea:** the first version replaced every check unit whose twin was
  fresh, unconditionally.
- **Result (ripgrep, `fork/bench` `concurrent`, fork vs fork-stock, 2 runs):**
  cold step 37.9 → 20.8 s (that's `locking`), but "same, after leaf edit"
  2.2 → 3.3 s wall, **4.9 → 12.0 s CPU**; `cross-command` "edit leaf, check"
  0.32 → 1.23 s.
- **Why:** check units that depend on reused build units are *other units*
  (their `-C metadata` hashes their dependencies') than the ones depending on
  check units. In `concurrent`, `check` and `clippy` first ran while the
  build was still going, so they built the plain check family; after the
  edit, the build units were fresh, the plan switched families, and all nine
  clippy members (and `rg`'s check unit) were compiled from scratch instead
  of incrementally. A one-time cost per family switch, but a switch happens
  every time a check-before-build workflow (rust-analyzer!) meets a build.

## Reuse only when cheaper (2026-12-06, branch `dev/cross-command`, adopted)

Status: adopted

- **Idea:** after deciding the twins, compare the two plans by the check and
  doc units each would compile: first those never built (no fingerprint:
  no incremental state either), then all dirty ones. Reuse only if strictly
  cheaper; ties keep the original graph. Skipped (reuse) when the reusing plan
  compiles nothing.
- **Cost:** fingerprint passes (no rustc): the original graph is priced
  first, and if it compiles nothing the probe is skipped (reuse can't be
  strictly cheaper than nothing), so a no-op `check` costs one extra pass.
  Otherwise the twins are probed and the reusing plan priced, two more.
- **Heuristic limits:** counts units, not their size; a unit that has a
  fingerprint but is dirty may still be cheap or expensive to recompile.

## Host units: a runtime check unit counts as a runtime unit (2026-12-06, branch `dev/cross-command`, adopted)

Status: adopted (part of `cross-command-reuse`)

- **Idea:** in `traverse_and_share`, also look for a runtime unit of mode
  `Check { test: false }` when deciding whether a host unit is shared with
  runtime. A check graph then gives host units exactly the profile a build
  graph gives them (checked: the sets of build-mode and build-script units of
  `cargo check` and `cargo build` on cargo are equal, 29 differing before).
- **Cost:** in a check-only workflow, host dependencies that are also runtime
  dependencies get `debuginfo=2` instead of none (codegen of debuginfo for
  e.g. `proc-macro2`, `memchr`); this is what `cargo build` does for them
  anyway. Behaviour unchanged (debuginfo only, and build scripts/proc macros
  become *more* debuggable).
- **Where:** `ops/cargo_compile::{rebuild_unit_graph_shared,
  traverse_and_share}` (one flag threaded through).

## Build uses check units (rejected)

Status: rejected (unsound)

- A check rmeta lacks the MIR of generic and `#[inline]` functions that
  downstream code generation needs, and has no object code. `build` after
  `check` must compile everything. (`-Zalways-encode-mir` would make a check
  rmeta usable as a *pipelining* rmeta, but the object code is still missing.)

## Sharing release and dev host units (rejected)

Status: rejected (changes behaviour)

- dev and release build scripts and proc macros differ in
  `debug_assertions`/`overflow_checks` by default, and build scripts see
  `PROFILE`, `OPT_LEVEL`, `DEBUG` that differ. Sharing would change what
  build scripts and proc macros do (policy items 1 and 2). Only when every
  setting matched (an explicit identical `build-override` in both profiles)
  would the profile *name* be the only difference; rare, not done.

## Feature-unified sharing between build and test (rejected as default; for `unify`)

Status: deferred to the opt-in `unify` preset

- `test` and `--all-targets` add dev-dependencies, which can turn on more
  features of shared dependencies (cargo: `gix`, `annotate-snippets`, …), so
  those crates and everything above them are compiled twice. Building `build`
  with the unified features would change the program's features (policy
  item 1); reusing the test-feature units for `build` likewise. This is what
  the `unify` preset is for.

## rust-analyzer: own build dir vs. sharing (2026-12-06, decided: share)

Status: adopted as guidance; no automatic RA detection

- **Options considered:** (a) detect rust-analyzer and give it its own build
  dir, seeded from the CLI's or shared unit by unit through the per-unit
  locks; (b) keep one build dir and make the CLI and RA reuse each other's
  units.
- **Measured (ripgrep, stock):** RA's flycheck (`check --workspace
  --all-targets`) and the CLI don't invalidate each other: `RA → check` and
  `RA → clippy` compile nothing, `check → RA` only what RA adds. What costs is
  (1) duplicate compiles in different modes (build vs check), now removed by
  `cross-command-reuse` after a build/test, and (2) feature differences from
  `--workspace`/`--all-targets` (dev-dependencies), which are real
  configuration differences.
- **Decision:** (b). A separate dir (RA's own `rust-analyzer.cargo.targetDir`
  setting) can only *add* compiles: everything the CLI built is compiled again
  for RA, and the fork's `locking` already lets RA and the CLI run at once in
  one dir without waiting on each other. Seeding a separate dir would copy the
  units this deviation reuses in place. So the guidance is: leave
  `rust-analyzer.cargo.targetDir` unset; if the CLI mostly runs `cargo test`
  or `cargo build --workspace --all-targets`, flycheck afterwards is (almost)
  free; `rust-analyzer.check.features`/`cargo.features` that differ from the
  CLI's give separate units by necessity.
- **Not verified with rust-analyzer itself** (no RA binary on the test
  machine); its commands were reproduced by hand. RA's build-script pass
  (`--compile-time-deps`, or a `RUSTC_WRAPPER` on older toolchains) only
  builds host units, which are `Build` units in every mode and shared already.
- **Revisit when:** RA sends something that tells cargo it's RA (it doesn't
  today; `job-pool` uses `check --message-format=json` as a hint), or when
  `unify` lands (then RA and CLI could resolve one feature set).

## Results (2026-12-06, branch `dev/cross-command`, Linux btrfs, 16 CPUs, `--jobs 4`)

`fork/bench` `cross-command` scenario, fork vs fork-stock (same binary,
`CARGO_FORK_MODE=stock`). The machine was heavily loaded by other work (load
average 14–21), so wall times are noisy; unit counts (from the step logs) and
bytes written are not.

### cargo (1 run)

| Step | fork wall / CPU / written | fork-stock wall / CPU / written | units compiled (fork / stock) |
|---|---|---|---|
| check after build | 1.9 s / 0.5 s / 0 MB | 113.8 s / 288.6 s / 463 MB | 0 / 288 |
| clippy after check | 16.8 s / 21.1 s / 154 MB | 46.8 s / 46.2 s / 149 MB | 11 / 11 |
| doc --no-deps | 4.3 s / 4.2 s / 42 MB | 16.0 s / 14.6 s / 42 MB | 1 / 1 |
| test --no-run | 264.6 s / 441.2 s / 3.71 GB | 291.2 s / 462.8 s / 3.65 GB | 21 / 21 |
| RA-like `check --all-targets` after test | 7.4 s / 3.2 s / 7 MB | 50.0 s / 63.2 s / 345 MB | 1 / 20 |
| edit leaf, check | 3.95 s / 2.9 s / 6 MB | 0.48 s / 0.47 s / 6 MB | 1 / 1 |
| check after that build | 1.5 s / 0.8 s / 0 MB | 0.25 s / 0.24 s / 0 MB | 0 / 0 |
| target dir after check | 2.80 GB | 3.18 GB | |
| target dir at the end | 6.76 GB | 7.06 GB | |

(The cold `build` step, which this deviation doesn't touch, took 363 s with
the fork and 139 s with stock only because of the load.) "edit leaf, check"
is the one-time cost described under "always reuse": the check unit of the
edited crate was never compiled, because every earlier `check` reused, so it
compiles from scratch instead of incrementally. Afterwards the check units
exist and later edits are incremental again.

### ripgrep (run `rg2`, 2 runs)

| Step | fork | fork-stock |
|---|---|---|
| `warm`: check after build | 0.12 s / 0.09 s CPU / 0 MB | 11.3 s / 23 s CPU / 53 MB |
| `concurrent`: after leaf edit | 2.58 s / 6.1 s CPU | 5.41 s / 5.44 s CPU |
| `cross-command`: check after build | 0.16 s / 0.09 s CPU / 0 MB | 7.36 s / 16.5 s CPU / 53 MB |
| `cross-command`: RA-like after test | 0.22 s | 3.10 s |
| `cross-command`: edit leaf, check | 1.82 s / 1.29 s CPU | 0.48 s / 0.37 s CPU |
| `cross-command`: target after check | 334 MB | 386 MB |

### Overhead

A no-op `check` (all fresh): ripgrep +5 ms (0.035 vs 0.030 s, fork vs
`CARGO_FORK_DISABLE=cross-command-reuse`, 3 runs each); on cargo the noise
from the load (0.33–1.3 s for either) hid it. That was before the original
graph was priced first; since then a no-op `check` skips the probe.

### Matrix after (rustc/rustdoc/clippy-driver calls of the second command)

| Pair | ripgrep stock → fork | cargo stock → fork |
|---|---|---|
| build → check | 37 → 0 | 288 → 0 units |
| build → doc | 37 → 1 | |
| build → clippy | 37 → 10 (members) | |
| test → RA `check --all-targets` | 69 → 31 alone (binary before the host-unit fix); 1 → 0 units in the bench sequence (3.1 → 0.2 s) | 20 → 1 units |
| check → build, test → build, clippy ↔ check | unchanged (already 0 or members only) | unchanged |
| build → build --release | unchanged (rejected) | unchanged |
| build → test | unchanged (features → `unify`) | 21 → 21 |

