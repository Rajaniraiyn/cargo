# job-pool attempts

Goal: K concurrent cargo processes share one machine-wide pool of N job slots
instead of each assuming all CPUs, without changing any output. Code:
`src/util/job_pool.rs`, wired in `src/compiler/build_runner/mod.rs`,
`src/compiler/job_queue/mod.rs` and `src/util/flock.rs` (`acquire`).

Baseline (from `fork/research/2026-12-mechanisms.md`, idle 16-thread machine):
4 ripgrep worktrees building at once took 31.5 s wall and 351 CPU-s, against
~45 CPU-s each when run one after another, with 13 lock waits.

## Slot files + feeder thread filling the local jobserver (2026-12-06, branch `dev/job-pool`, adopted)

Status: adopted

- **Idea:** N slots = exclusive file locks `slot-<i>` in
  `$CARGO_HOME/.fork-job-pool/` (`flock` / `LockFileEx`, released by the OS on
  crash; no daemon). Cargo keeps creating its own jobserver with `-j` tokens,
  but a feeder thread takes all of them out at the start of the job queue and
  puts one back per slot it holds, so rustc, LLVM threads, build scripts and
  `make` all draw from the machine pool through the unchanged token protocol.
  The implicit token is backed by a *base* slot when one is free. N is
  `available_parallelism` (cgroup quota and affinity aware) or, on Windows,
  `GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)`; `CARGO_FORK_JOB_POOL_SLOTS`
  overrides it. Inherited jobserver (make) or `-j1`: pool off. `-j` caps the
  share. Any I/O error puts every token back (stock behaviour).
- **Waiting:** a process with jobs waiting and no free slot takes a ticket
  (counter file under a lock) and blocks in a helper thread on
  `slot-(ticket mod N)`, so waiters spread over slots and the OS wakes them on
  release; a 100 ms rescan catches other slots freeing first. No spinning.
- **Sharing:** members announce themselves with `member-<m>` / `fg-<m>` /
  `wait-<m>` lock files. Every 250 ms a holder counts them; if others wait it
  shrinks to a fair share (`range / (members + 1)`), handing back free tokens
  between jobs (`JobQueue` drops them with `drop_without_releasing`).
- **Where:** `src/util/job_pool.rs`; `BuildRunner::job_pool`;
  `DrainState::{pool, update_pool}` and the yield loop in
  `spawn_work_if_possible`.
- **Result:** see the numbers under the next two entries (the first demand
  model was replaced). Tests: `tests/testsuite/fork_job_pool.rs` (slot limit,
  `-j` cap, background reserve, IDE check classification, sharing across two
  processes, stock/disabled/`-j1`/make bypass) and 9 unit tests; upstream
  suite green on Linux, macOS and Windows (PR #1).
- **What limits it:** CPU-s barely drops on a saturated machine. The 351 vs
  4 × 45 CPU-s gap is mostly SMT and frequency: a lone ripgrep build leaves
  cores idle (turbo, no sibling thread), four at once keep all 16 hardware
  threads busy whether there are 20 or 64 runnable rustc processes. The pool
  caps runnable rustc processes (sampled max 62 → 20 for 4 parallel builds)
  but cannot make SMT siblings free. A pool of *physical* cores would cut
  CPU-s but cost wall time; not done.
- **Revisit when:** P/E-core or SMT-aware slot weights; per-unit memory
  weights learned from `peak_memory`.

## Demand by probing for rustc's LLVM threads (2026-12-06, branch `dev/job-pool`, superseded by headroom)

Status: superseded by "Headroom tokens"

- **Idea:** grow only on confirmed demand. Cargo's own demand is known (jobs
  waiting for tokens). For rustc's codegen threads, add one speculative token
  when the pipe is empty and a job runs; if it is gone 2 ms later someone
  wanted it, grow again at once; if not, back off 5 ms → 200 ms and reclaim it
  after 50 ms idle.
- **Result:** local (loaded machine) release rebuild of ripgrep's bin after an
  edit: 11.8 / 11.9 / 11.8 s vs stock 9.9 / 9.9 / 10.5 s (+15%); trace showed
  72 grow/reclaim cycles in one 10 s build and most probes judged "unused".
  CI (4-CPU runners, run 47564839281): Windows `warm` edit leaf 4.65 s vs
  fork-stock 3.87 s, `test --no-run` 12.5 s vs 9.8 s; Linux/macOS within noise.
  `worktrees-parallel` Linux 37.6 s / 147 CPU-s vs fork-stock 40.0 s / 158 CPU-s.
