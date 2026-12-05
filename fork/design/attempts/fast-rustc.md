# fast-rustc attempts

## Resolve the real rustc through `rustc --print sysroot` once (2026-12-06, branch `dev/fast-rustc`, adopted)

Status: adopted

- **Idea:** when `rustc` on `PATH` is a rustup proxy, spend one proxy call per
  cargo invocation to learn the toolchain (`rustc --print sysroot`, run in the
  workspace root so `rust-toolchain.toml` and directory overrides apply), then
  use `<sysroot>/bin/rustc` and `rustdoc` for every call. Rustup's proxy is
  detected as a `rustc` on `PATH` that sits next to a `rustup` of the same size
  (proxies are links or copies of it; a version manager's shim or a real
  compiler doesn't match). Anything uncertain does nothing: `RUSTC`,
  `build.rustc`, either wrapper, `RUSTUP_TOOLCHAIN` already set (upstream's own
  shortcut in `GlobalContext::get_tool` handles that), a sysroot that isn't
  `<RUSTUP_HOME>/toolchains/<name>` (a linked toolchain), or `bin/rustc`
  missing. Every rustc/rustdoc process gets what the proxy would have set:
  `RUSTUP_TOOLCHAIN`, `RUSTUP_HOME`, and `<sysroot>/bin` first on `PATH`.
  Those variables are left out of the rustc-info cache keys because the rustc
  fingerprint already implies them.
- **Where:** `src/util/fast_rustc.rs`, `GlobalContext::{fast_toolchain,
  get_tool, load_global_rustc}`, `Rustc::{new, process*}`,
  `Compilation::rustdoc_process`, `cargo doc`, `cargo fix`.
- **Result:** tests in `tests/testsuite/fork_fast_rustc.rs` use a fake rustup
  (proxy, `rustup`, and toolchain `rustc` that log every call): the proxy is
  called once (the sysroot probe) and never for compiling; stock mode, an
  explicit `RUSTC`, `fast-rustc` disabled, or a non-rustup `rustc` leave the
  proxy in use; the toolchain the proxy names is the one that runs. Micro
  measurement on this machine, 200 runs each, noisy (other builds running):
  `rustc -vV` through the proxy median 19.1 ms vs 11.0 ms directly;
  `--print=sysroot` 23.3 vs 16.3 ms. So about 7-8 ms saved per rustc call.
  ripgrep through the proxy (`bench.py --through-proxy`, `-j4`, 3 repeats,
  noisy machine): empty-target build wall 15.14 s (fork) vs 15.16 s (fork,
  stock mode), CPU 48.6 s vs 48.4 s; no-op build 0.09 s vs 0.06 s. That is
  no measurable difference: ripgrep needs on the order of 100-150 rustc calls,
  so the expected saving is about 1 CPU-second of 48, spread over four jobs.
  A first single run showed the fork 30% slower; it was machine noise (other
  agents building) and vanished with repeats.
- **Why the gain is small here:** rustup's proxy costs only about 8 ms on a
  fast machine with a warm page cache, and the no-op build was already fully
  cached (the rustc info cache works through the proxy because
  `resolve_executable("rustc")` hashes the proxy binary). It should matter
  more on slow disks, Windows (process start plus antivirus) and macOS.
- **Revisit when:** measured on Windows/macOS, or on a big workspace (hundreds
  of units) where per-call overhead multiplies.

## `rustc --print rustc-path` as in rust-lang/cargo#10998 (2026-12-06, abandoned)

Status: abandoned

- **Idea:** ask rustc itself for its real path, as the upstream PR did.
- **Why not:** reading PR 10998: the path print adds a fourth rustc process to
  start-up (bjorn3), the maintainers wanted measurements, and the author's own
  numbers were noise-level or negative until the call was also cached. It is
  also not available on stable, so it can't be relied on. `--print sysroot` is
  stable, is already in cargo's own probe set, and `<sysroot>/bin/rustc` is the
  same binary. Combining `--print=verbose-version` and `rustc-path` in one call
  (the PR's last idea) needs `-Zunstable-options`.
- **Revisit when:** `rustc -vV` reports the full path (it hurts reproducible
  builds if hashed into `-C metadata`, so unlikely).

## Cache the proxy's answer across invocations (2026-12-06, abandoned)

Status: abandoned

- **Idea:** skip even the one sysroot probe by caching which toolchain the
  proxy chose.
- **Why not:** the answer depends on the directory (`rust-toolchain.toml`,
  `rustup override`), on `rustup default` and on environment, none of which is
  cheap and safe to key on. One ~15 ms call per invocation is the price of never
  changing which toolchain runs.

## Probe the toolchain in a second directory to prove it is cwd independent (2026-12-06, abandoned)

Status: abandoned

- **Idea:** rustc for dependencies runs in the registry source directory, not
  the workspace root, so check the proxy gives the same answer there.
- **Why not:** it doubles the probe cost. A build where those two directories
  resolve to different toolchains is already broken in stock Cargo (an rlib
  from one rustc fed to another fails), so resolving everything with the
  workspace root's toolchain cannot create a new failure.

## Share `rustc -vV` and target-info probes in `$CARGO_HOME/.fork/rustc-info` (2026-12-06, adopted)

Status: adopted

- **Idea:** like rust-lang/cargo#17283, a user-wide cache. One JSON file per
  rustc fingerprint (rustc path, size, creation and modification time, plus
  wrapper binaries and rustup env as in the per-target-dir cache). Entries are
  keyed by the command line, its explicit env, and a hash of the environment
  variables that change `--print` output (`RUSTC_BOOTSTRAP`, `RUSTUP_*`,
  `RUST_TARGET_PATH`, `SDKROOT` and the deployment targets). A new cache
  (target dir) is seeded from the shared file, and what a run learns is merged
  back with an atomic rename on exit. Commands that mention a `.json` target
  spec or an `@argfile` are never shared, because their output depends on file
  contents. Only used when `CARGO_CACHE_RUSTC_INFO` isn't `0`.
- **Where:** `src/util/rustc.rs` (`SharedCache`).
- **Result:** tests: a second workspace and a second target dir have no
  cache misses and log "seeding rustc info cache"; different `RUSTFLAGS`
  miss; stock mode and `CARGO_CACHE_RUSTC_INFO=0` create no shared file. The
  existing `rustc_info_cache` tests still pass.
- **Failure and fix:** the first version shared for wrapped and custom rustcs
  too, and two existing tests failed on CI (`build::rustc_wrapper_queries`,
  `cfg::bad_cfg_discovery`): the key doesn't see a custom rustc's own
  environment (`FUNKY_MODE`), and the wrapper and workspace-wrapper roles hash
  alike. Stock only escaped because the target dir doesn't exist when its cache
  is first written. Now the shared cache is used only for the plain toolchain
  rustc (no `RUSTC`, `build.rustc`, or wrapper).
- **Limit:** a run saves the shared file when its cache is dropped, so the
  first cargo that creates a target dir may probe `-vV` twice (the early
  `Rustc` created before the target dir exists, and the later one) before the
  file exists. Old fingerprints are never deleted (a few KB each); `gc` should
  own that.
- **Revisit when:** probes depend on something not in the key; add it to
  `SHARED_ENV`.

## Run the whole testsuite as stock Cargo (2026-12-06, tried and reverted)

Status: abandoned

- **Idea:** deviations change command lines and files that thousands of tests
  assert on (the `embed-metadata` flag on a beta or nightly rustc, the shared
  cache directory), so make `cargo-test-support` set `CARGO_FORK_MODE=stock`
  and let deviation tests turn theirs on.
- **Failure:** eight `cargo_config` tests print the environment variables that
  may affect config, so the new variable showed up in their snapshots (CI).
  After merging `main`, the harness already had its own switch
  (`__CARGO_FORK_TEST_MODE`: the suite runs with deviations on, and one CI job
  runs it in stock mode), and `fork_freshness` depends on that, so the stock
  default was dropped. `fork_fast_rustc` tests set `CARGO_FORK_MODE`
  explicitly either way.
- **Revisit when:** beta/nightly CI rows show existing tests that assert the
  rustc command line and break under `embed-metadata`.

## Known gaps

- On Windows the dylib search path variable is `PATH`, which Cargo overwrites
  for rustc, so the `<sysroot>/bin` entry is lost there. Nothing in the
  toolchain needs it (rustc finds its DLLs next to itself); nested `cargo` calls
  from proc macros would see the caller's `PATH`.
- `RUSTC` given to build scripts is the resolved real path (also better for
  `autocfg`-style probes), not the proxy.
