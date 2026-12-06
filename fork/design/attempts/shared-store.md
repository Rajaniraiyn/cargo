# shared-store

Goal: build each dependency once per machine, not once per checkout. Phase 1
(this file so far): when a new git worktree builds, seed its build directory
unit by unit from another checkout of the same repository, as Forge's
`forge worktree seed` does, but inside Cargo and automatically.

Code: `src/compiler/seed/` (`mod.rs` orchestration, `siblings.rs` worktree
discovery, `inspect.rs` eligibility), `src/util/materialize.rs` (clone /
hardlink / copy), hooked into `BuildRunner::compile` between
`prepare_units` and `prepare`. Tests: `tests/testsuite/fork_worktree_seed.rs`.

Numbers: `fork/bench` `worktrees` scenario, locally (Linux btrfs
`compress=zstd:1`, i7-13620H, `--jobs 4`, other agents' builds running on
the same machine, so wall times are noisy) and in CI (`fork-bench.yml`). See
`## Results`.

## Seed inside Cargo from the unit graph (2026-12-06, branch `dev/worktree-seed`, adopted)

Status: adopted

- **Idea:** Forge scans the other checkout's `target/` directory and guesses
  units from file names. Inside Cargo the unit graph is known before any
  fingerprint is computed, and on 1.100's layout every unit is one directory,
  `build/<pkg>/<hash>/{fingerprint,out,run}`, whose hash doesn't depend on the
  checkout path (`stable_hash(ws_root)` hashes path packages relative to the
  workspace root). So for each unit this build needs, the matching directory
  of a sibling checkout is a `stat` away, and exactly the units needed are
  copied (no stale units of other branches, no guessing).
- **Trigger:** `seed::pending` runs before `prepare_units` creates the build
  directories and returns the kinds (host, each `--target`) whose
  `<build-dir>/[<triple>/]<profile>/build` is missing or empty. Nothing else is
  done on a normal build: one `read_dir`.
- **Finding siblings:** `.git` is read directly (`gitdir:` file, `commondir`,
  `<common>/worktrees/*/gitdir`), no `git` process. The search for `.git`
  uses `paths::ancestors`, which stops at `__CARGO_TEST_ROOT`, so Cargo's own
  test projects never see the Cargo checkout they sit in. Candidate build
  roots in each sibling: the same path relative to the checkout if our build
  dir is inside it; `build.build-dir` evaluated for the sibling's manifest
  (templates such as `{workspace-path-hash}`); and `<sibling ws>/target`.
  Ours (e.g. a shared `CARGO_TARGET_DIR`) is excluded.
- **Choosing the source:** the sibling with the **most** of the needed units,
  then the most recently built (mtime of its `build/` dir). This deviates
  from "most recently built" alone: a worktree on an experimental branch with
  bumped dependencies may be the newest but match fewer units. One source
  only, so all copied units have consistent mtimes and generation nonces.
- **Locks:** the source's `<profile>/.cargo-build-lock` and `.cargo-lock`
  (older Cargos hold that one exclusively) are taken shared, non-blocking; if
  a build holds them, the next candidate is tried, else no seeding (`-v`
  note). With `-Zfine-grain-locking` the per-unit `.lock` is also taken
  shared. Our own build dir is held exclusively by `Layout` already. Units are
  staged in `<profile>/.cargo-seed-<pid>/` and renamed into place, so a unit is
  either complete or absent even if Cargo dies.
- **Eligibility** (`inspect.rs`), all must hold:
  1. registry or git package whose root is in this `CARGO_HOME`'s
     `registry/src` or `git/checkouts` (excludes vendored and replaced sources,
     path and workspace packages);
  2. every dependency in the unit graph is seeded too;
  3. the source unit is complete: every fingerprint hash file non-empty
     (Cargo empties it before rebuilding), build-script runs have
     `run/root-output` and `run/stdout`;
  4. no symlinks;
  5. no file contains a spelling (as given and canonical) of the other
     checkout or its build root. For build-script runs also `<hash>/out`, in
     case debuginfo splits the path. Exceptions, rewritten while copying:
     `run/root-output` (written with our `OUT_DIR`), the old `OUT_DIR` in
     `run/stdout`/`run/stderr` (replaced; anything else naming the checkout
     rejects the unit), rustc's `.d` files next to outputs (build root
     replaced; every source they list must be in `CARGO_HOME` or generated in
     the source build dir, otherwise the unit is rejected).
  Incremental state (`<profile>/incremental`) is never copied, nor are
  content-freshness's `fork-prev`/`fork-swap` generations. Final artifacts in
  `target/<profile>/` aren't either: only registry/git units are seeded and
  Cargo doesn't uplift those.