- **Why it failed:** rustc asks for codegen tokens gradually as CGUs become
  ready, so a token not taken within 2 ms is not evidence of no demand. The
  backoff then delayed real requests up to 200 ms, and the reclaimer thread (a
  blocking `acquire` in a jobserver `HelperThread`, because `try_acquire` is
  unsupported on anonymous pipes) sometimes took a token rustc was waiting for.
- **Conditions where it might work:** if rustc exposed its pending codegen work
  (e.g. a jobserver with explicit requests, like the fifo-based protocol with
  a wait count), demand would not need guessing.

## Headroom tokens (2026-12-06, branch `dev/job-pool`, adopted)

Status: adopted

- **Idea:** while jobs run and no other process waits, keep 2 free tokens in
  the local jobserver (taking slots for them), so a rustc that wants more LLVM
  threads gets them at once; give back free tokens beyond that after 50 ms
  unused. When anyone else waits, keep no headroom and give back free tokens
  after 5 ms. The local pipe level is read every 10 ms while jobs run (an
  `FIONREAD` on our own pipe; the machine-wide wait still blocks).
- **Result:** local release rebuild of ripgrep's bin after an edit, 4 rounds:
  stock 8.4 / 10.6 / 8.2 / 7.5 s, fork 9.5 / 8.0 / 8.1 / 7.5 s (parity).
  See the benchmark table below for scenario numbers.
- **What limits it:** a process holds up to 2 idle slots while uncontended,
  which another process's rustc (not marked as waiting, since only job-queue
  demand marks waiting) cannot get until the next 250 ms census.

## Foreground ahead of background (2026-12-06, branch `dev/job-pool`, adopted)

Status: adopted

