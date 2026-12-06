# Benchmarks

`bench.py` measures stock Cargo and this fork in the situations that cost
people time and disk. It uses only Python 3.11+ and git, and runs on Linux,
macOS and Windows.

```sh
python3 -I fork/bench/bench.py run -p ripgrep -s all
python3 -I fork/bench/bench.py run -p ripgrep,cargo -s warm,worktrees --cargo fork=target/release/cargo
python3 -I fork/bench/bench.py report ~/.cache/cargo-fork-bench/results/<run>.jsonl
python3 -I fork/bench/bench.py identity <run>-ripgrep-stock-manifest.json <run>-ripgrep-fork-manifest.json
```

Work, results and logs go to `~/.cache/cargo-fork-bench` (`--root`, or
`CARGO_BENCH_ROOT`). Projects are pinned in `projects.toml`. Every cargo is run
with the same rustc (`rustup which rustc`, or `--toolchain-bin`), with
`CARGO_*`/`RUSTFLAGS` from your environment removed.
`RUSTC` is passed explicitly, which bypasses the rustup proxy; `--through-proxy`
leaves it unset and puts rustup's proxies first on `PATH`, like a user whose
`rustc` is the proxy (needed to measure `fast-rustc`).

## Scenarios

| Scenario | Steps |
|---|---|
| `identity` | Non-incremental `build --all-targets` at a fixed path with a fixed `CARGO_HOME`, then every artifact is hashed. `identity` compares two variants, e.g. stock against the fork in stock mode (`--variant-env fork-stock:CARGO_FORK_MODE=stock`). |
| `paths` | Non-incremental `build` of one commit at two paths of different lengths (the second with seeding off), then every unit directory present in both is compared. A unit is *portable* if none of its outputs names the first checkout; every portable unit must be byte-identical (`path independence` line; `FAILED` otherwise). Units that name their checkout (debuginfo without `portable-debuginfo`, `env!` paths) are counted separately. |
| `cold` | `fetch` and `build` with an empty `CARGO_HOME` and target dir |
| `warm` | Build with an empty target dir, no-op build, edit and undo in a leaf crate and in a core crate, then `check`, `clippy` and `test --no-run` after the build |
| `branch` | Build, switch to an older revision, switch back |
| `concurrent` | `build`, `check`, `clippy` and `test --no-run` at the same time in one checkout, cold and after an edit |
| `worktrees` | Build N worktrees one after another, then `check` all N at once after an edit |
| `worktrees-parallel` | Build N fresh worktrees at the same time |
| `install` | `cargo install` with an empty `CARGO_HOME`, then `--force` |
| `objcache` | With an empty native object cache: build, then build a new clone, a new target dir and a new worktree. Each step records the cache's hits and misses (`objcache` in the record; meaningful for projects with C, e.g. `ripgrep-pcre2`, `c-heavy`) |

Projects in `projects.toml` may set `features` (passed to build, check, clippy
and test) and `env` (set for every cargo command). `repo = "local:<dir>"`
builds a small project kept under `fork/bench/` (committed once into a
mirror), such as `projects/c-heavy`.

## Metrics

Each step runs in a fresh child process that accounts for every process the
step starts:

- wall time;
- CPU time;
- peak memory of the largest process;
- **bytes written**;
- disk used, per path:
  - hardlinks are counted once;
  - on btrfs, also the bytes shared by reflinks;
- `Blocking waiting for file lock` messages, per command.

Logs are kept in `results/<run>-logs/`.

How bytes written are counted on each OS:

| OS | Scope | How |
|---|---|---|
| Linux | the step's process tree | `/proc/self/io`, which includes reaped children. Counted when pages are dirtied, not at writeback. |
| Windows | the step's job object | Includes pipe and console writes |
| macOS | the whole machine's disks | macOS has no per-tree counter, so use an idle machine |

Incremental builds are not byte-reproducible. In stock Cargo neither are
builds in different directories, because absolute paths end up in artifacts.
So stock-mode output identity is checked by the `identity` scenario, which
avoids both, and the fork's path independence (`portable-paths`) by the
`paths` scenario, which compares only the units that name no checkout path.

## In CI

`.github/workflows/fork-bench.yml` (manual: **Actions → Fork benchmarks → Run
workflow**) builds this ref's cargo per OS. It then runs one job per
OS × project × scenario, each comparing stock and fork on the same runner,
fails a shard if compiled output differs, and merges every shard into one
report in the run summary.

```sh
gh workflow run fork-bench.yml -f projects=ripgrep -f os=ubuntu-latest
```
