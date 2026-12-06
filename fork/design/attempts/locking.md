# Attempts: `locking`

Goal: commands on one workspace (build, check, clippy, test, rust-analyzer)
run in parallel instead of queueing on the build directory lock; two commands
that need the same dirty unit build it once; nothing can deadlock.

Baseline (fork/research, ripgrep, stock): `build + check + clippy + test` at
once took 19.7 s with 12 "Blocking waiting for file lock" messages, against
15 s for a build alone.

## Upstream `-Zfine-grain-locking` as is (2026-12-06, branch `dev/locking`, failed)

Status: failed (not adopted; kept as the code path for `-Zfine-grain-locking`
when the deviation is off)

- **Idea:** shared `.cargo-build-lock`; every unit locked shared while the
  graph is walked; a dirty unit's job blocks on an exclusive lock and
  downgrades to shared afterwards.
- **Where:** `src/compiler/locking.rs`, `compile()` in `src/compiler/mod.rs`.
- **Result:** rust-lang/cargo#17508 reproduces it: two `cargo check`s from a
  clean state deadlock in 7 of 8 attempts.
- **Why it fails:** a job blocks on an exclusive lock while its process holds
  shared locks on other units. A builds `dep2` while B builds `dep1`; each
  keeps a shared lock on its unit and blocks for an exclusive lock on the
  other's. Also, the shared locks are taken *during* the fingerprint walk,
  unit before dependencies, so a dependency can change between being
  fingerprinted and being locked. On Windows the downgrade stacks a second
  lock (LockFileEx), so the exclusive lock is kept until exit.
- **Revisit when:** never as is.

## huacnlee's `lock_or_reuse` (2026-12-06, read, partially adopted)

Status: partial (its "try exclusive, else wait shared, then reuse" core and
its Windows downgrade fix are used; the rest is not)

- **Idea:** never block on an exclusive lock; when the try fails, wait for a
  shared lock (which only waits for an active builder), reuse the unit if it
  was built meanwhile, otherwise back off and retry.
- **Why not as is:** the retry loop has no bound. If two processes each use a
  unit the other must rebuild (a file edited while both run, or environments
  that differ in a way the unit hash misses, e.g. `rerun-if-env-changed`),
  each polls forever: the #17508 cycle, as a livelock. It also keeps
  upstream's lock-during-walk ordering, and decides "built elsewhere" without
  checking that the other build happened after this process looked.

## Per-unit locks, snapshot first, oldest-waiter rule (2026-12-06, branch `dev/locking`, adopted)

Status: adopted

- **Idea:** see the module docs of `src/compiler/unit_locks.rs`, which also
  hold the deadlock-freedom argument. In short:
  1. `.cargo-build-lock` shared; `.cargo-artifact-lock` shared for commands
     that only uplift (build, test, bench), exclusive for doc; artifacts are
     uplifted by link-to-temp + rename so concurrent uplifts don't race.
  2. Snapshot: lock every unit shared *before* anything about it is read
     (build script outputs in `build_map`, fingerprints).
  3. Dirty units record a stamp (a nonce in the `.lock` file, rewritten after
     every successful build) and release their lock.
  4. A dirty unit's job *tries* exclusive. On failure it blocks on shared
     (only waits for an active builder), then reuses the unit if the stamp
     changed since planning and the fingerprint on disk is the one this
     process would write (for build script runs, after recomputing the
     `rerun-if` part from the new output, as Cargo does after running a
     script). Otherwise it polls ("upgrade wait").
  5. Upgrade waiters register in `.cargo-lock-waiters/`; only the oldest live
     waiter waits indefinitely, others give up after 10 s. That is what
     breaks the cycles that the retry loop above livelocks on. A process that
     gave up stops starting jobs, releases everything and compiles again with
     stock's exclusive whole-directory lock (see "Crossed rebuilds" below).
  6. Filesystems where a second handle can lock exclusively while we hold the
     lock shared (NFS emulation, unsupported locks) fall back to stock's
     whole-directory lock; NFS is detected first, as in stock.