- **Idea:** background = `CARGO_FORK_JOB_CLASS=background`, nice > 0, macOS
  `PRIO_DARWIN_BG`, Windows idle/below-normal priority class, or `check` with
  `--message-format=json` (rust-analyzer's flycheck). The first N/4 slots are
  reserved for foreground; while any foreground process waits, background
  processes shrink to their base slot.
- **Result:** `background_leaves_reserve_for_foreground` and
  `ide_check_is_background` show at most 3 of 4 slots used in the background.
- **Not done:** lowering the OS priority of background rustc processes
  (`SCHED_IDLE`, `PRIO_DARWIN_BG`, EcoQoS). That would change nothing in output
  but changes how other programs share the CPU; left for a separate decision.

## Memory-pressure admission (2026-12-06, branch `dev/job-pool`, adopted, unmeasured)

Status: partial

- **Idea:** once a second read Linux PSI (`/proc/pressure/memory`: some avg10
  > 10% or full avg10 > 2%), macOS `kern.memorystatus_vm_pressure_level` (≥ 2)
  or Windows `QueryMemoryResourceNotification(LowMemoryResourceNotification)`.
  Under pressure: no headroom, no growth, halve the extra slots held.
- **Result:** PSI parsing unit-tested; the throttle itself was not exercised in
  a benchmark (reproducing pressure reliably needs a cgroup with a memory
  limit).
- **Revisit when:** learning per-unit peak RSS (already reported to
  `--timings`) so admission can be by memory weight, and retrying a unit alone
  after an OOM kill.

## Lending a make token while blocked on a file lock (2026-12-06, branch `dev/job-pool`, adopted)

Status: adopted

- **Idea:** cargo#6747: cargo under `make -jN` holds its token while it
  blocks on the build-directory lock, so make can run fewer jobs. The first fix
  (cargo#6750) released the token before blocking and re-acquired it after; it
  was reverted in cargo#7201 because the re-acquire was a *blocking* read done
  *while holding the lock*: the token could go to another cargo waiting for
  that same lock, and both hung (cargo#7200, Firefox builds). Here
  `flock::acquire` calls `job_pool::block_without_token`: release the token,
  block on the lock, then wait at most 50 ms for a token; if none comes,
  unlock, wait for a token without the lock, and retry the lock without
  blocking (if that fails, lend the token again and block on the lock). No
  resource is waited on indefinitely while holding the other.
- **Where:** `src/util/flock.rs` (`acquire` gained an `unlock` callback; one
  `#[expect(unused_imports)]` removed), `job_pool::block_without_token`.
- **Result:** `lock_wait_lends_inherited_token`: `make -j2` with two cargos on
  one target dir and a third make job the build script waits for. Passes in
  default mode; in stock mode it times out (30 s), as upstream does.
- **What limits it:** only locks taken through `flock::acquire` (build dir,
  artifact dir, package cache, `Cargo.lock`). Per-unit locks of
  `-Zfine-grain-locking` (`src/compiler/locking.rs`) are taken by job threads
  with blocking `flock` calls and still hold their token; with the pool there
  are no slots held at the main-thread lock waits (slots are only held while
  the job queue runs).
- **Revisit when:** `locking.rs` grows a try-lock path; then `JobState::lock_exclusive`
  can lend the job's token the same way.

## Benchmarks

Filled in below from `fork/bench` (local: loaded 16-thread machine shared with
other agents; CI: 4-CPU runners).

### Local (`bench.py run -p ripgrep -s worktrees-parallel,concurrent`, 16 threads, shared with other agents, load average 10–35)

`--root` was `~/.cache/bench-job-pool/root`: `/tmp` here is a 7.7 GB tmpfs that
was already 79% full, and the first attempt filled it.

| Step | stock | fork-stock | fork (probing, jp1) | fork (headroom, jp2) |
|---|---|---|---|---|
| worktrees-parallel: build 4 at once | 24.1 s / 257 CPU-s (jp1); 34.4 s / 324 CPU-s (jp2) | 31.9 s / 318; 31.1 s / 342 | 87.9 s / 325 | 51.0 s / 395 |
| concurrent: build+check+clippy+test | 24.5 s / 118; 44.3 s / 127 | 26.1 s / 99; 41.0 s / 120 | 31.1 s / 99 | 50.7 s / 145 |
| concurrent: after leaf edit | 1.05 s; 4.32 s | 1.57 s; 1.89 s | 3.82 s | 2.68 s |
| peak RSS of largest process (worktrees-parallel) | 475 M; 480 M | 443 M; 450 M | 397 M | 402 M |

The same variant varies by 30–40% between runs, so wall and CPU here mostly
measure the other agents. One thing is systematic: with 64 runnable rustc
processes, stock Cargo takes a larger share of a machine that others also
use (the scheduler is fair per thread), while the pool holds to 16 slots.
That is the intended behaviour on a shared machine, but on this one it shows
up as longer wall time for the pooled builds. Sampling `pgrep rustc` during 4
parallel builds of ripgrep 14.1.1: max 62 runnable rustc processes without the
pool, 20 with it (16 slots plus the 4 implicit tokens).

Hand-run pairs with less load (4 parallel builds of ripgrep 14.1.1, separate
target dirs, one `CARGO_HOME`; wall / user CPU-s):

| Run | stock | fork |
|---|---|---|
| a | 42.3 s / 299 | 29.0 s / 268 |
| b | 34.1 s / 289 | 29.7 s / 273 |
| c | 29.7 s / 275 | 36.0 s / 290 |
| e (headroom) | 33.9 s / 280 | 41.6 s / 285 |
| f (headroom) | 35.2 s / 293 | 34.3 s / 277 |

### CI (`fork-bench.yml`, ripgrep, 4-CPU runners, one runner per shard)

Run 47564839281 = probing; run 47567674946 = headroom. Wall / CPU-s.
fork-stock is the same binary with `CARGO_FORK_MODE=stock`.

| OS | Step | fork-stock | fork (probing) | fork (headroom) | fork-stock (headroom run) |
|---|---|---|---|---|---|
| Linux | worktrees-parallel: 4 at once | 40.0 s / 158 | 37.6 s / 147 | **33.0 s / 129** | 35.9 s / 141 |
| Linux | concurrent: build+check+clippy+test | 17.4 s / 61 | 20.2 s / 57 | 13.6 s / 45 | 15.3 s / 44 |
| Linux | warm: edit leaf | 1.51 s | 1.60 s | 1.62 s | 1.55 s |
| Linux | warm: check after build | 3.38 s | 3.39 s | 3.80 s | 3.74 s |
| macOS | worktrees-parallel: 4 at once | 63.0 s / 154 | 60.2 s / 150 | **70.9 s / 177** | 74.3 s / 180 |
| macOS | warm: edit core | 2.92 s | 3.01 s | 2.68 s | 3.26 s |
| Windows | worktrees-parallel: 4 at once | 72.2 s / 276 | 76.7 s / 291 | 73.0 s / 277 | 71.5 s / 274 |
| Windows | warm: edit leaf | 3.87 s | 4.65 s | 3.95 s | 3.85 s |
| Windows | warm: edit core | 5.20 s | 6.61 s | 5.57 s | 5.07 s |
| Windows | warm: check after build | 6.79 s | 8.09 s | 8.29 s | 6.73 s |

Linux, 4 parallel worktrees: −8% wall and −9% CPU-s against fork-stock in the
same run. On 4-CPU runners the gap is small by construction: stock runs 4 × 4
jobs on 4 CPUs, the pool 4 slots plus up to 4 implicit tokens. Lock waits are
unchanged (14 vs 14): they come from the build-directory and package-cache
locks, which the pool doesn't touch. Windows short steps were still slower,
which led to the next entry.

## Growing one token per feeder step (2026-12-06, branch `dev/job-pool`, superseded)

Status: superseded by growing all missing tokens at once

- **Idea:** add one token, wait 1 ms for the job queue to report its new
  shortage, repeat; that avoids overshooting while the job queue lags.
- **Why it failed:** the 1 ms wait is a timer tick, ~15.6 ms on Windows, so a
  wave of k ready units waited k ticks. Windows `warm` "check after build"
  8.29 s vs 6.73 s fork-stock, "edit core" 5.57 s vs 5.07 s.
- **Now:** the job queue reports exactly how many tokens it lacks; the feeder
  adds that many (minus free ones already in the pipe) in one step.

CI run 47569610071 (all tokens at once). Wall / CPU-s, fork vs fork-stock in the same run:

| OS | worktrees-parallel: 4 at once | concurrent: build+check+clippy+test | warm: check after build | warm: edit core |
|---|---|---|---|---|
| Linux | **30.2 s / 118** vs 32.5 s / 128 | 20.5 s vs 17.9 s | 3.77 s vs 3.74 s | 2.13 s vs 2.27 s |
| macOS | **44.0 s / 117** vs 49.4 s / 126 | 20.4 s vs 17.8 s | 3.27 s vs 3.04 s | 2.00 s vs 2.55 s |
| Windows | 76.0 s / 289 vs 73.6 s / 283 | 41.1 s vs 37.8 s | 4.83 s vs 4.61 s | 3.64 s vs 3.35 s |

Stock Cargo in the same run, worktrees-parallel: Linux 35.2 s / 128, macOS
80.2 s / 187, Windows 79.4 s / 284. Lock waits unchanged (Linux 14 vs 14).
`concurrent` (4 commands in one checkout) was 13–15% slower on every OS,
which led to the next entry.

## Growth capped at the fair share (2026-12-06, branch `dev/job-pool`, superseded)

Status: superseded by work-conserving growth

- **Idea:** while others wait, a process doesn't grow past its fair share.
- **Why it failed:** on a 4-CPU runner with 4 cargo processes the fair share
  is the base slot alone, so a process could not take a slot that was *free*
  while others were in a serial phase (one rustc, nothing pending) and had no
  use for theirs: CPUs idled. `concurrent` 20.5 s vs 17.9 s on Linux.
- **Now:** free slots can always be taken; the fair share only decides what a
  process hands back between jobs while others wait.

## Contract with the `locking` deviation (dev/locking, PR #2)

`locking`'s deadlock-freedom argument assumes a process holding a build
unit's *exclusive* lock never waits. Its unit-lock waits run in job threads
(`JobState::blocking` / `Message::Blocking`). The job pool respects that:

- **Token before exclusive lock.** A job only starts once the job queue holds
  a token for it (the implicit one or one fed from a slot), so a job already
  has its token when it takes a unit's exclusive lock. Nothing in the pool
  takes a token from a running job: shrinking (idle reclaim, fair share,
  memory pressure) only takes *free* tokens from the pipe or from the job
  queue between jobs.
- **No waiting for a slot inside a job.** Extra tokens a running job may ask
  for (rustc's LLVM threads, `make -jN` in a build script) are optional: both
  keep running on the token they have. The feeder thread and its waiter
  threads hold no unit locks.
- **Release while blocked.** `JobState::while_blocked(|| wait())` lends the
  job's token back to cargo's jobserver for the duration of a blocking wait
  on another process. Under the pool the unused token then gives its slot
  back after 5–50 ms (5 ms when others wait), so a blocked job holds no
  slot. It re-takes a token (which can wait for a slot) before returning, so
  it must be called only while holding nothing or a shared lock, never the
  exclusive one: wait, re-take the token, then try for the exclusive lock.
  `locking`'s wait loop in `unit_locks.rs` (the `lock.shared()` wait and the
  backoff sleep, both outside the exclusive lock) is where it belongs; the
  call is left for when the branches are merged.
- `JobState::lock_exclusive` (the upstream `-Zfine-grain-locking` path) is
  not wrapped: it blocks to *take* an exclusive lock, so re-taking the token
  afterwards would be a wait while holding it.

CI run 47572553045 (work-conserving growth, current design). Wall / CPU-s,
fork vs fork-stock in the same run (stock Cargo in brackets):

| OS | worktrees-parallel: 4 at once | concurrent: 4 commands | concurrent: after leaf edit | warm: check after build | warm: edit core |
|---|---|---|---|---|---|
| Linux | **41.1 s / 162** vs 43.5 s / 171 (45.4 / 167) | 14.7 s vs 13.6 s | 3.12 s vs 3.89 s | 3.40 s vs 3.50 s | 2.17 s vs 2.16 s |
| macOS | 21.7 s / 99 vs 21.9 s / 101 (35.9 / 146) | **25.1 s vs 29.3 s** | 7.88 s vs 6.67 s | 4.56 s vs 4.23 s | 2.87 s vs 3.22 s |
| Windows | 76.8 s / 289 vs 73.0 s / 279 (79.6 / 282) | 39.6 s vs 37.1 s | 8.61 s vs 9.43 s | 5.02 s vs 5.09 s | 3.86 s vs 3.67 s |

Single-build `warm` steps are now within run-to-run noise on every OS
(the ±5–15% swings go both ways). On 4-CPU runners the pool can only trim
CPU-s by a few percent (Linux −6%); the 4-worktree case it targets matters
more on bigger machines, where stock runs 4 × N jobs. Lock waits are
unchanged everywhere (they come from directory locks, the `locking`
deviation's job). Full upstream test suite green on Linux, macOS and Windows
(CI run 47572556417).

## What remains

- Measure the memory-pressure throttle (needs a memory-limited cgroup).
- Optionally lower OS priority of background builds (`SCHED_IDLE`,
  `PRIO_DARWIN_BG`, EcoQoS).
- Slot weights for SMT / P- and E-cores, and per-unit memory weights.

## Integration with `locking` (2026-12-06, branch `dev/integrate-locking`, adopted)

Status: adopted

- **Idea:** keep `locking`'s invariant (an exclusive holder never waits) by
  taking the token *before* the exclusive lock, not by reserving a slot.
  A reserved slot per process would idle a slot on every running cargo,
  which is the waste the pool exists to remove, and still needs the same
  ordering rule to be deadlock-free.
- **Where:** `UnitLocks::acquire` in `src/compiler/unit_locks.rs`. Two waits
  run under `JobState::while_blocked`:
  - the blocking `lock.shared()` (another process is building the unit);
  - the upgrade-wait backoff sleep, but only once the wait is registered
    (≥ 250 ms). Shorter sleeps are 1–128 ms, and lending around them would
    churn tokens through the pool for nothing.

  In both, this unit's lock is not held. `while_blocked` re-takes the token
  before returning, so every `try_exclusive` runs with a token in hand. The
  `#[allow(dead_code)]` on `while_blocked` is gone.
- **Why it can't deadlock:** a job waiting for a token holds at most shared
  unit locks. Tokens are held only by running jobs: rustc or build scripts
  (which finish), or exclusive holders (which never wait). Blocked jobs
  have lent theirs.
- **Known cost:** time spent re-taking a token counts toward the
  non-oldest waiter's grace period (10 s). Under heavy load that can turn
  a long wait into a `Restart`, which is slower but never a failure.
  Cargo's implicit token means one job's lend can briefly add one token to
  the pool (the same over-subscription by one that rustc's token lending
  has).
- **Conflicts:** only `tests/testsuite/main.rs` (module list).
