# Mechanisms: storage, scheduling, I/O, opt-in presets

Second research pass, 2026-12-06. This one is about mechanisms rather than the
landscape (see `2026-12-landscape.md`). The first local numbers are in
`## Baseline`. Where something was measured on the dev machine, it is marked
**(measured)**. The machine is an i7-13620H (6P + 4E cores, 16 threads), 15 GB
RAM, btrfs with `compress=zstd:1`.

## Baseline: stock Cargo 1.100.1, ripgrep 16.0.0, Linux btrfs (measured)

| Situation | Wall | CPU | Written | Notes |
|---|---|---|---|---|
| cold fetch / build | 5.6 s / 14.9 s | 1 / 70 s | 74 MB / 481 MB | |
| no-op build | 0.07 s | | 0 | |
| edit leaf, then undo | 1.35 s, 1.12 s | | 76 MB each | Undo rebuilds because freshness is mtime-based |
| edit core, then undo | 1.62 s, 1.42 s | | 100 MB each | |
| `check` after a full build | **9.8 s** | 28 s | 53 MB | Every dependency is checked again |
| `clippy` after check | 3.6 s | | 36 MB | Workspace crates checked again |
| branch switch / switch back | 12.4 s / 1.2 s | | 441 / 151 MB | |
| build + check + clippy + test at once | 19.7 s | | 753 MB | **12 lock waits** |
| worktree 2, 3, 4 (sequential) | ~8 s each | ~45 s each | ~480 MB each | Disk grows linearly: 0.39 → 1.52 GB |
| 4 worktrees building at once | 31.5 s | **351 s** (≈ 2× sequential CPU) | 1.9 GB | 13 lock waits; oversubscription (4 × -j16) |
| `cargo install` cold / `--force` again | 33 s / 16 s | 172 / 158 s | | Reinstall rebuilds everything |

The hardware agent measured cargo itself (290 units) **(measured)**:

| Build | Written |
|---|---|
| cold build | 3.1 GB |
| comment in the bin | 452 MB (the 428 MB binary is relinked) |
| comment in the lib | 1.26 GB |
| `cargo check` after an edit, i.e. what rust-analyzer does on every save | 111–126 MB, ~90% of it incremental `dep-graph.bin` + `query-cache.bin` rewritten whole |

At 10 worktrees each checking every 30 s, that is **~144 GB/hour**, enough to
wear out a 600 TBW consumer SSD in 1–2 years.

Artifacts compress 4–7× with zstd-1 (rlib 5.9×, `.o` 7.3×, debug binary 4.1×,
query-cache 3.4×, dep-graph 1.7×).

## Output identity facts (measured)

- Two non-incremental builds by the same cargo at the same path with the same
  `CARGO_HOME` match byte for byte (ripgrep, 101 artifacts).
- A different checkout path or `CARGO_HOME` changes **every** artifact, because
  absolute paths end up in debuginfo and in registry source paths. A shared cache
  therefore has to keep stock Cargo's paths, or prove that the output doesn't
  depend on them.
- Incremental builds are not reproducible: two fresh incremental builds differ.
- Codegen-unit count changes bytes.
- Frontend threads: 1 vs ≥2 changes `lib.rmeta`. Any count from 2 to 16 matched.
  Changing jobserver tokens, `-j` or LLVM thread counts does not change output.

## Storage and materialization

**Headline:** the cheapest copy is no copy.
- Pass store paths straight to rustc (`--extern`, `-L dependency=`).
- Run build-script and proc-macro binaries from the store.

That is zero bytes on every filesystem, and avoids EXDEV and hardlink limits.
Clone, hardlink and copy are only needed where a file must appear inside a
worktree: uplifted binaries, OUT_DIR, seeding.

In-place writers that make hardlinks unsafe:

| Writes in place (unsafe to hardlink) | Writes a new inode (safe) |
|---|---|
| mold (reuses the old output inode) | rustc rlib and rmeta (temp file + rename) |
| GNU `strip`, `objcopy` | rust-lld |
| Windows `link.exe` (cargo#8348) | GNU ld, gold |
| `codesign`, `install_name_tool` | |
| build scripts writing into OUT_DIR | |
| `cargo fix` (rewrites rmeta) | |

Rules that follow:
- Unlink outputs before running rustc for a unit.
- Never hardlink executables, `fingerprint/` or dep-info.
- Set mtimes explicitly.

Platform notes:
- **macOS.** XProtect/Gatekeeper rescans every new vnode. Clones are new vnodes,
  hardlinks are not: uv#18577 cost ~17 s per venv, and cargo#17847 moved uplift
  back to hardlinks for this reason. For executables prefer reference-in-place,
  then hardlink; never modify one in place.
- **overlayfs and network filesystems.** A hardlink from an overlayfs lower layer
  is a silent full copy-up. NFS, SMB, virtiofs and 9p pay a round trip per link.
  Detection must therefore use `statfs` `f_type`, not just error codes.
- **ZFS.** Block cloning had a corruption bug: 2.2.0 was broken and 2.2.1 disabled
  it. Treat ZFS < 2.2.2 as no-clone.
- **Windows.** FSCTL block cloning is ReFS-only, cluster-aligned, and the
  destination must be preallocated. On 24H2 Dev Drive, `CopyFileExW` (and so
  Rust's `fs::copy`) clones implicitly; exactly which APIs qualify is unconfirmed.
  pnpm skips clone on Dev Drive ("10× slower", pnpm#7145).
- **Bug in our tree.** `remove_with_permission_check`
  (`crates/cargo-util/src/paths.rs` ~L575) clears read-only on PermissionDenied.
  On Windows that un-protects the *shared* inode of a hardlinked store file.
- **Hardlink limits.** ext4 allows 65,000 links per file, NTFS 1,023. On `EMLINK`,
  copy to a new store inode.
- **Ownership.** `fs.protected_hardlinks` gives `EPERM` on store files owned by
  someone else, e.g. a CI cache restored as root.
- **Atomic insert.** Write `link(staged, objects/<hash>)`; EEXIST means success.
  Never overwrite another writer's object.

Detection:
- Cache the result per `(st_dev, mount id)` on Linux, per volume serial on
  Windows, per `f_fsid` on macOS.
- Pick the starting mode from the filesystem type, then confirm it on the first
  real file (as uv, Bun and pnpm do).
- After that, only EXDEV, EMLINK and ENOSPC mean "fall back"; any other error is a
  real failure.

Decision table (REF = reference the store in place, CLONE = reflink, clonefile or
ReFS clone, HL = hardlink to a read-only store object, CP = staged copy + rename):

| OS / filesystem | rlib/rmeta | Executables | incremental/ | OUT_DIR | Registry src |
|---|---|---|---|---|---|
| Linux btrfs/XFS/bcachefs/ZFS≥2.2.2 | REF→CLONE→HL→CP | REF→CLONE→CP (never HL) | per worktree; seed via CLONE if measured hits justify it | CLONE→CP | shared, read-only |
| Linux ext4, tmpfs | REF→HL→CP | REF→CP | per worktree, GC first | CP | shared |
| overlayfs (Docker) | REF from a volume/cache mount; CP if in a lower layer | REF→CP | per container | CP | cache mount |
| NFS/SMB/FUSE | REF read-only → `copy_file_range` → CP | CP to local disk | local only | CP | read-only share |
| macOS APFS | REF→CLONE→HL→CP | REF→HL→CLONE (no in-place edits) | per worktree | CLONE→CP | shared, hash-named |
| Windows NTFS | REF→CP (HL opt-in) | REF→CP (never HL) | per worktree | CP | shared, short paths |
| Windows ReFS / Dev Drive | REF→CopyFileExW→FSCTL→CP | REF→clone→CP | per worktree | clone→CP | on the Dev Drive |

**Budget.** Enforce the byte budget on logical bytes the fork wrote (store
objects + copies, tracked in the store index), not on `du`.
- Only REF, CLONE and HL meet "never write a duplicate".
- `incremental/` remains the one per-worktree consumer that needs caps and GC.
- FIDEDUPERANGE stays an opt-in `gc --dedupe`; the SSD writes are already paid by
  the time it runs.

## Scheduling and hardware

How it works today:
- Cargo runs one jobserver with `available_parallelism()` tokens.
- Priority is "number of transitive dependents", not the critical path, with an
  O(n) dequeue (`src/util/dependency_queue.rs:100-160`).
- In a trace-replay study of 17 projects, Cargo was a median 9.6% above optimal at
  4 cores and 2.3% at 16 (worst ~20%). Longest-remaining-path scheduling got 1.3%
  and 0.4%; even a 1-bit "long/short" estimate does almost as well
  (https://spirali.github.io/blog/cargo-scheduler/).

Hardware detection:
- `available_parallelism` is cgroup-quota aware but ignores `cpu.weight`, sees
  only one processor group on Windows (64 CPUs max), and doesn't distinguish P/E
  cores.
- Topology sources:
  - Linux: `/sys/devices/cpu_core|cpu_atom/cpus`.
  - macOS: `hw.perflevelN.*`.
  - Windows: CPU Sets `EfficiencyClass`.

Machine-wide pools (kache, mr-boxington):
- A slot-file lock per token, so a crash never leaks a token.
- A ticket queue with a foreground head start.
- Memory weight per crate learned from peak RSS.
- Linux PSI halves admission under memory pressure.
- Both delay rustc from inside `RUSTC_WRAPPER`. Neither feeds jobserver tokens,
  sets OS priority, handles P/E cores, or releases tokens while waiting on a lock.

Priority knobs:
- Linux: nice, `SCHED_IDLE`, `IOPRIO_CLASS_IDLE` (unprivileged).
- macOS: `PRIO_DARWIN_BG` / QoS classes.
- Windows: EcoQoS, `IDLE_PRIORITY_CLASS`.
- Memory-pressure signals: PSI, `kern.memorystatus_vm_pressure_level`,
  `CreateMemoryResourceNotification`.

Ranked mechanisms, all output-preserving unless marked:
1. **Crash-safe machine-wide token pool inside Cargo.** Slots are files under
   flock / LockFileEx. Each cargo feeds its local jobserver from the slots it
   holds, so rustc's frontend and LLVM threads draw from the machine pool. Wake
   waiters with futex or kqueue.
2. **Release tokens and slots while blocked** on a lock or on single-flight
   (#6747; the fix was reverted in #7201).
3. **Foreground before background.** Classify by command and by detected
   nice/QoS, reserve part of the pool for foreground, and optionally apply OS
   background priority to rust-analyzer/check work.
4. **Memory-aware admission.** Learn peak RSS per unit; throttle on pressure
   signals; on OOM-kill, retry that unit alone.
5. **Critical-path scheduling** from persisted unit durations, with a heap
   instead of the O(n) scan.
6. **Correct CPU detection** across cgroups, Windows processor groups and
   P/E/SMT topology.
7. **Write less.**
   - `write_if_changed` for fingerprints, dep-info and build-script output (it
     already exists at `paths.rs:243` but is used once).
   - Skip mtime rewrites when content is unchanged.
   - Reflink-first uplift; no fsync on scratch files.
   - Optional tmpfs scratch for incremental when RAM allows.
   - Recommend transparent compression on the build dir (4–7×).
8. **Built-in I/O and memory accounting** in `cargo report`.
9. *(conditionally output-preserving)* **More frontend threads for bottleneck
   crates**, only within the ≥2 regime and after a per-toolchain identity check.
10. *(opt-in)* **Codegen-unit and thread presets**, and turning incremental off for
    agent one-shot builds (incremental output isn't reproducible anyway).

## Opt-in presets (change output; off by default)

- No debuginfo / `line-tables-only` for dependencies.
- An opt-level for dependencies.
- Cranelift for local crates.
- `hint-mostly-unused`.
- `trim-paths` / `-Zremap-cwd-prefix`, which would let workspace units be shared
  across worktrees.
- Codegen-unit / thread presets.
- Incremental off for one-shot builds.
- **Binary hot-patching** (research item). Patch the existing binary instead of
  relinking: track function ranges, compile only changed functions, and redirect
  through jump stubs. Prior art: Dioxus subsecond and rustd (Cranelift splicing;
  no cross-function inlining); incremental linking (MSVC `/INCREMENTAL`, wild's
  plans). Dev builds only.

Each preset has to:
- be part of the fingerprint and the cache key;
- be checked so that it can't break compilation, e.g. `opt-level` interacts with
  `debug_assertions` / `overflow-checks` only if those are tied to the profile;
- be reported by `cargo -V` / `explain`.

### Preset design rules

The rules below come from the upstream sweep, checked against the code.

1. **A preset is a profile layer.** It sits between Cargo's built-in defaults and
   the user's `[profile]`; anything the user sets explicitly wins. Its effects go
   only into `Profile` fields hashed by `comparable()`
   (`src/workspace/profiles.rs:812-827`), so preset-on and preset-off artifacts
   coexist and are cached separately.
   - **Never use RUSTFLAGS.** They aren't in the metadata hash (#10839), and
     setting opt-level through RUSTFLAGS silently turns `debug_assertions` off
     (#14033).
2. **With no preset, `-C metadata` and `-C extra-filename` must equal stock
   Cargo's** for the same toolchain channel. The fork's own keys (content hashes,
   rustflags) go into the unit directory name only.
   - Upstream's dev default is `debug = line-tables-only` **on nightly only**
     (#17518, #17797; revert asked in #17788). "No preset" must follow that
     channel dependence.
3. **Use host/target deferral** like `DebugInfo::Deferred`, so presets don't build
   shared dependencies twice.
4. **Nightly-flag presets require explicit permission**
   (`allow-unstable-rustc-flags`). When used, scope bootstrap per crate with
   `RUSTC_BOOTSTRAP=<crate_name>` on the rustc command, never in build-script
   environments (proc-macro2/anyhow probes flip), and include it in the
   fingerprint.
5. **Show the active preset** in the `Finished` line. Don't apply presets to
   `install`, the publish verify step or `--release` unless the preset targets
   them.

| Preset | Contents | Risk tier |
|---|---|---|
| `lean-deps` | Dependencies `debug = line-tables-only` (or none); `split-debuginfo = unpacked` on Linux | A: debugging only |
| `ci` | `incremental = false`; dependency debuginfo none; strip debuginfo from test binaries | A |
| `fast-deps` | Dependencies `opt-level = 1` plus `build-override` opt-level 0 so proc macros stay fast; assertions and overflow checks unchanged | B: UB/timing-sensitive code can differ |
| `hint-unused` | `hint-mostly-unused` for a curated list (windows, aws-sdk-*) | B, nightly |
| `portable-paths` | `trim-paths` | B: `file!()`, panics, debugger lookup |
| `cranelift-local` | Cranelift for workspace members, with a deny-list and LLVM fallback for SIMD/asm | C: can trap at runtime |
| `unify` | Workspace feature unification | C: mutually exclusive features break |

Never offer `fmt-debug`, `location-detail` or `share-generics` as speed presets
(they change behaviour or break linking).

## Stalled or rejected upstream proposals worth carrying

Cost codes:
- **C**: touches Cargo only.
- **N**: needs nightly rustc.
- **R**: needs a rustc patch.

| Proposal | Idea | Why it stalled | Cost |
|---|---|---|---|
| #7396, #7437 | Critical-path scheduling from recorded timings | needs design; "persist timings in SQLite first" | C |
| #12912, #9157 | Memory-aware jobs, linker cap, load-average | Cargo can't see linker invocations | C |
| #17483, rust#160697 | `--jobs-frontend` for critical-path / last crates | balancing many rustcs unsolved | N |
| #17391, #7786, PR #17514 | Return jobserver tokens promptly / fairness | PR closed for policy reasons | C |
| #9019 | `-Zno-link` / `-Zlink-only` as a separate schedulable step | blocked on rust#141706 | N |
| #3501, #15422, PR #15627 | Reuse metadata between check and build | metadata incompatible; needs compiler work | R |
| PR #10998 | Resolve the real rustc once and skip the rustup proxy per call (10–30 ms each) | "fix in rustup" | C |
| PRs #17283, #17281, #17294 | Share `rustc -vV` probes; O(1) dispatch; skip lockfile compare when identical | "only first use" / policy closures | C |
| #6908, PR #13584 | Index cache in SQLite (fewer inodes; Windows Defender) | not near-term | C |
| #16062 | Streaming build scripts so `-sys` C builds pipeline | blocked on link-only | C(+N) |
| #2944 | Cache compiled doctests | no compiler API | C+N |
| #10839 | Keep artifacts for different RUSTFLAGS side by side (key the directory, not `-C metadata`) | unsupported | C |
| #14941 | Package verify as `check` (opt-in) | build catches more | C |
| #9741 | `cargo install a b c` in parallel | not implemented | C |
| #15969 | `[lints.clippy]` edits shouldn't rebuild `cargo build` | no shared state | C |
| #9931, #6835 | No full source scan on a build script's first run | first-run ambiguity | C |
| PR #14691 | mimalloc for Cargo itself | needs info | C |
| #12695 | No PDBs for build scripts / proc macros on Windows | linker unknown | C |
| rust#129102 | `-Zcache-proc-macros` | unsound for impure macros | N |

rustc already merged the prerequisite for early cutoff: the crate hash (SVH) is
now computed from encoded metadata (rust#154724, `-Zmetadata-crate-hash`, on by
default on nightly).