- **Where:** `src/compiler/unit_locks.rs` (new); `src/compiler/mod.rs`
  (`compile`, `link_targets`); `src/compiler/build_runner/mod.rs`
  (`prepare_units`, `compile`); `src/compiler/layout.rs` (`LockingMode`,
  `ArtifactDirLock`); `src/compiler/custom_build.rs` (reuse work and output
  reader for script runs); `src/compiler/fingerprint/mod.rs`
  (`built_as_planned`); one `Blocking` message variant in `job_queue`.
- **Result (toy workspace, 6 crates, 3 build scripts, `check`, `check`,
  `build`, `build --tests` at once from clean, 12 runs):** no hangs; every
  rustc and build script invocation happened exactly once across the four
  processes (24 invocations, the same as running them one after another).
- **Benchmarks (CI, `fork-bench.yml` run 47566425848, ripgrep, fork-stock →
  fork, same binary):**

  | OS | step | wall | CPU | lock msgs (of which build dir) |
  |---|---|---|---|---|
  | Linux | build+check+clippy+test, cold | 16.61 → 14.23 s | 47.7 → 54.0 s | 15 → 92 (≥3 → 0) |
  | Linux | same, after leaf edit | 3.51 → 2.99 s | 10.3 → 11.0 s | 17 → 15 |
  | macOS | cold | 16.91 → 17.01 s | 39.0 → 45.3 s | 10 → 52 |
  | macOS | after leaf edit | 3.31 → 3.33 s | 7.7 → 9.2 s | 17 → 14 |
  | Windows | cold | 37.69 → 33.97 s | 112.8 → 120.8 s | 16 → 98 |
  | Windows | after leaf edit | 8.65 → 5.61 s | 16.6 → 19.1 s | 15 → 11 |

  `worktrees` doesn't change (separate target dirs never shared a lock; its
  waits are on the package cache). Locally (shared, noisy 16-core machine,
  `-v` runs of the cold concurrent step): 122 rustc/build-script
  invocations in both modes, i.e. no unit is built twice; wall 18–30 s fork
  vs 44–63 s stock; CPU within noise.

  Reading the numbers:
  - "lock msgs" counts `Blocking waiting for file lock` lines, not time.
    Stock prints a few, each for a whole other command; the fork prints one
    per unit it waits for another process to finish (single-flight), each
    as long as that one unit. No command waits on the build directory.
    Most of stock's remaining messages, in both modes, are the package cache
    lock at startup.
  - CPU goes up 6–16 %: four commands now really run at once with `-jN`
    each on a 3–4 core runner, so cores are oversubscribed (the CPU-time
    inflation the research notes measured for 4 worktrees). No work is
    duplicated. The `job-pool` deviation is what should take this back.
- **Limits:**
  - Two processes that each use a unit the other has to rebuild can't both
    finish without one letting go; the younger one restarts with the
    whole-directory lock after the grace period (10 s) and then runs after
    the other, as stock Cargo would have. Needs simultaneous upgrade waits,
    i.e. edits during the build or tracked environment differences.
  - A command that starts while another is building a unit it needs waits for
    that unit during planning (letting go of everything else meanwhile), so it
    can't start unrelated units in that time.
  - A build script run for the first time by two processes: the second
    reuses it only because the `rerun-if` part is recomputed from the output.
    Scripts that print no `rerun-if` lines are fingerprinted by package
    contents and reuse works the same way.
  - Doc units are only held shared (`cargo doc` serialises on the artifact
    dir). Two `cargo doc`s with different `--target-dir`s but one
    `build.build-dir` could write the same doc fingerprints at once, as with
    upstream's fine-grain locking.
- **Revisit when:** the job pool lands (blocking waits here should release
  job slots; and a pool slot must never be awaited while holding a unit's
  exclusive lock, or the "builders never wait" premise breaks).

## Snapshot that waits while holding everything (2026-12-06, branch `dev/locking`, superseded)

Status: superseded by the release-and-retry snapshot above

- **Idea:** the first version blocked on each busy unit while holding the
  shared locks it had already taken (deadlock-free, since builders don't
  wait).
