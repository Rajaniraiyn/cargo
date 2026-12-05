# content-freshness

Goal: decide freshness by content instead of mtime, on stable rustc, so that
a touch, a new worktree, an undo or a switch back to a branch doesn't rebuild.
Code: `src/compiler/fingerprint/content.rs` and its callers in
`fingerprint/mod.rs`, `fingerprint/dep_info.rs`, `compiler/mod.rs`,
`custom_build.rs`, `build_runner/mod.rs`. Tests: `tests/testsuite/fork_freshness/`.

Numbers: `fork/bench` in CI (`fork-bench.yml`, Linux, macOS, Windows) and
locally (Linux btrfs, i7-13620H, `--jobs 4`). See `## Results` at the end.

## Cargo hashes dep-info inputs itself (2026-12-06, branch `dev/freshness`, adopted)

Status: adopted

- **Idea:** upstream's `-Zchecksum-freshness` gets per-file checksums from
  rustc (`-Zchecksum-hash-algorithm=blake3`), which needs nightly or
  `RUSTC_BOOTSTRAP`. Instead, after rustc exits, Cargo hashes every file
  listed in rustc's dep-info and stores `(len, blake3)` in the fingerprint
  dep-info, the same format upstream uses, so the existing
  `FingerprintMethod::Content` comparison works unchanged.
- **Soundness:** rustc may have read a different version of a file than the
  one Cargo hashes afterwards. A file whose change time is not older than the
  unit's invocation timestamp (written just before rustc starts) is recorded
  *without* a checksum, which makes the unit stale on the next build. The
  stat is also compared before and after hashing. This is git's "racy clean"
  rule, applied per unit.
- **Where:** `content::record`, `translate_dep_info(.., hash_inputs, ..)`.
- **Result:** works on stable; no `-Z` flag, no `RUSTC_BOOTSTRAP` anywhere,
  so build scripts see exactly the stock environment. Hashing costs one read
  per changed input after compilation (page-cache hot). Ported
  `freshness_checksum.rs` passes on stable (`fork_freshness::ported`).
- **Limits:** a file changed after rustc read it but with a change time older
  than the invocation timestamp would be missed. On local filesystems that
  can't happen (ctime is set by the kernel). Across a network filesystem with
  a clock behind the build machine it could, exactly as with stock Cargo's
  mtime comparison.
- **Revisit when:** `-Zchecksum-hash-algorithm` stabilizes; then take the
  checksums from rustc (exactly what it read) and keep the rest.

## Racy check on max(mtime, ctime) (2026-12-06, `dev/freshness`, failed)

Status: superseded by "racy check on ctime"

- **Idea:** treat a file as possibly changed during the build if either its
  mtime or ctime is at or after the invocation timestamp.
