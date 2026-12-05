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
     waiter waits indefinitely, others give up with an error after 30 s. That
     is what breaks the cycles that the retry loop above livelocks on.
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
  - Two processes that each use a unit the other has to rebuild still
    can't both finish without one of them letting go; the younger one fails
    after the grace period with an error that says so (stock Cargo would
    have run them one after the other). Needs simultaneous upgrade waits,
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
  - A process that gives up on a crossed rebuild fails instead of starting
    over; restarting its compilation after the other exits would turn the
    error into stock's serialised behaviour.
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