- **Result:** with four commands started together, a command still planning
  held every unit, so the others' exclusive tries failed and they fell into
  upgrade waits ("in use by another cargo process", 1–4 per run, up to
  ~1 s); a late starter stalled everyone for as long as the unit it waited
  for took to build.
- **Fix:** let go of everything, wait for one busy unit, retry (bounded to 8
  rounds, then wait while holding). Upgrade waits in the same test: 0.

## Reading build script output before the snapshot (2026-12-06, branch `dev/locking`, bug fixed)

Status: failed, fixed

- **Idea/bug:** the snapshot was first taken just before the fingerprint
  walk, after `custom_build::build_map` had read previous build script
  outputs.
- **Result:** in about 1 of 8 runs a build script ran twice: a process read
  "no previous output", another process then ran the script, and the first
  process fingerprinted it as "local fingerprint type changed" with a stamp
  that already included the other run, so it waited for the other process to
  exit and ran the script again.
- **Fix:** take the snapshot before `build_map`.

## Crossed rebuilds: the younger process failed (2026-12-06, branch `dev/locking`, superseded)

Status: superseded by restarting with the whole-directory lock

- **Idea:** the first version of the oldest-waiter rule made the younger
  waiter of a crossed pair fail with "Stopped waiting after 30s to avoid a
  deadlock. Re-run the command, ...".
- **Why not:** the fork must not add build failures; stock Cargo would have
  run both commands one after the other.
- **Fix:** giving up returns a `unit_locks::Restart` error. The job queue
  doesn't report it (no "error:", no `build-finished` JSON), stops starting
  jobs and lets running ones finish; `ops::compile_ws` then drops the build
  runner (releasing every lock) and compiles again with
  `BuildRunner::whole_directory_lock`, i.e. stock's exclusive
  `.cargo-build-lock`, printing `Restarting with the whole build directory
  locked, ...`. That wait holds nothing and ends when the per-unit processes
  finish, and the second attempt can't be interfered with, so it succeeds
  (or fails exactly as stock would). Other jobs of the giving-up process
  that are in upgrade waits stop at once. Grace lowered from 30 s to 10 s,
  since giving up now costs a restart, not a failure.
- **Considered:** restarting with a fresh per-unit snapshot, with backoff.
  As long as the oldest waiter runs, a fresh plan finds the same crossed
  units dirty and would loop; bounding the loop ends in the whole-directory
  lock anyway, so the restart goes there directly.
- **Test:** `fork_locking::crossed_rebuilds_both_succeed` (both commands
  succeed; `__CARGO_TEST_FORK_LOCK_PAUSE_MS` makes both plan before either
  builds, so the rebuilds cross, and the test requires a restart
  to have happened). Locally 6 of 6 runs pass.

## Planning truncated fingerprints of units others were using (2026-12-06, branch `dev/locking`, bug fixed)

Status: failed, fixed

