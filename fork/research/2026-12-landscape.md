# Where Cargo spends time and disk, and what others do about it

Research snapshot, 2026-12-06, against upstream `17f7fa4` (stable 1.100, nightly 1.103).
It covers published data, upstream work, other Cargo forks and wrappers, and
techniques from other ecosystems. Numbers come from the linked sources; nothing
here has been measured on our side yet (see `## Measure first`).

**The rule for the fork: the compiled output stays the same.** No silent change of
opt-level, debuginfo, codegen backend, linker, panic strategy, path remapping or
feature unification. Wins have to come from caching, sharing, scheduling, I/O,
locking, fetching, resolution and storage. Anything that changes output may
exist only as an explicit opt-in.

## 1. Where the cost is

| Stage | What we know | Matters most in |
|---|---|---|
| Index / resolve | Sparse index made this sub-second when warm. | lockfile bump, `cargo update` |
| Download / extract | Downloads are parallel (HTTP/2 multiplexing); unpacking is serial and holds `DownloadExclusive` (`src/sources/registry/mod.rs:555`). Compiling while downloading was rejected upstream (#15997). Nothing published. | cold, CI, `cargo install` |
| Freshness | A no-op build is 0.15–0.6 s. Branch switches, new worktrees and moved paths cause false rebuilds because freshness uses mtime (`-Zchecksum-freshness` fixes this, still unstable). One RUSTFLAGS difference between tools churns the cache. | branch switch, worktrees, mixed tools |
| Build scripts / proc macros | Build scripts compiling C (ring ~13 s) and syn + derive sit on the critical path (~75 of 217 s in one cold build). macOS XProtect scans every new executable (0.5–3.9 s per build script). | cold, partially warm |
| Frontend / codegen | rustc's job. A parallel frontend is on by default on nightly (output-preserving). | everything |
| Link | LLD is the default on Linux since 1.90; linking is now ~2–5% of a rebuild. Each `tests/*.rs` file is a separate link. | test-heavy workspaces |
| Uplift | Hardlink, falling back to copy (`crates/cargo-util/src/paths.rs:606`); no reflink. rlibs are no longer uplifted (#17715). | cross-filesystem setups |
| **Lock waiting** | **More than 35% of 2025 survey respondents say IDE and Cargo blocking each other is a big problem.** rust-analyzer's check holds the build-dir lock, so `cargo run` and hooks wait (one waited over an hour). `-Zfine-grain-locking` deadlocks (#17508); upstream calls the design "not sound" and has paused it. Lock waiters keep their jobserver tokens (#6747). | agents, IDE + CLI, parallel commands |
| **Disk** | `target/` is 5–15 GB per project, 2–10 GB of intermediates per 30–100 MB binary. One agent setup: 26 worktrees came to 105 GB, and 457 ENOSPC events in 4,440 sessions (#16804). Incremental caches and debuginfo dominate. No GC for target or build dirs on stable. | worktrees, agents, long-lived machines |

Sources: [2025 compiler perf survey](https://blog.rust-lang.org/2025/09/10/rust-compiler-performance-survey-2025-results),
[LLD default](https://blog.rust-lang.org/2025/09/01/rust-lld-on-1.90.0-stable/),
[mac builds](https://nnethercote.github.io/2025/09/04/faster-rust-builds-on-mac.html),
[target size on nightly](https://blog.rust-lang.org/inside-rust/2026/08/18/reducing-target-dir-size-on-nightly/),
[#4282](https://github.com/rust-lang/cargo/issues/4282), [#17508](https://github.com/rust-lang/cargo/issues/17508),
[#16804](https://github.com/rust-lang/cargo/issues/16804), [#6747](https://github.com/rust-lang/cargo/issues/6747).

Nothing published breaks down cold fetch and extract time, `cargo install` time,
or incremental hit rates. We measure those ourselves.

## 2. What upstream already has (we build on it, not around it)

Stable:
- `build.build-dir` (1.91), with `{cargo-cache-home}` and `{workspace-path-hash}` templates.
- The per-unit build-dir layout `build/<pkg>/<hash>/{out,fingerprint,run}` (1.100, #16807).
- The split `.cargo-build-lock` (#16708).
- `check` not locking artifact-dir (#16230).
- rlibs no longer uplifted (#17715).
- Global cache GC for `~/.cargo` (1.88).
- `trim-paths` (1.101; changes output, so opt-in only).

Nightly, in `src/workspace/features.rs:861-922`:

| Flag | Notes | Fork's view |
|---|---|---|
| `fine-grain-locking` | `src/compiler/locking.rs` | Deadlocks; redesign it |
| `checksum-freshness` | Close to stabilization | Turn on by default once the stat fast path exists |
| `gc` / `cargo clean gc` | #17524 adds build-dir tracking | Extend to build-dir and CAS |
| `embed-metadata=no` | Saves 5–35% disk; stable-default PR #17533 | Default on |
| `section-timings`, `build-analysis` | `cargo report …` | Use for measurement and `explain` |
| `git=shallow-*,checkout` | | Default on where safe |

In flight upstream:
- **Cross-workspace cache** ([goal](https://goals.rust-lang.org/2026/cargo-cross-workspace-cache.html), [#5931](https://github.com/rust-lang/cargo/issues/5931)): PR [#17512](https://github.com/rust-lang/cargo/pull/17512) is a content-addressed store with hardlinks, dedup only, not yet serving hits. Prototypes in ranger-ross/cargo#32/#33 cut a 20-repo cold run from 13 min to 6.8 min (3.5 min warm).
- **Early cutoff / Relink Don't Rebuild**: [#17439](https://github.com/rust-lang/cargo/issues/17439), [goal](https://goals.rust-lang.org/2026/relink-dont-rebuild.html), rust#156940.
- **Build-dir default outside the workspace**: #16147.
- **dep-info placeholder paths**: #17571.

Stalled upstream, so open to us:
- Compile while downloading (#15997).
- Parallel source updates (#15934).
- Parallel manifest loading (#15676).
- Resolving features without downloading (#15834).
- `cargo install` reusing builds (#13259).
- Locking where all locks are taken first (#16657).

## 3. Other forks and tools

Read their code before designing each subsystem. Don't copy any wholesale.

| Project | Technique worth studying | Watch out for |
|---|---|---|
| [huacnlee/cargo](https://github.com/huacnlee/cargo) | Per-repo build-dir keyed by origin; global `shared-deps`; workspace units keyed by content (hash in the unit dir, not `-C metadata`); lock with try-exclusive, else wait shared, then reuse (fixes #17508); evidence-driven GC | Changes output (deps without debuginfo, Cranelift, forced `-Zremap-cwd-prefix` via `RUSTC_BOOTSTRAP`); ignores `--target-dir`; rereads every workspace file on every build; intrusive installer and self-update |
| [kache](https://github.com/kunobi-ninja/kache) | BLAKE3 content-addressed store; restore by reflink, then hardlink, then copy; machine-wide single-flight; memory-weighted, PSI-aware job permits with foreground priority; caches build-script *runs*; seeds incremental state | Wrapper overhead; Cargo's "Fresh" and a cache hit are tracked separately |
| [mr-boxington](https://github.com/jdx/mr-boxington) | **Check lane** (check/clippy never wait on build); in-flight dedup; build-script-run cache that spots undeclared git reads | Restored debuginfo keeps other checkouts' paths |
| [epicenter](https://github.com/TheAnalist/epicenter) | Vault of units addressed by Cargo's own hashes; seeds a per-job dir in 0.66 s | |
| [cargo-reapi](https://github.com/TamedTornado/cargo-reapi) | Strict eligibility rules; never caches links | |
| [corgi](https://github.com/ConradIrwin/corgi), [rime](https://github.com/swarnimarun/rime) | Sandboxed build scripts; byte budget enforced at write time; cached test results | corgi's feature unification changes output |
| [cargo-gc](https://github.com/leostera/cargo-gc), [cargo-spore](https://github.com/chirayuoli/cargo-spore) | GC of exactly the units the next build can't use; compress idle targets down to a "seed" | |
| [rust-compile-speed-patches](https://github.com/OmarAfet/rust-compile-speed-patches) | Public-API-hash early cutoff, byte-identical output (52 s → 19 s) | Needs a patched rustc |
| [Forge](https://github.com/0xtlt/forge) ([site](https://forge.prismsdk.dev/), v0.1.2, Nov 2026) | Cargo wrapper + store: `~/.forge/store` blobs by SHA-256 and unit manifests keyed by inputs (`crates/forge-tool/src/store.rs`); `clonefile` in/out, copy fallback; every read verified, corrupt entries quarantined; hardened store I/O (`O_EXCL`, no-follow, 0700, hex-only names); CoW-aware "bytes freed" accounting; small outputs inline as lz4. `worktree seed` copies, unit by unit, only units Cargo can judge from another directory (registry/git units, units with no checkout paths), rewrites build-script `OUT_DIR`, keeps mtimes, skips incremental, holds Cargo's locks (`worktree.rs`): second worktree 0.14 s vs 7.1 s (M4 Pro). C/C++ object cache via PATH compiler aliases (`native_cache.rs`) | Its own codegen backend (`rustc_codegen_forge`, aarch64 macOS first) changes machine code; benchmarks are from one machine; native Windows experimental. **Decision (2026-12-06): not adopted; Cranelift stays the fork's only alternative backend (opt-in `cranelift-local`)** |
| [blaze](https://github.com/indexable-inc/blaze), [rustd](https://github.com/DioxusLabs/rustd) | Replacement compilers / hot patching | Change output; not our lane |

Pitfalls these projects ran into, which we design for from day one:
- **Path-unit collisions.** DocSpring's worktree B ran A's code. Path units must be keyed by content.
- **Absolute paths in artifacts.** `CARGO_MANIFEST_DIR`, `file!()`, DWARF `comp_dir`, `N_OSO`, PDB, `OUT_DIR` in `include!`.
- **Undeclared inputs** to build scripts and proc macros.
- **Hardlinked files corrupted by in-place writers** (mold, LLVM, strip, signing).
- **Locks.** Windows lock downgrade stacks a second lock instead of downgrading; locks don't work on NFS; GC racing a build.
- **Toolchain identity.** Key on the rustc binary digest, not short `RUSTUP_TOOLCHAIN` names.
- **Silent miss rates** without an `explain` command.

## 4. Ideas from other ecosystems (all of them choose a mode adaptively)

| Source | Idea | Cargo stage |
|---|---|---|
| uv | Global versioned cache; clone/hardlink/copy install modes picked per filesystem; parallel streaming download + unzip; `cache prune --ci` | Unit cache, extract, CI |
| Bun | Fallback chain FICLONE → clonefile → hardlink → `copy_file_range` → copy; preallocate from the gzip size trailer; libdeflate; syscall minimization; binary *caches* but a text lockfile | Extract, materialize, index cache |
| pnpm | Content-addressed store + links; files in the store are read-only | Registry src, artifacts |
| Go | Action cache keyed by input hash; mtime refreshed on use at most hourly; trims unused entries after 5 days; `GOCACHEPROG` remote plugin; `(cached)` test results | Fingerprints, GC, remote, tests |
| Bazel / Buck2 | Action digests over a content-addressed store; daemon dedupes in-flight work | Concurrency, remote cache |
| Zig / ccache | Stat manifest (size, inode, mtime), falling back to a hash | Freshness |
| Turborepo / Nx | Replay task outputs, logs included | `cargo test` / clippy replay |

Filesystem matrix the fork must handle itself, with runtime probing and fallback:

| Filesystem | Reflink / clone | Hardlink | Notes |
|---|---|---|---|
| btrfs, XFS (reflink=1), bcachefs, ZFS ≥2.2 | FICLONE / FICLONERANGE | yes | CoW fragmentation; `chattr +C` candidates |
| APFS | `clonefile` | yes | XProtect scan on new executables |
| ReFS / Windows Dev Drive | block cloning (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) | yes | Defender; files locked while in use |
| ext4, NTFS, tmpfs | no | yes (NTFS too) | Hardlinks share mtime/inode → fingerprint by content, never write store files in place |
| NFS / SMB / overlayfs / across devices | no | often no | Copy (`copy_file_range` where possible); locks unreliable |

## 5. Requirements that GC-based designs miss

- **Disk stays bounded while everything is active.** huacnlee's fork, mr-boxington and
  cargo-gc all reclaim space *after* work goes idle. That does nothing for 15 or 100
  worktrees that are all actively building. Space has to be bounded when files are
  written:
  - an identical file is stored once and linked from every user;
  - a byte budget is enforced as the store is written;
  - scratch that only matters during a build (e.g. incremental session copies) stays
    out of long-lived storage.

  Target: N worktrees on nearly the same commit cost little more than one, with no
  sweeper running.
- **SSD wear is a cost.** A write-then-delete cycle burns drive endurance even when
  net disk use looks fine, and CoW filesystems amplify rewrites. Bytes written is
  therefore a primary metric next to time and disk used. Preferred order:
  1. don't produce it (cache hit);
  2. don't copy it (link or clone);
  3. don't rewrite what didn't change (skip identical writes, fingerprints,
     incremental state);
  4. only then delete.
- **Adaptive, not just probed.** Probing the filesystem once is the easy part.
  Each stage also adapts to load: how many threads and on which cores (P/E,
  SMT, cgroup quotas), memory pressure, I/O-bound vs CPU-bound phases, foreground
  vs background commands, and how many other cargo processes are running.
- **Opt-in presets for trade-offs.** Output-changing knobs ship as named, opt-in
  presets. Examples: no debuginfo for dependencies, an opt-level for dependencies,
  Cranelift for local crates, `hint-mostly-unused`, trim-paths. Each must be
  verified not to break compilation, and the fingerprint must account for it.
- **Ignored and rejected upstream proposals are in scope.** A maintainer's "not now"
  is not a "no" for this fork.

## 6. Direction (adaptive and output-preserving)

1. **Storage.** A three-tier unit store:
   - global and immutable for registry/git units, keyed by unit hash + rustc digest + host;
   - per repo identity for workspace units, keyed by content;
   - per checkout only for units bound to a path.

   Materialize by the best available mode (reflink → hardlink for immutable files → copy). Never hardlink what gets rewritten (executables, rmeta, incremental).
2. **Concurrency.**
   - Deadlock-free per-unit locks.
   - Cross-process single-flight.
   - A machine-wide, memory-aware job pool shared by every Cargo process, with foreground commands ahead of IDE checks.
   - A check lane.
   - Lock waiters release jobserver tokens.
3. **Freshness.**
   - Content-hash freshness with a stat-cache fast path, plus git tree IDs when the tree is clean.
   - Early cutoff on unchanged rmeta / public API.
4. **Fetch and extract.**
   - Index prefetch for the whole lockfile.
   - Streaming parallel download + decompress + extract.
   - Compile while downloading.
   - Parallel manifest loading.
   - A zero-copy binary index cache.
5. **Build scripts.** Cache their *runs* with declared inputs and a conservative eligibility set, and scan outputs for embedded checkout paths.
6. **GC.** Evidence-driven:
   - last use, refreshed at most hourly;
   - superseded variants expire first;
   - idle projects drop `incremental/` first;
   - inode-aware accounting;
   - a free-disk floor;
   - lock-aware deletion.

   `embed-metadata=no` on by default.
7. **Explainability.** `cargo explain`-style reporting of why each unit was rebuilt or missed.
8. **Later.** Test-result replay (opt-in) and a remote cache backend.

## 7. Measure first

Before any change, a benchmark harness in `fork/bench/`:
- **Projects:** small (ripgrep), medium (cargo itself), large workspace (zed / nushell or similar), heavy build scripts (one with ring/openssl-sys or similar).
- **Scenarios:**
  - cold (empty `CARGO_HOME` + target);
  - cold-with-registry;
  - warm no-op;
  - a one-line edit in a leaf crate and in a core crate;
  - branch switch;
  - lockfile bump;
  - new worktree #2..N;
  - N concurrent commands (build + check + clippy + test + check with rust-analyzer flags);
  - `cargo install` cold and again.
- **Metrics:**
  - wall time and CPU time;
  - time per stage (`-Zsection-timings`, `build-analysis`, our own spans for resolve, fetch, extract, fingerprint, lock wait);
  - peak RSS;
  - bytes written;
  - disk used (inode-aware);
  - output identity (hash every artifact against stock Cargo).
- **Filesystems:** btrfs (this machine), ext4 and XFS via loopback images, tmpfs. macOS / Windows via CI runners.