- **Why it failed:** files with an mtime in the future (`touch -d`, `tar`,
  clock skew, the testsuite's `set_file_times`) were never recorded, so their
  unit or build script was rebuilt on every build. Found by
  `build_script_rerun_if_changed_uses_content`.
- **Fix:** use ctime alone on Unix. Every write sets it to the current time
  and no tool can set it, so it is the actual "last changed" time. Off Unix
  std exposes no change time, so mtime is used, and a future mtime there
  rebuilds every time, as in stock Cargo.

## Stat cache (2026-12-06, `dev/freshness`, adopted)

Status: adopted

- **Idea:** like git's index, ccache's manifests and Zig's cache: remember
  `(size, mtime, ctime, inode, device) → blake3` per path, so an unchanged
  file is only `stat`ed, never read. Used both when checking freshness and
  when recording checksums after a build.
- **Racy entries:** an entry is only stored if the file last changed at least
  2 s (`RACY_WINDOW_SECS`) before it was read. A later change then always gets
  a different ctime, even on 1 s (HFS+, ext3) or 2 s (FAT) timestamps, so the
  cache can't hide an edit made in the same timestamp granule. Covered by
  `same_size_same_mtime_edit_is_detected` (same size and mtime, different
  content) and `quick_same_size_edits_are_detected`.
- **Storage:** `<build-dir>/.fork-stat-cache`, an append-only log of records,
  each with its own check value; a process appends only what it learned and
  the file is rewritten when mostly superseded. Concurrent cargos (e.g. debug
  and release builds, which lock different directories) can lose entries but
  not corrupt them, and entries are re-validated against the current stat
  anyway.
- **Result:** see the no-op numbers below.
- **Limits:** off Unix there is no ctime or inode in std, so the key is size
  and mtime: a same-size edit that also restores the mtime is missed, as it is
  by stock Cargo.

## Future mtimes off Unix (2026-12-06, `dev/freshness`, adopted)

Status: adopted

- **Found by:** Windows CI. `build_script_rerun_if_changed_uses_content`
  sets `assets/one.txt`'s mtime an hour ahead; afterwards the `assets`
  directory was never recorded ("the checksum for file `assets` is
  missing"), so the script reran on every build. The same applied to any
  rustc input: once one input of a unit had a future mtime, every rebuild of
  that unit left it unrecorded, so the unit rebuilt every time. That is
  stock Cargo's behaviour with future mtimes, but content mode exists to
  avoid it.
- **Why:** off Unix std has no change time, so "changed" is the mtime, and
  a future mtime is always at or after the invocation timestamp.
- **Fix:** before a dirty unit starts (`prepare_target`), Cargo stats the
  inputs it recorded last time (`StatCache::observe`). After the unit ran, a
  file whose mtime is still in the future *and* whose stat equals that
  earlier stat is recorded: any write during the build would have set the
  mtime to the present, changing the stat. A file without an earlier stat
  (a new input) is still treated as racy, so it is recorded on the next
  build. On Unix this never triggers (ctime can't be in the future).
- **Rejected:** "racy only if `started <= mtime <= now`" alone. With a
  network filesystem whose clock is ahead, a write during the build would
  get a future mtime and be trusted.
- Test: `future_mtime_input_is_recorded_when_another_input_changes` (rustc
  unit), plus the build-script test above; both only bite off Unix.

## Content freshness alone does not fix undo (2026-12-06, analysis)

Status: led to "previous generation per unit"

- The bench's undo is: edit, build, restore the file, build. After the edit's
  build, the unit's outputs (same `-C metadata`, same file names) are those of
  the edited content. Comparing content correctly says they are stale, so the
  undo still compiles; content freshness only helps the cases where the
  outputs were never overwritten (touch, a `git checkout` that rewrites
  identical files, a new worktree sharing a target dir).

## Previous generation per unit (2026-12-06, `dev/freshness`, adopted)

Status: adopted

- **Idea:** with the build-dir layout every unit has its own
  `build/<pkg>/<hash>/{out,fingerprint}`, and the rustc job deletes `out/`
  before every build anyway. Instead of deleting, move `out/` and
  `fingerprint/` to `fork-prev/` (renames: no file data written). When a later
  build finds the current generation stale but the previous one's recorded
  inputs match the current files, its fingerprint hash matches, its outputs
  exist and its timestamp is not older than its dependencies', swap the two
  generations (renames again) and treat the unit as fresh; `link_targets`
  re-links `target/debug/*` from the restored outputs as for any fresh unit.
- **Crash safety:** the fingerprint moves out first and in last, so a crash
  leaves a unit without a fingerprint (rebuilt), never a fingerprint paired
  with another generation's outputs.
- **Excluded:** build-script runs and doc units (their outputs aren't confined
  to `out/`), artifact dependencies, units with unpacked split debuginfo (the
  binary points at objects in `incremental/`, which would not move with it;
  this is macOS's default, so macOS doesn't get this part), and
  `-Zfine-grain-locking` (the swap needs the exclusive build-dir lock while
  fingerprints are computed).
- **Result:** undo and switch-back build nothing (see results).
- **Cost:** disk for one extra generation of each rebuilt path unit, freed on
  the unit's next rebuild or `cargo clean`. Only path units, never registry
  dependencies.
- **Revisit when:** `shared-store` lands; then generations should become
  entries of the content-addressed store instead of a per-unit slot.

## Content digest in the fingerprint hash (2026-12-06, `dev/freshness`, abandoned)

Status: abandoned before merging; superseded by generation nonces

- **Idea:** to tell generations apart, and to make a dependent stale when a
  dependency switches generation, put a digest of the unit's input checksums
  into its fingerprint hash, so dependents (which hash their dependencies'
  hashes) form a Merkle tree, as in Bazel or Zig.
- **Why it failed:** the digest is only known when the unit's fingerprint is
  written, after rustc exits. With pipelining a dependent starts on the
  dependency's `.rmeta` and can finish, writing its own fingerprint with the
  dependency's *old* hash, before the dependency has written its new one. The
  next build would then see a mismatch and rebuild the dependent for nothing.
- **Fix:** each invocation timestamp gets a random generation nonce (written
  before rustc starts, so before any dependent can start). A unit's stored
  fingerprint is `hash(hash_u64, generations of its path dependencies)`;
  `hash_u64`, which dependents embed, is unchanged, so nothing a dependent
  embeds changes after the dependency started. Covered by
  `dependent_built_against_other_generation_is_rebuilt`.

## Timestamp mtime as the generation id (2026-12-06, analysis, rejected)

Status: rejected

- **Idea:** use the invocation timestamp's mtime instead of a nonce.
- **Why not:** two builds of a unit within one timestamp granule (1–2 s
  filesystems, fast incremental builds) would share an id, and a dependent
  could then be considered built against the wrong generation.

## Moving the generation aside in the rustc job (2026-12-06, analysis, rejected)

Status: rejected

- **Idea:** stash `out/` where the rustc job deletes it today.
- **Why not:** by then `prepare_target` has truncated the fingerprint (so an
  interrupted build isn't fresh), so the generation can no longer be matched.
  The stash happens in `prepare_target` instead, before the truncation; if
  the build then fails, the unit simply has no current generation and the
  previous one is still there.

## Registry units keep mtime freshness (2026-12-06, adopted)

Status: adopted

- Registry and git sources are immutable and their files are never in the
  dep-info, so content mode would only add checksums for `OUT_DIR` files. They
  keep stock fingerprints, so switching between stock and default mode doesn't
  rebuild every dependency, and generations are only tracked for path
  dependencies.

## Build scripts (2026-12-06, adopted)

Status: adopted

- `rerun-if-changed` paths are recorded after the script runs
  (`run/fork-input-checksums`, the dep-info format) with the same racy rule
  against the run's timestamp; directories get a checksum over their sorted
  entries (names, contents, symlink targets). A script that rewrites its own
  input while running reruns next time
  (`build_script_input_changed_while_running_reruns`).
- `cargo package` re-verifying identical contents is now fresh: the
  re-extracted files are byte-identical to the ones the earlier
  verification compiled, and verification shares the build dir for exactly
  that reuse. Stock Cargo recompiles because extraction gives new mtimes.
  Upstream tests expecting the second `[COMPILING]` go through
  `fork_freshness::reverified`.
- Old-style scripts without `rerun-if-*` (and rustdoc) were fingerprinted by
  the newest mtime in the package; they now use a content hash of the
  package's files, through the stat cache.
- Not done: a build-script *run* doesn't keep a previous generation, so an
  undo of a `rerun-if-changed` input reruns the script and rebuilds its
  dependents.

## Old-style build scripts block undo in their package (2026-12-06, measured, open)

Status: open

- **Found by:** the bench's ripgrep "undo leaf edit" still compiles `rg`
  (0.92 s, 76 MB written, as much as the edit). ripgrep's `build.rs` prints
  no `rerun-if-*` on Linux, so any change in the package reruns it, and the
  rerun gets a new generation. `rg`'s previous generation was built against
  the old run, so it can't be restored. Undo in `grep-matcher` (no build
  script) builds nothing.
- **Why not fixed here:** it needs a previous generation for build-script
  runs too. `OUT_DIR` persists across reruns on purpose (scripts cache in
  it), so stashing it by rename would change what a rerun sees, and copying
  it costs the writes this branch is trying to avoid. A reflink copy
  (`shared-store`) or early cutoff on identical script output
  (`early-cutoff`) would fix it.

## Results

CI benchmark, `fork-bench.yml` run 47567139675 (ripgrep and cargo, `warm`
and `branch`, one repeat each; GitHub runners). "stock" is rustup's cargo,
"fork" this branch with the default mode. Wall time, CPU (user + sys), bytes
written.

| OS | Project | Step | stock | fork |
|---|---|---|---|---|
| Linux | cargo | undo core edit | 34.93 s, 68.3 s CPU, 1212 MB | 0.24 s, 0.23 s CPU, 0 MB |
| Linux | cargo | undo leaf edit | 3.12 s, 6.2 s CPU, 416 MB | 0.24 s, 0.23 s CPU, 0 MB |
| Linux | cargo | switch back | 33.86 s, 68.8 s CPU, 1241 MB | 0.28 s, 0.28 s CPU, 0 MB |
| Linux | ripgrep | undo core edit | 2.11 s, 4.1 s CPU, 82 MB | 0.05 s, 0.04 s CPU, 0 MB |
| Linux | ripgrep | undo leaf edit | 1.50 s, 3.1 s CPU, 71 MB | 1.51 s, 3.1 s CPU, 71 MB (old-style build script, see above) |
| Linux | ripgrep | switch back | 2.03 s, 5.3 s CPU, 120 MB | 0.04 s, 0.03 s CPU, 0 MB |
| Windows | cargo | undo core edit | 53.00 s, 114.6 s CPU, 1533 MB | 0.43 s, 0.50 s CPU, 0 MB |
| Windows | cargo | switch back | 41.96 s, 94.0 s CPU, 1568 MB | 0.38 s, 0.45 s CPU, 0 MB |
| Windows | ripgrep | undo leaf edit | 3.99 s, 8.9 s CPU, 73 MB | 0.10 s, 0.22 s CPU, 0 MB |
| macOS | cargo | switch back | 76.29 s, 109.8 s CPU, 873 MB | 1.82 s, 0.89 s CPU, 1 MB |
| macOS | cargo | undo core edit | 26.08 s, 47.0 s CPU, 883 MB | 21.25 s, 37.5 s CPU, 996 MB (no generations: unpacked split debuginfo) |
| macOS | ripgrep | switch back | 4.57 s, 8.8 s CPU, 65 MB | 0.23 s, 0.08 s CPU, 0 MB |

- **Switch back on macOS** works without generations: the old revision's
  path units have other versions or dependencies, so they build into other
  unit directories and the originals are still there, fresh by content.
- **Edits** (the edit steps, builds from scratch, `check`/`clippy` after a
  build) cost the same as stock. In the first run the fork's macOS ripgrep
  edit steps were 1–2 s slower; a re-run with `repeat=3` (run 47570838981,
  means of 3) shows runner noise: edit leaf 2.63 s stock, 2.62 s fork,
  3.44 s fork-stock; edit core 3.40 / 3.31 / 3.85 s; no-op 0.15 / 0.14 /
  0.16 s.
- **No-op cost**, cargo workspace, `cargo check` with everything fresh,
  20 runs × 3 rounds, local (i7-13620H, btrfs): stock 0.298 s, fork 0.311 s
  per run (+4%, within run-to-run spread). CI no-op `build`: Linux 0.23 →
  0.24 s, Windows 0.42 → 0.58 s wall (0.52 → 0.47 s CPU), macOS 0.32 → 0.33 s.
- **Touch**, every `.rs` and `Cargo.toml` in the cargo checkout touched, then
  `cargo check -j4` (local): stock 4.74 s; fork 0.28 s, with every stat-cache
  entry invalidated by the new ctime, so every input was re-read.
- Local `fork/bench` runs (`-p ripgrep -s warm,branch`, `-p cargo -s warm`)
  agree on the undo and switch-back rows; their full-build wall times are
  not usable (other builds were running, load average about 20).