- **Copying:** `util::materialize`: `FICLONE` (Linux) / `clonefile` (macOS);
  then hardlink for rlib/rmeta only (rustc replaces them by rename, never
  writes in place), not on Windows (NTFS: HL opt-in per the decision table)
  nor on overlayfs/NFS/SMB/FUSE/9p (`statfs` `f_type`); then `fs::copy`
  (`copy_file_range`, which may still reflink; `CopyFileExW` on Windows, which
  clones on Dev Drive). Clone and link support is probed on the first file per
  `(src st_dev, dst st_dev)` and cached for the run; unsupported errnos
  (`EOPNOTSUPP`, `EXDEV`, `EINVAL`, `ENOTTY`, `ENOSYS`, and `EPERM` for links)
  disable that method, any other error just falls back for that file.
  Mtimes (ns) and permissions are always kept.
- **Errors:** an I/O error while deciding aborts before anything is copied; an
  error while copying stops seeding, leaving the units already renamed into
  place (each is complete). Either way the build continues normally with a
  `-v` note. Seeding never returns an error to the build.
- **Freshness:** nothing in Cargo's freshness logic is touched. A seeded unit
  is judged by the fingerprint (hash compare, then mtime or content
  checks on its dep-info) exactly like a unit built here. Tested: seeded units
  are `Fresh`; the second build is a no-op; a branch with a different version
  of a dependency rebuilds it and its dependents.
- **Output:** a status line at normal verbosity, `Seeded 49 units from
  ../wt0 (106.2MiB cloned, 215.2KiB copied)`; `-v` adds counts of units not
  seeded by reason, or why nothing was seeded. Reasons for normal verbosity:
  it happens once per new worktree and profile; it explains why a cold build
  prints `Fresh`/no `Compiling` for dependencies and names the directory the
  artifacts came from, which is the first thing to know if something looks
  stale; it is in the style of `Locking`/`Downloaded`; `-q` hides it. When
  there is no other worktree at all nothing is printed, even with `-v`, so the
  ordinary `-v` output of every non-worktree build stays as in stock Cargo.
- **Stock mode:** `pending` returns nothing unless `shared-store` is enabled;
  `fork.mode = "stock"` and `fork.disable = ["shared-store"]` are tested.
- **Result:** see `## Results`.

## Forge-style directory scan of the other `target/` (2026-12-06, not built, superseded)

Status: superseded by the unit-graph approach above

- **Idea:** port `forge-tool/src/worktree.rs` as is: enumerate units in the
  other build dir from file names, classify them from their `.d` files, copy
  everything reusable.
- **Why not:** inside Cargo it is strictly worse. It copies units the current
  build doesn't need (other features, profiles, old dependency versions),
  must parse two layouts, and decides "pinned" from `.d` contents only. The
  unit graph gives exact directories and the package source.
- **Kept from it:** the eligibility rules (pinned sources, no checkout path
  anywhere, `<hash>/out` tail, rewriting `OUT_DIR` and `.d`), shared locks
  on the source, staging and atomic publish, keeping mtimes.
- **Revisit when:** seeding from a build dir whose Cargo version differs
  (different unit hashes), where only a scan could find matches.

## Seeding workspace and path units (2026-12-06, analysed and measured, rejected)

Status: abandoned for now

- **Idea:** also copy path units when their sources are identical in both
  checkouts, which would cover most of ripgrep's remaining build.
