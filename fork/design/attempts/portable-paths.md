# portable-paths

Goal: a unit built in two checkouts at different paths gives interchangeable
artifacts, so worktrees, clones and copies can share them (`shared-store`),
without breaking what `deviations.md` says must match stock Cargo. Item 3
(debugging) matters most.

Code:
- `src/compiler/portable_paths.rs` decides, per unit, whether to remap.
- `build_base_args` adds the flags.
- `compute_metadata` adds a hash marker.
- Seeding is extended in `src/compiler/seed/`.

Tests are in `tests/testsuite/fork_portable_paths.rs`. Measurements use the
`fork/bench` `worktrees` and `worktrees-parallel` scenarios, plus the new
`paths` scenario.

## How others do it (research, 2026-12-06)

Only what matters for Rust and Cargo.

- **Bazel.**
  - Every action runs in the execroot, with paths on the command line
    relative to it. The action key (command line plus input digests) then has
    no machine path in it, so the remote cache is shared across machines and
    checkouts.
  - C/C++ toolchains add `-fdebug-prefix-map=<execroot>=.` (or
    `/proc/self/cwd`), so `DW_AT_comp_dir` is relative.
  - `rules_rust` passes `--remap-path-prefix=${pwd}=` (the process wrapper
    substitutes `${pwd}`), so Rust paths are execroot-relative too.
  - Path mapping (`--experimental_output_paths=strip`) also strips the
    configuration segment from output paths, so actions in different
    configurations share cache entries. It is the same idea applied to the
    output tree.
  - The debugging story is "run the debugger from the execroot, or
    `set substitute-path`". Bazel accepts that cost.
- **Buck2.** Actions run from the project root with relative paths, and the
  prelude's Rust rules remap the working directory away. Remote execution
  requires it. Debugging needs a source map, like Bazel.
- **Go.**
  - `-trimpath` removes file system paths from the binary. Files are recorded
    as `module@version/file` or `GOROOT`-relative.
  - Without `-trimpath`, the build-cache action ID hashes the package
    directory (`dir <path>`), so the cache is per path. With it, the
    directory is left out and the cache is shared across checkouts.
  - Build IDs (`actionID/contentID`) also give content-based cutoff.
  - Delve needs `substitute-path` for trimmed binaries. Go makes trimming
    opt-in for exactly this reason.
- **ccache.**
  - `base_dir` rewrites absolute paths below it on the command line to
    relative ones before hashing, so checkouts share hits.
  - `hash_dir` (on by default) hashes the cwd when `-g` is used, because the
    cwd ends up in `DW_AT_comp_dir`. The docs say to turn it off only together
    with `-fdebug-prefix-map=<dir>=.`.
  - In short, ccache keeps sharing and debuggability apart: relative paths
    are needed for both to hold.
- **sccache.**
  - For Rust, the README warns that absolute paths must match for a hit,
    including `$CARGO_HOME/registry`. Everyone must build at the same path.
  - Newer releases add `basedirs`, in the spirit of ccache's `base_dir`, to
    strip prefixes before hashing.
  - sccache doesn't change what rustc writes into artifacts, only the key.
    A hit at another path still names the original checkout in debuginfo.
    That is the hazard seeding's path check exists for.
- **Nix.** It doesn't remap. It fixes the path:
  - Builds run in a sandbox at a fixed build directory (`/build`, or
    `/tmp/nix-build-…`).
  - Outputs refer to `/nix/store/<hash>-…` paths that are the same on every
    machine.
  - Content-addressed derivations (experimental) add early cutoff.
  - Fixing the path needs mount namespaces, which Cargo can't use on all
    platforms, and two worktrees can't build at the same path at once.
- **Relocation by fixed-length placeholder.**
  - rpm's `debugedit`, conda and Spack build at a long padded prefix, then
    rewrite it in place to the real, shorter path at install time. They pad
    with `/` or NUL so lengths don't change.
  - This keeps absolute paths for debuggers. The cost is rewriting bytes
    inside every artifact.
  - Considered below (rejected for now).