- **Bug:** `fingerprint::prepare_target` truncates a dirty unit's fingerprint
  file while planning (so an interrupted build isn't mistaken for fresh).
  Under per-unit locks planning only holds the unit shared, so another
  command that had just found the unit fresh read an empty fingerprint
  ("the fingerprint comparison turned up nothing obvious") and rebuilt it
  too. Found while writing the crossed-rebuild test: it made crossings rare
  and caused avoidable rebuilds.
- **Fix:** for single-flight units the dirty job truncates the file after it
  gets the exclusive lock, just before building. Test:
  `fork_locking::planning_leaves_units_in_use_alone` (fails without the fix).

## Creating unit directories while another process clears them (2026-12-06, branch `dev/locking`, bug fixed)

Status: failed, fixed

- **Bug:** `BuildRunner::prepare` creates every unit's `out` directory before
  any unit lock is taken, and a rustc job starts by clearing its unit's
  `out` directory (`remove_dir_all` then `create_dir_all`). Under stock
  Cargo the whole-directory lock keeps those apart; with per-unit locks a
  command planning while another builds can hit the deletion. On Windows
  that fails with "Access is denied" (`concurrent::no_deadlock_with_git_dependencies`,
  Windows gnu nightly, PR #2).
- **Fix:** in per-unit mode, `prepare` retries `create_dir_all` on
  permission errors for up to 1 s (`unit_locks::create_unit_dir_all`); the
  deletion it waits for is of one small directory.

## Merging with `content-freshness` and `job-pool` (2026-12-06, branch `dev/integrate-locking`, adopted)

Status: adopted

- **Conflict that mattered:** `content-freshness` keeps one previous
  generation per unit. It renamed a unit's files while *planning*:
  - in `prepare_target`, it stashed the current generation of a dirty unit;
  - in `calculate`, it swapped the previous generation back on undo.

  Under per-unit locks, planning holds units only shared (step 3), so both
  renames could pull outputs from under another process that found the
  unit fresh. Freshness already turned generations off under
  `-Zfine-grain-locking` for this reason. Doing the same for fork locking
  would have lost undo (35 s → 0.24 s), because `locking` is a default
  deviation.
- **Resolution:**
  - **Stash:** moved into the unit's job (`fingerprint::GenerationStash`, run
    by the work wrapper in `compiler::compile` right before the fingerprint
    is truncated), once the job holds the unit exclusively. Without unit
    locks it still runs in `prepare_target`.
  - **Swap:** `UnitLocks::try_rewrite_now`. It reads the stamp under the
    shared lock, unlocks, and *tries* the exclusive lock. If the stamp is
    unchanged it swaps, writes a new stamp (the outputs changed, so other
    processes' reuse checks must notice) and downgrades. If the try fails,
    it takes the shared lock back (a (b) wait), and the unit stays stale
    and is rebuilt.

  This adds no blocking exclusive wait, and while holding the lock it only
  renames, so the deadlock argument holds.
- **Cost:** undo while another cargo process uses the same unit rebuilds it
  instead of switching. Rare, never wrong.
- **Other conflicts:**
  - `BuildRunner::compile`: save the stat cache, then map a gave-up error
    to `Restart`. Both kept.
  - The test module list.
  - The registry rows.
- **Job pool:** waits lend their token (see `job-pool.md`, "Integration
  with `locking`").
- **Bug found by the merge:** `fork_locking::single_flight` rebuilt `dep`
  in both processes. `built_as_planned` compared the fingerprint file
  against `hash_u64()`, but with `content-freshness` the file holds
  `full_hash()`, which also covers the generations of path dependencies.
  So no unit with path dependencies was ever reused. It now refreshes the
  dependency generations and compares `full_hash()`, exactly as
  `write_fingerprint` writes. Afterwards, `fork_locking` (×3) passed, and
  `crossed_rebuilds_both_succeed`, `planning_leaves_units_in_use_alone`
  and `concurrent::no_deadlock_with_git_dependencies` passed 5 times out
  of 5.
- **Not covered by a test yet:** an undo while another process holds the
  unit shared (`try_rewrite_now`'s fallback). The single-process undo path
  goes through `try_rewrite_now` in every `fork_freshness` test, since
  `locking` is on by default.
- **CI "the rebuilds never crossed" (runs 47580961634 to 47586195187,
  Linux):** the cause was CI's "Freshness tests in stock mode" step, added
  by PR #3. It runs `cargo test -- freshness rebuild build_script::
  cargo_report_rebuilds` with `__CARGO_FORK_TEST_MODE=stock`, and the
  filter `rebuild` matches `crossed_rebuilds_both_succeed`. In stock mode
  both commands use the whole-directory lock, so they run one after the
  other and can never cross. With `-v` this showed up as one command
  holding the build directory exclusively while the other waited.
  - **Fix:** the `fork_locking` and `fork_job_pool` tests that need their
    deviation now return early in stock mode with a message, as
    `fork_freshness` already does.
  - **First guess, wrong:** that `content-freshness` generations let a
    process switch a unit back instead of rebuilding it, avoiding the
    crossing. Turning generations off in the test changed nothing on CI,
    so that change was dropped.
  - **Kept from the diagnosis:** `-v` notes why per-unit locks are off
    (NFS, or a probe result from `why_locks_dont_conflict`). The test runs
    with `-v` and prints both commands' output when the rebuilds never
    cross.
