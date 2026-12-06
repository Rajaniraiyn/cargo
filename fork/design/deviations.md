# Deviations from stock Cargo

This fork does not try to produce byte-identical output to stock Cargo. Much
upstream speed work is held back to preserve exact output, nightly-only status
or conservative defaults, and none of that is a goal here. What *is* a goal is
that nothing a user relies on breaks.

So every difference from stock Cargo is a named **deviation** with a tier. Each
can be switched off individually, and one switch turns them all off.

## What must match stock Cargo (in every mode)

1. **Program behaviour.** The user's own profile settings are honoured as
   written:
   - `cfg`s, `debug_assertions`, overflow checks;
   - panic strategy, features, opt-level, LTO.

   Defaults never change what the program does at runtime.
2. **No new build failures.** Build scripts and proc macros see the same
   environment. In particular `RUSTC_BOOTSTRAP` never reaches a build script,
   because crates like proc-macro2 and anyhow probe for nightly features.
3. **Debugging works.**
   - Debuggers find sources and can set breakpoints.
   - Backtraces have file:line.
   - `cargo run` / `test` binaries behave the same under gdb, lldb and VS Code.
4. **Interfaces.** These stay compatible with stock Cargo:
   - command-line flags and exit codes;
   - `Cargo.toml`, config files and `Cargo.lock`;
   - `--message-format=json` and `cargo metadata`;
   - where final artifacts appear (`target/<profile>/…`);
   - the environment given to build scripts and tests (`CARGO_MANIFEST_DIR`,
     `OUT_DIR`, `CARGO_BIN_EXE_*`, …).

   rust-analyzer, IDEs, cargo-nextest and other subcommands keep working.
5. **Explicit settings win.** `--target-dir`, `CARGO_TARGET_DIR`, `build.build-dir`,
   profiles and `-j` mean what they mean in stock Cargo; the fork only changes
   defaults.
   - A custom target dir is still optimized: artifacts appear where the user
     asked, but are materialized from the shared store by the best method the
     filesystem allows (reference, clone, link, copy), the way uv fills a
     virtualenv from its cache.
6. **The fork's own builds are deterministic.** Same inputs, same outputs, and
   ideally the same regardless of checkout path, because that is what lets
   worktrees share.

## What does not need to match

- Bytes of artifacts: rlib/rmeta/binary contents, symbol hashes and `-C metadata`.
- Where intermediates live: the build-dir layout, caches and the store.
- Path strings inside debuginfo, as long as debuggers still resolve them (item 3).
- Incremental-compilation internals.
- Which version of an unstable rustc feature is used, as long as items 1–3 hold.

## Tiers

| Tier | Default | Meaning |
|---|---|---|
| **default** | on; opt-out | Keeps items 1–6. Includes nightly or unfinished upstream features once the fork has completed and tested them. |
| **opt-in** | off | Can change program behaviour or debugging (e.g. dependency opt-level, Cranelift), or can break some builds (feature unification). Offered as named presets. |
| **stock** | — | `fork.mode = "stock"`: all deviations off. Must be byte-identical to stock Cargo of the same version; CI checks this. |

## Switches (proposed)

```toml
# .cargo/config.toml, or ~/.cargo/config.toml
[fork]
mode = "default"            # or "stock"
disable = ["shared-store"]  # opt out of individual default deviations
enable = ["fast-deps"]      # opt in to individual opt-in deviations
```

Environment equivalents are `CARGO_FORK_MODE`, `CARGO_FORK_DISABLE` and
`CARGO_FORK_ENABLE` (comma-separated). `cargo -V` shows the fork version and any
non-default deviation set. `cargo fork status`, or a similar command, lists every
deviation, its state and why.

Deviations that change artifacts are part of the fingerprint and cache keys, so
toggling one never mixes artifacts.

## Registry

Status: **planned**, **in progress**, **done**. Approaches tried for each, including failed ones, are logged in `attempts/<id>.md`. Each deviation lists its
verification (see `fork/bench`).

### Default (opt-out)