- **rustc.**
  - `--remap-path-prefix FROM=TO` (stable since 1.26): the last matching rule
    wins. Measured on 1.100.1:
    - it applies to `DW_AT_comp_dir`, to source paths in debuginfo and rmeta,
      and to `file!()`;
    - rustc's `.d` dep-info keeps local paths (good: Cargo reads them).
  - `--remap-path-scope` is stable in 1.100. The scopes are `macro`,
    `diagnostics`, `documentation`, `debuginfo`, `coverage`, `object` and
    `all`.
    - **Finding:** rmeta keeps the local (unremapped) path of every source
      unless *all* scopes are remapped. Even
      `macro,diagnostics,debuginfo,coverage` leaves it. This is presumably so
      that a later crate can still expand `file!()` or show diagnostics in an
      unremapped scope.
    - So portable rmeta needs the default scope, `all`.
  - `-Zremap-cwd-prefix=TO` (nightly) remaps only the working directory. That
    is what `<workspace root>=.` amounts to for workspace members.
- **Cargo `trim-paths`** (RFC 3127, `-Ztrim-paths`, tracking issue
  cargo#12137). It is still unstable in Cargo, but implemented in this tree
  (`src/compiler/trim_paths.rs`).
  - The mapping:
    - workspace → `.`;
    - registry → `/cargo/registry/<id>`;
    - git → `/cargo/git/<id>/<rev>`;
    - path dependencies outside the workspace → `/cargo/deps/<name>-<ver>`;
    - build dir → `/cargo/build-dir`;
    - sysroot → `/rustc/<hash>`.
  - It sets `CARGO_TRIM_PATHS` for build scripts, so `cc` can pass
    `-ffile-prefix-map`.
  - It writes an "unremap file" (`<artifact>.trim-paths.json`) beside final
    artifacts, so tools can map back.
  - Upstream's plan is `trim-paths = "object"` for release by default and
    `"none"` for dev. Upstream itself keeps dev builds unremapped because of
    debuggers.
  - `-C metadata` skips hashing the paths of path dependencies outside the
    workspace when trim-paths is on, but the unit directory (`unit_id`) still
    hashes them.
  - Related: cargo#5931 (per-user artifact cache), cargo#17309/#17366
    (bootstrap's workspace remap, `__CARGO_RUSTC_BOOTSTRAP_WS_REMAP`).

Takeaways for this fork:
1. Relative paths, not tokens, wherever a path should still resolve.
   Workspace sources relative to the workspace root resolve for rustc's
   working directory, Cargo's dep-info, rust-analyzer and a debugger started
   in the root. A token (`/cargo/build-dir`) resolves nowhere.
2. Don't remap what is already the same in every checkout on a machine
   (`CARGO_HOME`, the sysroot). Remapping it would only cost debuggers.
3. Every system that shares artifacts across paths either fixes the path
   (Nix) or gives up absolute debug paths (Bazel, Buck2, Go `-trimpath`,
   ccache `hash_dir=false`). None keeps both without rewriting bytes
   (debugedit, conda).

## Where checkout paths enter a unit (measured, 2026-12-06)

The small project is in `~/.cache/pp-exp` (deleted afterwards):
- a workspace with a library, a binary, and a member whose build script
  generates code that is `include!`d;
- a path dependency outside the workspace;
- `serde` with `derive`, and `anyhow`.

It was built non-incremental, with stock Cargo 1.100.1, at `…/a` and
`…/bb-longer`, and every file in `target/` was compared. The same was then
done through a `RUSTC_WRAPPER` that adds remap flags, so Cargo's own hashes
stay the same.

| Source | Where it shows up | Stock: differs across paths? | With `<ws>=.` (scope `all`) | Handled |
|---|---|---|---|---|
| rustc cwd = workspace root (workspace members) | DWARF `DW_AT_comp_dir`; the working dir rmeta resolves relative sources against | yes: every workspace rlib/rmeta | identical | remapped |
| Workspace sources | passed relative (`lib1/src/lib.rs`), so `file!()`, diagnostics and DWARF names are relative already | no | no change (`file!()` output unchanged, verified) | — |
| Registry and git sources (`CARGO_HOME`) | absolute in DWARF, rmeta and `file!()`; rustc cwd = package root | no (same `CARGO_HOME`) | unchanged | deliberately not remapped (debuggers step into deps) |
| `OUT_DIR` of a build script below the workspace (`include!(concat!(env!("OUT_DIR"), …))`, e.g. serde's `private.rs`) | absolute in rmeta, DWARF and `file!()` of generated code | yes | identical (`./target/debug/build/…`) | remapped through the workspace rule; build dir outside the workspace: not remapped, so non-portable |
| `env!("OUT_DIR")` / `env!("CARGO_MANIFEST_DIR")` / `CARGO_BIN_EXE_*` / `CARGO_TARGET_TMPDIR` used as values | string literals in `.rodata` | yes | unchanged (values are program behaviour) | detected as non-portable (path search) |
| `# env-dep:` lines in rustc's `.d` | Cargo drops env vars it sets itself (`OUT_DIR`, `CARGO_MANIFEST_DIR`) from fingerprints (`translate_dep_info`) | no effect on fingerprints | — | values caught by the path search instead |
| rustc's `.d` dep-info | absolute paths of the build dir and of `OUT_DIR` files | yes | rustc doesn't remap `.d` (good: Cargo resolves it) | rewritten while seeding |
| Cargo's encoded dep-info (`fingerprint/dep-*`) | paths relative to package, workspace or build root | no | — | — |
| Fingerprint of a path package (stock: newest mtime plus relative path) | `Precalculated` in `run-build-script-*` and its dependents | yes (mtime) | — | content-freshness makes it a content hash; generation nonces differ per build and are copied along |
| Unit directory / `-C metadata` of path packages inside the workspace | `stable_hash(ws_root)` hashes the relative path | no | — | — |
| Same, for path dependencies outside the workspace | absolute path hashed | yes (different dirs) | — | not handled: such units and their dependents are rebuilt |
| `-L`, `--extern`, `--out-dir` (absolute build-dir paths) | rustc command line only | no effect on artifacts (measured) | — | — |
| Split debuginfo (`.dwo` names, ELF) | `DW_AT_GNU_dwo_name` absolute in the build dir | yes | would be relative to rustc's cwd, which is wrong for registry units | not remapped when split debuginfo is on (non-Apple) |
| macOS `unpacked` debuginfo | the linker writes OSO paths (absolute, local build dir) into the final binary; DWARF stays in the objects | — | objects get comp_dir `.` | CI (macOS aarch64): seeding refuses linked outputs (dev bins, proc-macro dylibs) because they name the other checkout; libraries are seeded |
| MSVC CodeView `S_OBJNAME`, PDB path | object and PDB paths in the build dir | yes | unknown whether rustc remaps `S_OBJNAME`; the PDB path comes from the linker | untested (no Windows here); the path search keeps it safe |
| Proc-macro dylibs | built without debuginfo in dev (`build-override`); compressed rmeta | no workspace path left once remapped | identical | remapped by default |
| Final binaries | DWARF of every crate linked in | yes | identical with `portable-debuginfo` | default: dev binaries keep absolute paths |

`gen`'s fingerprints differed in stock mode only by mtime. With the fork
default they differed only by `dep_gens`, content-freshness's per-build
generation nonce.

## Remap the workspace root to `.`, by default only without debuginfo (2026-12-06, branch `dev/portable-paths`, adopted)

Status: adopted

- **Idea:** `--remap-path-prefix=<workspace root>=.` for every unit, in
  rustc's default scope (`all`). Only `all` drops local paths from rmeta (see
  the research). For workspace members `.` is rustc's own working directory,
  so every remapped path still resolves for Cargo's dep-info handling,
  rust-analyzer, IDE click-through of diagnostics, and debuggers started in
  the workspace root. Both spellings are passed if the root is reached
  through a symlink, since rustc's cwd comes from `getcwd`.
- **Where:**
  - `src/compiler/portable_paths.rs` (`applies`, `remap_args`);
  - `build_base_args` adds the flags after trim-paths;
  - `compute_metadata` hashes `fork-portable-paths-v1` into remapped units,
    so remapped and plain artifacts never share a directory or symbols;
  - `fork.rs` adds `portable-debuginfo` (opt-in).
- **Default only without debuginfo:** `check` units, profiles with
  `debug = 0` (release), and in dev the build scripts and proc macros
  (`build-override` has no debuginfo).
- **Units with debuginfo:** these get relative `DW_AT_comp_dir = "."`.
  Verified with gdb 16 on Linux:
  - From the workspace root, everything works: breakpoints by
    `file:line` and by function, `bt`, `list`, `info source` resolving to the
    right checkout, and code generated into `OUT_DIR`.
  - From another directory, breakpoints and backtraces still work, but
    `list` says `No such file or directory`. gdb resolves a relative comp
    dir against its own cwd, not against the binary.
  - Stock finds sources from anywhere, so this breaks policy item 3 for
    one way of debugging. That piece is therefore the opt-in
    `portable-debuginfo`.
  - `RUST_BACKTRACE=1` shows `./app/src/main.rs:6:39` from any directory
    (stock shows it relative to the cwd: `./…` from the root,
    `./home/…/app/src/main.rs` from `/`). File and line are kept either way.
  - lldb is not installed here; untested. CodeLLDB resolves relative paths
    against `relativePathBase`, which defaults to the VS Code folder, so VS
    Code should work when the folder is the workspace root.
- **Program behaviour:**
  - `file!()` in workspace members is unchanged (already relative,
    verified).
  - It changes only for files below the workspace given by absolute path:
    code generated into `<ws>/target`, now `./target/…`. Like upstream's
    trim-paths `object` scope, this is treated as debug information (it
    appears in panic messages).
  - Values (`env!`) are never touched.
- **Explicit settings win.** No remap when the profile sets `trim-paths`,
  when RUSTFLAGS or `cargo rustc` arguments contain `--remap-path*`,
  `-Zremap*`, `instrument-coverage` or `profile-generate`, with `-Zroot-dir`,
  or with bootstrap's workspace remap.
- **Docs:** `cargo doc` reads the check-mode rmeta of dependencies. The
  `[src]` links of an inlined re-export across workspace crates are the
  same as stock (checked).
- **Result:** see `## Results`.

## Remap only the `debuginfo` scope (2026-12-06, measured, failed)

Status: failed

- **Idea:** keep diagnostics, `file!()` and docs exactly as stock by
  remapping only `--remap-path-scope=debuginfo` (or
  `debuginfo,diagnostics`, or `object`).
- **Result:** with each of these, rmeta still contains
  `/…/a/ws` and `/…/a/ws/lib1/src/lib.rs`, and the `OUT_DIR` path of
  serde_core's `private.rs`. Every workspace rmeta and rlib still differed.
  `macro,diagnostics,debuginfo,coverage` didn't help either. Only `all`, or
  no scope flag, drops them.
- **Why:** rmeta keeps a source file's local path for any scope that isn't
  remapped, so a later crate can still use it (expanding a macro's `file!()`,
  for example).
- **Revisit when:** rustc encodes per-scope names in rmeta, or a scope that
  covers rmeta alone appears.

## Remap the build dir and path dependencies to tokens, as trim-paths does (2026-12-06, considered, rejected)

Status: rejected

- **Idea:** `<build-dir>=/cargo/build-dir` and
  `<path dep>=/cargo/deps/<name>-<ver>`. This would make units that include
  `OUT_DIR` code portable even when the build dir is outside the workspace,
  and make path dependencies outside the workspace portable.
- **Why not:** a token resolves nowhere.
  - Diagnostics in generated code (prost, bindgen output) would name
    `/cargo/build-dir/…`, which an IDE can't open. That touches policy
    item 4.
  - Debuggers couldn't find generated sources from anywhere.
  - With the build dir inside the workspace (the default), the workspace
    rule already gives `./target/…`, which does resolve.
  - Path dependencies outside the workspace also hash their absolute path
    into the unit directory. They would need relative hashing as well, and
    the seeding path search couldn't protect them for checkouts without git:
    the other checkout's root is then its workspace root, and the dependency
    lies outside it.
- **Revisit when:**
  - the `build-dir` deviation moves intermediates out of the worktree by
    default. `OUT_DIR` includers then become non-portable, and the choice is
    between a token (with a debugger source map) and a content-addressed
    `OUT_DIR` at one machine-wide path;
  - or IDEs and debuggers read upstream's `.trim-paths.json` unremap file.

## Fixed-length placeholder rewritten in place (2026-12-06, considered, rejected for now)

Status: rejected for now

- **Idea:** the rpm `debugedit` / conda / Spack approach.
  - Remap the workspace to a fixed-length relative placeholder that is
    itself a valid path, such as `./././…` (N bytes).
  - Rewrite it in final executables to the real root, padded to N bytes with
    `/.` segments.
  - Debuggers would then see absolute paths from any cwd, while rlibs stay
    portable. This would keep debugging in the default tier.
- **Why not (yet):**
  - It rewrites bytes after the linker: in `.debug_str`, `.debug_line_str`,
    DWARF 4 line-table headers (NUL padding would end the directory list
    early, so it must be path padding), and `.rodata` (`file!()`).
  - It breaks if the real path is longer than N.
  - It adds `/./.` noise to backtraces.
  - It doesn't help macOS, where DWARF stays in the objects, nor PDBs.
  - It is a lot of format-specific code, against "be conservative".
- **Revisit when:** the relative comp dir proves to be a real problem for
  users of `portable-debuginfo`, or as the way to make that preset default.

## Fix the path instead (Nix) (2026-12-06, considered, rejected)

Status: rejected

- **Idea:** build every checkout at the same absolute path, so nothing needs
  remapping and debug paths stay absolute.
- **Why not:**
  - It needs a mount namespace or chroot (Linux only, often unprivileged-off).
  - Two worktrees can't build at the same path at the same time.
  - rustc's cwd is `getcwd`, so a symlink doesn't fix it.

## Seed workspace and path units keyed by content (2026-12-06, branch `dev/portable-paths`, adopted)

Status: adopted

- **Idea:** with the workspace root remapped, a workspace unit's outputs are
  the same in every checkout, and its directory name already is
  (`stable_hash` hashes path packages relative to the workspace root). With
  content freshness its fingerprint compares the content of every source in
  its dep-info, not mtimes. So a copied workspace unit is `Fresh` exactly
  when its sources, flags and dependencies match, and `Dirty` otherwise. The
  key is content; the directory is only where to look.
- **Where:**
  - `seed/mod.rs`: path packages below the workspace root are planned when
    `content-freshness` (the build runner's `fork_content`) and
    `portable-paths` are on, and the unit `applies`;
  - `seed/inspect.rs`: rustc's `.d` may list the other workspace's sources
    (relative ones are resolved against the other workspace root, rustc's
    cwd), and they are rewritten to ours;
  - `siblings.rs`: `Records`.
- **Safety:** the path search of phase 1 is the authority. A unit that still
  names the other checkout or its build root anywhere is not copied, for
  example:
  - debuginfo without `portable-debuginfo`;
  - `env!("CARGO_MANIFEST_DIR")`;
  - a build dir outside the workspace;
  - build-script output with absolute paths.

  A unit whose dependencies aren't all copied isn't copied either. The
  generation nonces of content freshness then stay consistent, because all
  copied units come from one source.
- **Beyond worktrees:** a checkout that starts with an empty build dir
  records `{workspace root, build root}` in
  `$CARGO_HOME/.fork/checkouts/<identity>.json`.
  - The identity is a hash of the members' name, version and relative
    manifest path. At most 32 entries are kept, most recent first, and
    deleted checkouts are dropped.
  - Later checkouts of the same workspace (separate clones, copies without
    git, different `CARGO_TARGET_DIR`s) look there as well as in
    `.git/worktrees`.
  - The identity need not be exact: a unit from a look-alike workspace is
    judged by its fingerprint like any other, so the worst case is a wasted
    copy. Ordinary builds read and write nothing (only a new build dir
    records).
  - The testsuite's look-alike projects would see each other, so under
    `__CARGO_TEST_ROOT` records are used only with
    `__CARGO_FORK_TEST_RECORDS`. Same idea as `paths::ancestors` stopping at
    the test root.
- **Rewriting `.d` files:** this is done in one pass, longest match first.
  Phase 1 replaced roots one after another, which would corrupt a path when
  ours extends theirs (`/x/wt` → `/x/wt-2`, then `/x/wt-2/target` →
  `/x/wt-2-2/target`).
- **Checked by hand** on the small project:
  - **plain copies, release:** 22 units seeded, including workspace
    libraries, the member's build script and its run, and a registry crate
    including `OUT_DIR` code. Only the path dependency outside the
    workspace, and the binary depending on it, were rebuilt.
  - **dev default:** build scripts and proc macros were seeded. Workspace
    libraries were not (debuginfo), and neither was `serde_core`, whose
    `OUT_DIR` path stays absolute with debuginfo.
  - **dev with `portable-debuginfo`:** everything inside the workspace was
    seeded.
  - **edited copy:** `Dirty lib1: file size changed … lib1/src/lib.rs`,
    then rebuilt with its dependents.
  - **gdb on a seeded copy:** sources resolve to the copy's own files,
    including its generated `OUT_DIR` file.

## Results (2026-12-06, Linux btrfs, i7-13620H, `--jobs 4`, rustc 1.100.1)

The machine was shared and noisy: load around 20, and wall and CPU times
moved by 2x between repeats. Bytes written and disk use are stable, so trust
them more than the times.

**Path independence (`bench.py -s paths`).** ripgrep built at two paths of
different lengths, two runs:

| Variant | Portable units identical | Name their checkout | Depend on one that does |
|---|---|---|---|
| fork-stock | 50 (+1 differs: rustversion) | 11 | 1 |
| fork (default) | 51 | 11 | 1 |
| fork + `portable-debuginfo` | 63 of 63 | 0 | 0 |

- **fork-stock's one difference is rustversion.** It is a proc macro whose
  compressed metadata names its `OUT_DIR`, so the path search can't see it.
  That is what the `IncludesGenerated` rule now catches when seeding.
- **The 11 that name their checkout in the default tier** are dev workspace
  and dependency units with debuginfo, which aren't remapped by default.

**Each extra worktree after the first (`-s worktrees`):**

| ripgrep | Wall | CPU | Written | Disk added |
|---|---|---|---|---|
| stock | 18–34 s | 58–85 s | 484 MB | 0.38 GB |
| fork-stock | 9–17 s | 29–56 s | 426 MB | 0.33 GB |
| fork | 8–49 s | 20–49 s | 239–258 MB | 0.29–0.31 GB |
| fork + `portable-debuginfo` | 1.0–1.8 s | 0.5–0.7 s | 1 MB | 0.08–0.15 GB |

| cargo (one run, 3 worktrees) | Wall | CPU | Written | Disk added |
|---|---|---|---|---|
| fork-stock | 174–175 s | 420–444 s | 3.56 GB | 2.79 GB |
| fork | 68–93 s | 141–159 s | 2.21 GB | 2.43 GB |
| fork + `portable-debuginfo` | 54–57 s | 98–100 s | 1.95 GB | 2.46 GB |

- **ripgrep:** in the default tier, workspace units (dev, with debuginfo)
  are still rebuilt. Proc macros and build scripts are now seeded too.
  - With `portable-debuginfo`, the whole build is seeded; only the binary is
    hardlinked again.
  - The fork's slower walls in the second run were concurrent load: its
    first worktree also took 40 s, against 17 s for fork-stock.
- **cargo:** with `portable-debuginfo`, 362 units were seeded, but 8 were
  rebuilt:
  - `curl-sys` and `libnghttp2-sys`, whose build scripts compile C. The
    objects and the build-script output name `OUT_DIR`; this is the same as
    phase 1, and the C/C++ object cache work may change it.
  - `curl`, `git2-curl`, the gix crates on top of them, and the `cargo`
    crate itself.

  The `cargo` crate's debug library and binaries are most of the bytes
  written. That is also why its disk use doesn't drop.
- **`worktrees-parallel`:** no change. All variants take about 31–42 s and
  300 CPU-s for ripgrep, and 327–352 s and 2000–2140 CPU-s for cargo.
  Seeding only applies to a new build dir when another checkout already has
  a finished build, and no worktree has one when they all start at once.
- **`check` all worktrees after an edit:** unchanged within noise. The edit
  invalidates the same units everywhere.

**Stock mode** (`-s identity`: ripgrep, non-incremental `build
--all-targets`). Upstream Cargo built from the merge base (17f7fa48a) and the
fork with `CARGO_FORK_MODE=stock` (merged with `main` after PR #8) gave all
101 artifacts byte-identical, with 0 not reproducible between two upstream
runs. The fork's default tier differs in 62 of them, as intended:
- remapped units (build scripts, proc macros) carry the metadata marker;
- their dependents' hashes change with them;
- the dev binary links them.

## Platforms

- **Linux:** everything above was measured and tested here (btrfs, rustc
  1.100.1, gdb 16).
- **macOS:** first CI run (aarch64, 2026-12-07). Libraries are seeded; linked outputs (dev bins, proc-macro dylibs) are not, because ld64 records absolute object paths, and the seeding check correctly refuses them. Tests expect this (`LINKED_IDENTICAL`). Making them portable would need `-Wl,-oso_prefix` (ld64 ≥ 609) for the debug map, plus finding what the release dylibs name; not done.
  - Dev builds use `split-debuginfo = unpacked`. DWARF stays in the objects
    inside rlibs (comp dir `.` when remapped), and the linker records
    absolute OSO paths to this checkout's local build dir in the final
    binary.
  - The opt-in therefore remaps on Apple targets despite split debuginfo.
    lldb resolving `.` against its cwd is expected, not verified.
- **Windows MSVC:** untested.
  - Units without debuginfo get the remap.
  - Whether rlibs are then byte-identical depends on whether `S_OBJNAME` is
    written without debuginfo. The path search decides either way, which is
    why the tests don't assert identity on Windows.
  - With debuginfo, MSVC defaults to `split-debuginfo = packed` (a PDB at
    link time), and `applies` never remaps those units, even with
    `portable-debuginfo`. PDB source lookup in Visual Studio and WinDbg
    expects absolute paths, and this can't be checked here.
- **windows-gnu:** DWARF, no split debuginfo. It behaves like Linux.
  Untested.
