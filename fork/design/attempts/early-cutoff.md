# early-cutoff

Goal: when a dependency is rebuilt but nothing its dependents read from it
changed, don't recompile the dependents (Bazel/Buck2/Shake/Salsa "early
cutoff"; cargo#17439). Final links still relink.

Toolchain for every measurement below: rustc 1.100.1 (stable, 2026-11-25),
Linux x86_64, btrfs. Nightly 1.102.0 (2026-12-04) checked for flags.

## Research: what changes in an rmeta (2026-12-06, branch `dev/early-cutoff`)

Status: input for the design

- **rmeta layout (metadata version 11, rustc 1.100).** Header `rust\0\0\0\x0b`,
  then the `CrateRoot` position (u64), the `CrateRootUnhashed` position (u64),
  the **SVH at the fixed offset 24..40**, then the rustc version string. Since
  rust#154724 (merged 2026-09, in 1.100) the SVH is XXH3-128 over the encoded
  metadata bytes plus a "supplement" hashing the dep-tracking options and
  `compute_hir_hash` (every HIR owner, *bodies included*). `-Z
  metadata-crate-hash=no` (nightly) reverts to the legacy HIR hash.
- **Experiment** (`dep` lib with private, public, `#[inline]`, generic and
  `#[track_caller]` fns; `rustc --emit=metadata` and `metadata,link`, debuginfo
  2). Bytes of the `.rmeta` that differ from the original:

  | edit | non-incremental | incremental (`-C incremental`) | SVH |
  |---|---|---|---|
  | none | 0 | 0 | same |
  | private body, same length (`*2`→`*3`) | 32 (SVH + MD5 of the file) | 32 | changed |
  | private body, +1 byte (`*2`→`*20`) | 64 (+ every later span offset, line table) | 64 | changed |
  | generic / `#[inline]` body, same length | 32–34 | 32–34 | changed |
  | longer comment on line 2 (same line count) | ~1450 (all later spans shift) | ~1450 | changed |
  | new first line | ~1450 | ~1450 | changed |
  | comment appended at EOF | ~600 (file length, line table, root offsets) | **0: rustc reuses the old metadata** | same (incr.) |
  | trailing comment text longer | 34 | 34 | changed |
  | private fn added at EOF | ~1900 | ~2300 | changed |

  SVH change was checked with an oracle: link a binary against the *old*
  `mid` (compiled against the old `dep`) and the new `dep`: E0460 "found
  possibly newer version of crate" whenever the SVH differs.
- **Consequences.**
  1. The SVH changes on every edit except those rustc's incremental metadata
     reuse swallows. A dependent compiled against the old SVH can't be kept:
     every later rustc that loads both (the next crate up, the final link)
     fails with E0460. So cutting off dependents of a crate whose SVH changed
     *requires* keeping its old SVH.
  2. Spans are encoded as byte offsets from the start of their file, and the
     file's line table and MD5 are in the metadata: any edit that changes the
     length of a line before the last encoded span of that file changes the
     bytes. Normalizing that out needs a decoder of the whole (unstable,
     per-release) rmeta format. Rejected.
  3. The `rlib` embeds the exact `.rmeta` bytes (`lib.rmeta` member,
     uncompressed); with `-Cembed-metadata=no` it holds a stub whose header
     also carries the SVH at offset 24.
- **Upstream/tool survey.** rust#154724 (metadata-derived SVH, "implements
  #94878") is the closest upstream work; its HIR-body supplement keeps the
  SVH body-sensitive. No stable "interface hash"; nightly has nothing better
  (`-Z ls` prints the SVH we already read; `-Zincremental-ignore-spans` is
  test-only and doesn't reach metadata; `-Zbinary-dep-depinfo` lists files,
  not interfaces). cargo#17439 proposes output-based fingerprints, with no
  implementation. Bazel `rules_rust` and Buck2 key on the rlib/rmeta action
  outputs, so they get cutoff only when bytes are identical, the same limit
  as here; sccache and kache cache by inputs and give no cutoff.
- **How often edits keep the rmeta equivalent (proxy).** Of the last 1500
  non-merge commits touching non-test `.rs` files: ripgrep 12/706, cargo 8/916
  consist only of same-length line replacements (an upper bound for what an
  SVH-restoring scheme could cut off); 3/706 and 3/916 touch only `//`
  comments.

## Byte-identical dependency outputs (2026-12-06, branch `dev/early-cutoff`, adopted)

Status: adopted (default tier)