| ID | What changes vs stock | Basis | Status |
|---|---|---|---|
| `job-pool` | Every cargo process on the machine shares one memory-aware job pool; foreground commands go first; slots are released while waiting on locks | kache, mr-boxington; cargo#6747, #12912 | done (PR #1 via PR #6): waits on unit locks lend their slot; −6% CPU-s for 4 parallel worktrees on 4-CPU Linux; see `attempts/job-pool.md` |
| `scheduling` | Longest-remaining-path scheduling from recorded unit timings; O(1) dispatch | cargo#7396, #7437; Ada's study | planned |
| `locking` | Per-unit locks, deadlock-free by construction (snapshot, try-exclusive, single-flight reuse, oldest-waiter rule; the younger of two crossed rebuilds restarts with the whole-directory lock instead of failing); the build-dir lock and, for build/test/bench, the artifact-dir lock are shared, so `check` never waits on `build`; falls back to stock where locks don't work (NFS) | `-Zfine-grain-locking` + fix for #17508; huacnlee; `attempts/locking.md` | done (PR #2 via PR #6): crossed rebuilds restart instead of failing; generations switch under a momentary exclusive lock |
| `content-freshness` | Freshness by content hash with a stat cache, so undo, branch switches and new worktrees don't rebuild | `-Zchecksum-freshness`; Zig/ccache manifests | done (PR #3): stable rustc, no `RUSTC_BOOTSTRAP`; one previous generation per path unit; undo/switch-back 35 s → 0.24 s on cargo (Linux); gaps: old-style build scripts, macOS undo |
| `early-cutoff` | A unit dirty only because of its dependencies, and that reads only their metadata (`check` units, rlib-only libraries), isn't recompiled when every file rustc reads from them (the `--extern` rmeta/rlib/proc-macro dylib, build-script `output`) is byte-identical to what it was compiled against; it replays its messages like a fresh unit. Links (bins, tests, dylibs, proc macros) always rerun; rlibs whose build script passes native libraries aren't cut off | cargo#17439; rust#154724; Bazel/Buck2 output-keyed actions; `attempts/early-cutoff.md` | in progress (PR #10, draft): fires on build-script reruns with identical output, mtime-only rebuilds, unused dependencies, rustc's incremental metadata reuse (trailing EOF edits); not on ordinary source edits, which change the SVH and the rmeta (rustc encodes the file hash and byte-offset spans) |
| `shared-store` | Dependencies are built once per machine in a content-addressed store and used in place; workspace units are keyed by content across worktrees; byte budget enforced at write time. First step: seed a new worktree unit by unit from another checkout (Forge's `worktree seed`) | cargo#5931 / PR #17512; ranger-ross prototypes; kache; huacnlee; Forge | phase 1 done (PR #5): a new git worktree's empty build dir is seeded automatically from the sibling with the most matching registry/git units (reflink → hardlink rlib/rmeta → copy); per new worktree, ripgrep CPU −55%, written 446 → 252 MB, disk +0.35 → +0.25 GB; cargo CPU −45–57%, written 3.7 → 2.3 GB (Linux btrfs, `--jobs 4`); macOS similar; Windows seeds nothing yet (objects name their build dir); path units: done (PR #9): workspace and path units inside the workspace are seeded keyed by content (with `content-freshness` and `portable-paths`); other clones and copies without git are found through `$CARGO_HOME/.fork/checkouts`; ripgrep per extra worktree CPU 45 → 22 s (fork default) → 0.5 s (`portable-debuginfo`), written 426 → 239 → 1 MB; cargo CPU 432 → 142 → 99 s, written 3.56 → 2.21 → 1.95 GB (C build scripts `curl-sys`/`libnghttp2-sys` still rebuild and take the `cargo` crate with them); remaining: Windows MSVC with debuginfo (PDB), machine-wide store, budget |
| `portable-paths` | `--remap-path-prefix=<workspace root>=.` for units without debuginfo (`check`, release, and build scripts and proc macros in dev): workspace files, and code generated into `<ws>/target`, are named relative to the workspace root, so those units are byte-identical across checkouts. `CARGO_HOME` isn't remapped, so debuggers still step into dependencies. User remaps, `trim-paths` and coverage flags win. Units with debuginfo only with the opt-in `portable-debuginfo` | trim-paths (RFC 3127), `-Zremap-cwd-prefix`, Bazel/Buck2 execroot-relative paths, Go `-trimpath`, ccache `base_dir` | done (PR #9): no change to what debuggers read by default. ripgrep `paths` check: every unit that names no checkout path is identical at two paths; with `portable-debuginfo`, 63/63 units. See `attempts/portable-paths.md` |
| `build-dir` | Intermediates default to a per-repository directory outside the worktree; `target/` keeps final artifacts | cargo#16147; `{cargo-cache-home}` templates | planned |
| `lean-writes` | Unchanged fingerprints, dep-info and build-script output aren't rewritten; no mtime-only rewrites; reflink-first copies; no fsync on scratch | cargo `write_if_changed`; SSD-wear measurements | done (PR #3): `write_if_changed` and no mtime rewinds done; undo/switch-back write 0 B instead of 1.2 GB (cargo); reflink-first left to `shared-store`; no fsync calls existed |
| `embed-metadata` | `-Cembed-metadata=no` for rlibs (5–35% smaller target) whenever the rustc in use accepts it (1.101+, confirmed by a cached probe); dylibs keep their metadata, as upstream defers them | cargo#17533 (in FCP), rust#163436 | done (PR #4) |
| `nightly-debuginfo` | Dev profile `debug = line-tables-only` for dependencies, as upstream nightly does (#17518) | upstream nightly | planned; check item 3 |
| `fetch` | Overlapped, parallel download, extract and compile; index prefetch | cargo#15997, #15934, #15676 | planned |
| `fast-rustc` | When `rustc` on `PATH` is a rustup proxy and Cargo wasn't started by rustup, the real toolchain rustc is resolved once (`rustc --print sysroot`) and used for every rustc/rustdoc call; `rustc -vV` and target-info probes are cached across workspaces in `$CARGO_HOME/.fork/rustc-info` | PR #10998, PR #17283 | done (PR #4) |
| `gc` | Automatic GC of build dirs and the store within a budget, never touching units in use | cargo#17524, #13136; huacnlee; cargo-gc | planned |
| `install-reuse` | `cargo install` reuses the shared store; `install a b c` builds in parallel | cargo#13259, #9741 | planned |
| `cross-command-reuse` | `check`, `clippy` (dependencies) and `doc` (dependencies) use the units an earlier `build`/`test` left fresh: a check unit whose build twin (same package, target, profile, features, flags; `Test` mode for unit and integration tests) is fresh is replaced by it, and the remaining check units are checked against the twins, when that compiles less than the stock graph. Twins are never built in place of check units (the command falls back to the stock graph if one went stale before it was locked), never uplifted, and look like check units in JSON messages. Check graphs also give host units the debuginfo a build graph gives them, so proc macros and build scripts are shared between `check` and `build` | `-C metadata` hashes the mode; an rlib's metadata is a superset of a check rmeta; `attempts/cross-command.md` | done (PR #8): ripgrep `check` after `build` 7.5 s → 0.12 s, RA-style `check --all-targets` after `test --no-run` 2.8 s → 0.12 s; cargo `check` after `build` 288 → 0 units, RA-style after `test` 20 → 1; not done: members under clippy, `--release`/dev host units, feature differences (→ `unify`) |
| `native-object-cache` | C/C++/asm objects compiled by build scripts come from a machine-wide cache (`$CARGO_HOME/.fork/objcache`): cargo puts compiler-named links to itself first on build scripts' `PATH` and runs as a caching shim (depend mode: one compile with `-MD`/`/sourceDependencies` on a miss, no compiler on a hit). Checkout-specific dirs are normalized in keys; objects are never modified and are only shared where byte-identical (entries are pinned to every directory the object, including compressed ELF debug sections, contains). Respects existing compiler caches; any cache error runs the compiler | Forge (PATH compiler aliases), ccache depend mode, sccache | done (PR #7): C-heavy graph (aws-lc, libgit2, sqlite, zstd, ring), new clone or target dir with a warm cache: wall −47%, CPU −49%, 78% hits (Linux btrfs, `-j4`); ripgrep+pcre2 30/30 hits; headers that would shadow a cached one are probed on every hit (replayed include search: avg 143 stats, 0.2 ms per hit on c-heavy); Linux tested, macOS and Windows/MSVC untested; gaps: compilers by absolute path, `cl.exe` outside a Developer Prompt, `-MMD` (make/autotools, openssl-src), `-g` objects naming `OUT_DIR` headers (libgit2-sys) shared only within one target dir (portable-paths leaves `CARGO_TRIM_PATHS_REMAP` empty for build scripts), new files in the compiler's own include dirs |

### Opt-in (presets)

| ID | What changes | Risk |
|---|---|---|
| `lean-deps` | No debuginfo for dependencies | Can't step into dependencies |
| `ci` | Incremental off; no dependency debuginfo; test binaries stripped | Debugging |
| `fast-deps` | Dependencies at `opt-level = 1`; host-only units (proc macros, build scripts) stay at opt-level 0 | UB- or timing-sensitive code can behave differently |
| `hint-unused` | `hint-mostly-unused` for a curated list of huge crates | Slower if the crate is mostly used |
| `cranelift-local` | Cranelift for workspace crates, LLVM fallback for a deny-list. The only alternative backend the fork offers (not Forge's) | Unsupported intrinsics trap at runtime |
| `unify` | Workspace-wide feature unification | Mutually exclusive features break |
| `dedupe-deps` | Resolver prefers versions already in the graph, so fewer duplicate crates compile | `Cargo.lock` differs from stock resolution |
| `hot-patch` | Dev builds patch the running binary's changed functions via jump stubs instead of relinking | Research; dev builds only |
| `portable-debuginfo` | `portable-paths` for units with debuginfo too: `DW_AT_comp_dir = "."`, so dev workspace units are shared across worktrees (ripgrep: each extra worktree 22 → 0.5 CPU-s, 239 → 1 MB written) | Debuggers find workspace sources only when started in the workspace root (gdb verified), or with CodeLLDB (`relativePathBase`) or a source map (`directory <ws>`); breakpoints and backtraces work from anywhere. Not on MSVC (`split-debuginfo = packed`) |

## Verification

| Check | What it proves |
|---|---|
| **stock identity** | `fork.mode = "stock"` vs stock Cargo, byte for byte (`fork/bench` `identity` scenario) |
| **path independence** | Fork default builds of one commit at two different paths are identical, so sharing is sound |
| **behaviour** | Projects' own test suites pass under the fork defaults; Cargo's test suite passes |
| **debugging** | Breakpoints and backtraces resolve to source under gdb/lldb, in each tier |
| **fork footprint** | Dependency count, build time, binary size and install time of the fork itself are tracked per release |