- **Why not:**
  - With mtime freshness it is unsound: `git worktree add` writes sources at
    creation time; if the sibling built *after* that, the copied unit's
    timestamp is newer than our sources and a source that differs between the
    branches looks fresh. The bench's `worktrees` scenario creates all
    worktrees before building, i.e. exactly this case.
  - With content freshness (merged in PR #3 while this was in progress) that
    hazard is gone, but the units still can't be used: measured on ripgrep
    16.0.0 (dev profile), every workspace rlib/rmeta names the checkout
    (DWARF `comp_dir` is the workspace root, and rmeta keeps absolute source
    paths), so all 9 library units and `rg` fail rule 5. Copying them would
    point debuggers at the other checkout (policy item 3).
- **Revisit when:** `portable-paths` remaps the checkout in artifacts; then
  path units with content-identical sources become eligible, keyed by content
  (`inspect` is the only place to change).

## `OUT_DIR` contents included into a library (2026-12-06, measured, limits the result)

Status: partial (accepted limitation)

- **Observation:** on ripgrep, after the rules above, 49 of 52 non-workspace
  units are seeded. `serde_core` (and `serde`) `include!` a file generated in
  `OUT_DIR` (`private.rs`), so their rlib/rmeta contain the absolute path of
  the other checkout's build dir: `serde_core` is rejected (rule 5), `serde`
  and `serde_json` with it (rule 2). These are on ripgrep's critical path
  (`serde_core → serde → serde_json → grep-printer → rg`).
- **Why not relax:** the path is debug information and `file!()` for the
  generated code; with a copied unit it would point into the other checkout,
  which may be deleted. Rewriting bytes inside rlibs is not safe (lengths,
  hashes in rmeta). Policy says be conservative.
- **Revisit when:** `portable-paths` remaps the build dir
  (`--remap-path-prefix=<build-dir>=…`), which makes these units identical
  across checkouts.

## Windows: path check by byte search (2026-12-06, CI, partial)

Status: partial (on Windows no library is seeded; correct, little gain)

- **What happened:** the first CI run seeded on Windows only from *linked*
  worktrees, never from the main one. Git writes linked worktree paths with
  `/` (`worktrees/<name>/gitdir`), artifacts contain `\`, and the needles
  only added a `/` variant of each path, so units naming the other checkout
  passed the check. From the main worktree (found through `commondir`, so
  spelled with `\`) the check worked and rejected every unit.
- **Fix:** needles in every spelling (both separators, without `\\?\`,
  either drive-letter case) and discovered paths normalized. Unit-tested on
  Windows (`seed::inspect::tests::windows_spellings`).
- **Why nothing is seeded on Windows:** MSVC objects record their own path
  (CodeView `S_OBJNAME`) and executables their PDB path, both in the build
  dir; windows-gnu objects name it in DWARF. Every registry rlib therefore
  names the other checkout's build dir. These are debug-only paths, but the
  check can't tell them apart from paths that matter, and the policy is to be
  conservative. On windows-gnu the build scripts (compile and run) still
  pass and are seeded; on MSVC their executables carry the PDB path, so
  nothing is. The tests expect libraries to be rebuilt there, and the build
  to be unchanged.
- **Revisit when:** `portable-paths` remaps the build dir; or with a Windows
  allowance for `S_OBJNAME` (harmless: debuggers use the PDB built at link
  time here) if measured to be the only path left.

## Results

Local, 2026-12-06, `fork/bench` `worktrees` scenario (`--jobs 4`, run id
`seed2`): 4 worktrees of one commit, built one after another, then all
checked at once after an edit. `stock` is the toolchain's Cargo 1.100.1,
`fork-stock` this branch with `CARGO_FORK_MODE=stock`, `fork` this branch with
the defaults (so `content-freshness` and `lean-writes` are on as well; the
difference between `fork-stock` and `fork` in worktree 1 is theirs, not
seeding's). Other agents were building on the same machine, so wall times
vary by up to 2×; CPU time and bytes are the reliable columns. Disk is
`btrfs_exclusive + btrfs_shared` of all `target/` dirs after the step, i.e.
what the machine really uses (reflinked extents counted once).

ripgrep 16.0.0 (63 units: 52 from crates.io, 11 workspace):

| Step | fork-stock wall / CPU / written / disk | fork wall / CPU / written / disk |
|---|---|---|
| worktree 1 | 11.9 s / 39.8 s / 446 MB / 0.35 GB | 10.8 s / 36.0 s / 446 MB / 0.35 GB |
| worktree 2 | 11.4 s / 37.5 s / 446 MB / 0.70 GB | **6.0 s / 17.0 s / 252 MB / 0.61 GB** |
| worktree 3 | 9.6 s / 31.3 s / 446 MB / 1.05 GB | **5.7 s / 15.9 s / 252 MB / 0.91 GB** |
| worktree 4 | 9.6 s / 31.5 s / 446 MB / 1.40 GB | **6.4 s / 17.2 s / 252 MB / 1.16 GB** |

Each new worktree: `Seeded 49 units from ../wtN (106.3MiB cloned, 208.5KiB
copied)`. Per worktree: CPU −55%, bytes written −43%, extra disk 0.35 →
0.25 GB. Seeding alone (a `-p` build whose 32 units are all seeded, 96 MiB):
0.28–0.43 s including Cargo's startup and freshness checks.

cargo @17f7fa48 (libgit2/curl/sqlite build scripts):

| Step | fork-stock wall / CPU / written / disk | fork wall / CPU / written / disk |
|---|---|---|
| worktree 1 | 84 s / 255 s / 3.72 GB / 3.0 GB | 72 s / 211 s / 3.72 GB / 3.0 GB |
| worktree 2 | 106 s / 321 s / 3.72 GB / 6.0 GB | **68 s / 147 s / 2.32 GB / 5.4 GB** |
| worktree 3 | 69 s / 212 s / 3.71 GB / 9.0 GB | **52 s / 119 s / 2.32 GB / 8.1 GB** |
| worktree 4 | 71 s / 219 s / 3.72 GB / 12.0 GB | **40 s / 93 s / 2.32 GB / 10.9 GB** |

Each new worktree: `Seeded 335 units from ../wtN (808.5MiB cloned, 1.7MiB
copied)`, including libgit2-sys, curl-sys and libsqlite3-sys, whose C
objects live in `OUT_DIR` and name no checkout path. CPU −45 to −57%, written
−38%, extra disk 3.0 → 2.7 GB per worktree. What remains is the workspace
itself (cargo's own crates and the 400 MB binary), which seeding can't take
until `portable-paths`.

Stock Cargo 1.100.1 in the same run: ripgrep worktrees 2–4 10–18 s, 505 MB
written and +0.41 GB each; cargo 73–103 s, 3.84 GB written and +3.1 GB each.
The `check 4 at once after edit` step is unchanged (it needs no seeding).
