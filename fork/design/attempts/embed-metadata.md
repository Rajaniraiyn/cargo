# embed-metadata attempts

## Stable `-Cembed-metadata=no` for rlibs when rustc accepts it (2026-12-06, branch `dev/fast-rustc`, adopted)

Status: adopted

- **Idea:** upstream already passes `-Zembed-metadata=no` when both cargo and
  rustc are nightly. rust-lang/rust#163436 stabilized `-Cembed-metadata`
  (merged 2026-10-19, milestone 1.101.0; `1.101.0-beta.5` accepts it, 1.100.1
  stable doesn't). Under the deviation, use `-C embed-metadata=no` on any
  non-nightly rustc that accepts it. Acceptance is decided by a version check
  (`>= 1.101`) and then confirmed by running `rustc -Cembed-metadata=no
  --print=sysroot`, cached in the rustc info cache (so it is also shared across
  workspaces). 1.101 nightlies from before the merge report the same version
  but reject the flag, which is why the probe exists. A `RUSTFLAGS` that
  mentions `embed-metadata` turns it off (explicit settings win). On nightly
  both-sides the upstream `-Z` behaviour is unchanged.
- **Scope:** rlib/lib units only. A unit that also builds a `dylib` keeps its
  metadata, as in upstream's stabilization plan (cargo#17533 defers dylibs;
  they are uplifted and loaded at runtime). Proc macros, binaries, cdylibs and
  staticlibs are untouched. Rlibs are not uplifted in this tree
  (`stop rlib uplift`), so no user-visible artifact changes. Dependents get
  `--extern name=lib.rlib` and `--extern name=lib.rmeta`, as in upstream's
  nightly path; the existing fingerprint hash of the embed setting is reused,
  so toggling the deviation rebuilds rather than mixing artifacts.
- **Where:** `TargetInfo::{stable_embed_metadata_flag, benefits_from_no_embed_metadata,
  no_embed_metadata_args}` (`target_info.rs`), `Unit::benefits_from_no_embed_metadata`,
  `compiler/mod.rs`.
- **Result:** tests on 1.101.0-beta.5 (the stable 1.100.1 can't run the
  flag-on cases): the flag is on for rlibs only; the dylib, proc macro and
  binary units don't get it; the rlib is smaller than in stock mode; the binary
  runs; `cargo doc`, `test --all-targets`, doctests, `check --all-targets` and
  `cargo package` (which verifies by building) all work; no-op rebuild is
  fresh; switching to stock rebuilds. On 1.100.1 the tests check the flag is
  never passed. Size, ripgrep, dev profile, beta rustc, `bench.py -s warm`:
  target dir after build 292 MiB vs 319 MiB with the deviation off (-8.5%),
  after `test --no-run` 481 vs 510 MiB (-5.7%), bytes written for the build
  352 vs 406 MiB (-13%). Wall time is unchanged within noise (10.5 vs 12.1 s,
  noisy machine). Release profiles save more (upstream reports up to 35%).

## `-Zembed-metadata=no` on stable through `RUSTC_BOOTSTRAP` (2026-12-06, abandoned before coding)

Status: abandoned

- **Why not:** `RUSTC_BOOTSTRAP` must never reach a build script (policy item
  2), and setting it for rustc only would make `-Z` flags work on stable for
  everyone. Unnecessary once `-C` is stable.

## Version check only (2026-12-06, superseded by version check plus probe)

Status: superseded

- **Why not alone:** 1.101 nightlies before 2026-10-19 report `1.101.0-nightly`
  but reject the flag, and a custom RUSTC could be anything. A cached probe
  costs one rustc call per toolchain, once per machine.

## Apply it to dylibs too (2026-12-06, not adopted)

Status: not adopted

- **Why:** dylibs are uplifted to `target/<profile>/`, are loaded at runtime,
  and may be handed to other tools, which upstream still treats as public;
  upstream defers them. Mixed `["lib", "dylib"]` units are excluded for the
  same reason (one rustc invocation can't treat the two outputs differently).
- **Revisit when:** cargo stops uplifting dylibs (upstream follow-up).

## Test harness: stock by default (2026-12-06)

On a beta or nightly rustc the deviation changes command lines that many tests
assert on, so the whole suite runs with `CARGO_FORK_MODE=stock` (see
`fast-rustc.md`).