- **Idea:** decide at the last possible moment, from outputs. A unit that
  planning found dirty only because of its dependencies (`DirtyReason`
  `UnitDependencyInfoChanged`, or `FsStatusOutdated` with a stale
  dependency; `compare()` checks everything that is the unit's own first)
  and that reads only dependency *metadata* (check units, rlib-only
  libraries) is a *candidate*. When the job queue is about to start it, its
  dependencies are done; it is turned into a fresh job if the BLAKE3 digest
  of every file `--extern` names (and every build-script `output` it uses)
  equals the digest recorded when it was last compiled (`fork-dep-digests`
  in its fingerprint dir), and its own dep-info/`rerun-if` inputs are still
  fresh (re-checked then, with fresh mtime/checksum caches, because build
  scripts may have rewritten files). The cut-off unit replays its cached
  messages, uplifts, writes its fingerprint (new dependency generations) and
  moves its invocation timestamp to now (keeping its generation nonce).
- **Where:** `src/compiler/early_cutoff.rs`; `Job::set_cutoff` /
  `resolve_cutoff` (called in `spawn_work_if_possible` before "Compiling" is
  printed, so cut-off units print nothing, or `Fresh` with `-v`);
  `fingerprint::{own_inputs_fresh, cutoff_bookkeeping}`; candidates defer the
  generation stash and fingerprint truncation into the job (as per-unit
  locks already did), and rustc's message cache is removed when the
  compilation starts instead of while planning (so a cut-off unit can replay
  it). Bookkeeping under fork locking takes the unit exclusively for a moment
  (`try_rewrite_now`) or is skipped; errors only cost the next build a probe.
- **Why sound:** see the module docs. Byte-identical `--extern` inputs; every
  crate rustc loads transitively is reachable through SVHs recorded in a
  direct dependency's metadata, so any change below shows up as a changed
  direct input (induction over cut-off units). Not candidates: anything that
  links (bins, tests, dylibs, proc macros, build scripts), docs, artifact
  dependencies, rlibs whose build script passes `rustc-link-*`/`rustc-flags`
  (rustc bundles native libs into the rlib without listing them in
  dep-info), `-Zfine-grain-locking`. Proc-macro dependencies are compared by
  their dylib's bytes: a changed macro always rebuilds its users. The record
  names files relative to the build dir (absolute paths made `shared-store`
  refuse to seed the unit, caught by `fork_portable_paths`).
- **Record bound to the outputs (found in review):** the record ends with the
  size, mtime and file identity of the unit's own outputs, and the probe
  requires them unchanged. Without that, a unit rebuilt by something that
  doesn't update the record (the deviation off, stock mode, an older or
  upstream Cargo) kept a record describing its previous dependencies, and a
  dependency going A -> B -> A cut off a unit compiled against B
  (`record_left_by_a_build_without_the_deviation_is_not_trusted`).
- **Upstream tests:** 15 upstream tests expect a rustc run that is now cut off
  (identical build-script reruns, dependencies a crate doesn't use) or list
  build-dir files. Each affected step opts out with
  `CARGO_FORK_DISABLE=early-cutoff` and a `// Fork:` comment; the record file
  is ignored in build-dir listings; the hidden behaviour is covered in
  `fork_early_cutoff`.
- **What it cuts off (measured in tests):**
  - a build script that reruns with identical output (`rerun-if-env-changed`
    flips, `rerun-if-changed` on a non-source file, old-style scripts that
    rerun on any package file): the package's lib and everything above;
  - a dependency rebuilt into a byte-identical `.rmeta`: `touch`/mtime-only
    changes with content freshness off, release (deterministic), rustc's
    incremental metadata reuse (trailing comments/whitespace at EOF), and
    dependencies that a crate declares but doesn't use (its metadata doesn't
    record them: `bust_patched_dep`);
  - transitively, everything above a cut-off unit that only reads metadata.
- **What it doesn't:** almost every real source edit to a library (the SVH
  and file hash change; see the research section), and all link steps.
- **Result:** see the bench section below.
- **Revisit when:** rustc's SVH stops covering bodies of non-inline,
  non-generic functions and spans are encoded relative to their item (then
  private-body edits leave the rmeta identical and this fires everywhere).

## Keep the old rmeta when only SVH and file hashes differ (2026-12-06, designed, not implemented)

Status: abandoned for v1 (open decision)

- **Idea:** after the edited crate is recompiled, compare the new `.rmeta`
  with the previous one with the SVH (offset 24..40) and the MD5/SHA-1/SHA-256
  of the crate's current source files masked. If equal, put the *old* bytes
  back (and patch the `lib.rmeta` member of the rlib, or the SVH of an
  `-Cembed-metadata=no` stub, to match; same length), so every dependent sees
  a byte-identical rmeta and is cut off by the mechanism above. rustc itself
  does this: with incremental, its metadata work-product reuse hands
  dependents an rmeta whose file hash is stale.
- **Why not (yet):**
  - it only fires for edits that keep every line's length up to the last
    encoded span of the file (same-length token swaps): 12/706 ripgrep and
    8/916 cargo commits at most;
  - the rlib must be patched before dependents that link start, so a unit
    whose rmeta was replaced can't release pipelined dependents early;
  - the restored rmeta names stale source hashes: later diagnostics of
    dependents that point into that file lose their snippet, and debuggers
    that check source checksums (CodeView on MSVC, DWARF 5 with MD5) may warn;
  - it rewrites compiler artifacts in place, which `shared-store` hardlinks
    rely on never happening (needs copy-then-rename when `nlink > 1`).
  - **Unsound variant rejected:** pinning a crate's SVH across *all* rebuilds
    (not only equivalent ones) breaks incremental compilation of dependents,
    whose foreign-query results hang off the `CrateMetadata` dep node whose
    fingerprint is the SVH.
- **Conditions where it might work:** as an opt-in for people who iterate on
  numeric constants/flags in a core crate; behind a probe that the rustc
  version's metadata version is 11.

## Bench: `edit-patterns` (2026-12-06)

`python3 -I fork/bench/bench.py run -p <project> -s edit-patterns --jobs 4`.
Each pattern edits the project's `core` file (ripgrep:
`crates/matcher/src/lib.rs`, used by 5 of the 6 workspace packages above it;
cargo: `crates/cargo-util/src/lib.rs`) from a checked and built base, then
runs `check`, then `build`. Items the edits touch are appended to the end of
the file during setup (so "private body" edits move no other span: the most
favourable case). `compiled` = packages Cargo printed `Compiling`/`Checking`
for. Linux, btrfs, 16 CPUs, `--jobs 4`, rustc 1.100.1, dev profile.

**ripgrep**, `fork` vs `fork` in stock mode, median of 3:

| edit | step | fork wall / CPU / written / compiled | stock wall / CPU / written / compiled |
|---|---|---|---|
| comment at EOF | check | 0.17 s / 0.15 s / 2 MB / **1** | 0.61 s / 0.67 s / 19 MB / 6 |
| comment at EOF | build | 0.79 s / 1.53 s / 79 MB / **2** | 1.05 s / 2.06 s / 101 MB / 6 |
| comment at top | check / build | 0.98 / 1.68 s, 6 / 6 | 0.95 / 1.64 s, 6 / 6 |
| private body, same length | check / build | 0.79 / 1.28 s, 6 / 6 | 0.74 / 1.16 s, 6 / 6 |
| private body, longer | check / build | 0.79 / 1.28 s, 6 / 6 | 0.73 / 1.14 s, 6 / 6 |
| private item added | check / build | 0.78 / 1.28 s, 6 / 6 | 0.75 / 1.23 s, 6 / 6 |
| generic body | check / build | 0.73 / 1.23 s, 6 / 6 | 0.74 / 1.20 s, 6 / 6 |
| pub signature | check / build | 0.74 / 1.22 s, 6 / 6 | 0.75 / 1.26 s, 6 / 6 |

The EOF comment is cut off because rustc's incremental metadata reuse
returns a byte-identical `.rmeta`; `build` still compiles `grep-matcher`
and relinks `rg`. Every other edit changes the rmeta (SVH, file hash, span
offsets) and is compiled as in stock. (The stock-mode column also has every
other deviation off; the overhead of `early-cutoff` alone is measured on
cargo below.)

**cargo** (`cargo-util` edited, 4 workspace packages compiled above it
counting itself), `fork` vs `fork` with `CARGO_FORK_DISABLE=early-cutoff`
(every other deviation on), 1 repeat (each repeat takes ~15 min):

| edit | step | fork wall / CPU / written / compiled | no early-cutoff wall / CPU / written / compiled |
|---|---|---|---|
| comment at EOF | check | 24.9 s / 22.9 s / 121 MB / 4 | 26.3 s / 23.0 s / 121 MB / 4 |
| comment at EOF | build | **7.9 s / 8.7 s / 452 MB / 2** | 56.1 s / 30.7 s / 1.25 GB / 4 |
| comment at top | check / build | 10.0 / 15.9 s, 4 / 4 | 14.0 / 53.4 s, 4 / 4 |
| private body, same length | check / build | 7.2 / 13.6 s, 4 / 4 | 7.5 / 25.1 s, 4 / 4 |
| private body, longer | check / build | 6.8 / 13.6 s, 4 / 4 | 16.7 / 43.6 s, 4 / 4 |
| private item added | check / build | 7.1 / 14.4 s, 4 / 4 | 6.7 / 17.0 s, 4 / 4 |
| generic body | check / build | 8.3 / 11.5 s, 4 / 4 | 9.3 / 21.3 s, 4 / 4 |
| pub signature | check / build | 6.1 / 13.3 s, 4 / 4 | 6.1 / 17.0 s, 4 / 4 |

- The EOF comment's `check` was *not* cut off here: it is the first
  incremental session after setup, and rustc didn't reuse its metadata
  work product (seen in the research too). The `build` that followed got a
  byte-identical `.rmeta` and cut off its two library
  dependents: 2 compiled instead of 4, CPU 8.7 s vs 30.7 s.
- Rows where both variants compile the same units differ only by noise: the
  run had one repeat, and the no-early-cutoff variant's wall time is far
  above its CPU time (I/O stalls on a busy desktop), so its large wall
  numbers aren't attributable to this deviation. Recording costs one BLAKE3
  pass over the unit's `--extern` files per compiled candidate (memoized per
  build by file stat), which is not visible above the noise.
