# native-object-cache attempts

## Measurement: how much of a build is C (2026-12-06, branch `dev/native-object-cache`)

Status: measurement (no code)

- **How:** a tiny C shim (`fork/`-external, `~/.cache/noc-measure`) named `cc`,
  `c++`, `gcc`, `g++` put first on `PATH`; it fork/execs the real compiler,
  `wait4`s for its rusage and logs wall and CPU time per call. Stock cargo
  1.100.1, `-j4`, empty target dir, warm registry, Linux btrfs, 16 CPUs but a
  loaded machine (load 11-15 from other agents). Unit durations from
  `--timings`.
- **ripgrep 16.0.0 `--features pcre2`:** pcre2-sys finds the system libpcre2
  through pkg-config and compiles nothing. With `PCRE2_SYS_STATIC=1` (what
  every machine without a system PCRE2 does, e.g. macOS without Homebrew,
  Windows, CI images) it compiles 30 C files *one after another* inside the
  build script, on the critical path:
  - dev: build 24.4 s wall; C 10.0 CPU-s; `pcre2-sys` build-script run
    10.4 s, starting at 7.1 s, and `rg` waits for it. **About 40% of the wall
    time is C.**
  - release (ripgrep's profile has `debug = 1`): build 84.9 s; C 73.9 CPU-s;
    the build-script run 48.4 s of the 85 s.
- **cargo itself (17f7fa48a):** curl, zlib and OpenSSL come from the system
  through pkg-config here, and libgit2 is gone (gix), so only libsqlite3-sys
  (2 files, 10.7 CPU-s), libssh2-sys (32, 8.6 s) and libnghttp2-sys (27, 2.0 s)
  compile C: 21.7 CPU-s of a 158 s build (382 unit-seconds), ~6%.
  libsqlite3-sys (11 s) and libssh2-sys (14 s) runs are on the path.
- **C-heavy graph** (`fork/bench/projects/c-heavy`: ring, aws-lc-rs, zstd,
  rusqlite bundled, git2 with vendored libgit2): 684 compiles, **162 CPU-s of
  C** in a 62 s build whose units sum to 190 s. Build-script runs: aws-lc-sys
  51.7 s, libgit2-sys 39.4 s, libsqlite3-sys 21.8 s, zstd-sys 14.9 s, ring
  4.0 s. C dominates.
- **Command lines** (cc 1.13): the compiler runs in the package root (the
  registry, shared by every checkout), sources are relative or absolute
  registry paths, `-g` is on for dev, the object goes to
  `OUT_DIR/<hash>-<name>.o`. libgit2-sys and pcre2-sys copy headers into
  `OUT_DIR/include` and pass `-I$OUT_DIR/include`; ring and zstd-sys only use
  registry include dirs. cc 1.13 sets `LC_ALL=C` for the compiler.
- **This machine's gcc compresses debug sections** (`SHF_COMPRESSED`, zlib)
  by default, so paths in DWARF are not visible as plain bytes.
- **When a path ends up in an object:** compiling the same file in two
  directories with `-g`: an `-I` directory that supplies no header leaves no
  trace; a header with only `#define`s leaves no trace either (no line or
  type info refers to it); a header with a type or inline function puts its
  full path in the DWARF file table. Without `-g`, only `__FILE__`-style
  strings do. gcc and clang never record the object's own path (`-o`).

## Intercepting the compiler

### `CC`/`CXX` pointing at a wrapper (rejected, 2026-12-06)

- **Idea:** set `CC="<cargo-shim> cc"` with `CC_KNOWN_WRAPPER_CUSTOM`.
- **Why not:** setting `CC` overrides the cc crate's own choice of compiler,
  which depends on the target: cross prefixes (`aarch64-linux-gnu-gcc`),
  clang for Apple and wasm targets, `cl.exe` found through the registry for
  MSVC, Android NDK detection. Reproducing that is fragile, and a host `CC`
  would break cross builds. It also only reaches the cc crate.

### `RUSTC_WRAPPER` named `sccache` (rejected, 2026-12-06)

- **Idea:** the cc crate prefixes the compiler with `RUSTC_WRAPPER` when its
  file stem is sccache/cachepot/buildcache/kache, for every compiler it picks,
  including MSVC's `cl.exe` from the registry. A link named `sccache` to cargo
  would intercept all of them.
- **Why not:** build scripts see and use `RUSTC_WRAPPER` themselves (anyhow,
  autocfg and others run `$RUSTC_WRAPPER $RUSTC` to probe rustc), so it
  changes the build-script environment for every crate and adds an exec to
  every probe. It is also a lie about what the wrapper is, and only reaches
  the cc crate (not make, autotools, or openssl-src's `Configure`).
- **Revisit when:** Windows/MSVC coverage matters more than the
  environment change. It is the only way to reach `cl.exe` found through
  the registry.

### Compiler-named links on `PATH` (adopted, 2026-12-06)

- **Idea:** ccache's masquerade mode and Forge's compiler aliases: a directory
  of links named after the compilers on `PATH` (`cc`, `c++`, `gcc`, `clang`,
  `*-gcc`, versioned names, `cl.exe` on Windows), all pointing at the running
  cargo, goes first on each build script's `PATH`. `main` checks `argv[0]`
  before anything else and runs the shim. Only names that exist on `PATH` get
  a link, so `which clang` probes see the same answer. Names whose first
  match is ccache/sccache/distcc (masquerade dirs) are skipped. The directory
  is keyed by the cargo path and the set of names, built in a temporary
  directory and renamed into place, and marked with `.cargo-objcache-shims` so
  the shim can skip it (and any other shim directory) when looking for the
  real compiler, and remove it from the compiler's `PATH`.
- **Where:** `src/util/objcache/inject.rs`, `shim.rs`, `src/bin/cargo/main.rs`,
  one call in `custom_build.rs`.
- **Covers:** cc-rs default compilers and `CC=gcc`-style settings; cmake
  (cmake-rs passes `-DCMAKE_C_COMPILER=<resolved path>`, which is the shim,
  and the shim still works when cmake later runs it outside cargo: without
  `__CARGO_OBJCACHE_DIR` it just runs the real compiler); make/autotools.
- **Doesn't cover:** absolute compiler paths (`CC=/usr/bin/gcc`), and
  `cl.exe` outside a Developer Prompt (cc-rs finds it through the registry
  and runs it by absolute path). Windows is untested.
- **Cost:** one cargo exec per compiler call (the shim branches before any
  cargo initialisation) and one `PATH` scan per cargo process (only when a
  build script runs).

## Cache key and input hashing

### Preprocessor mode (rejected, 2026-12-06)

- **Idea:** ccache/sccache default: hash `cc -E` output.
- **Why not:** costs a preprocessor run on every hit and every miss
  (10-30% of a C compile; more on macOS, where `/usr/bin/cc` is an `xcrun`
  stub, and on Windows, where process creation is slow). It does handle
  header shadowing exactly, which depend mode doesn't (see below).

### Depend mode with manifests (adopted, 2026-12-06)

- **Idea:** ccache's depend mode. The key covers compiler identity (resolved
  path, size, mtime, its `-v` output, and for clang its `InstalledDir`
  binary, so macOS's `/usr/bin/cc` stub follows Xcode updates), all arguments
  except the object path, the working directory, `KEY_ENV` variables (CPATH
  & co., `SOURCE_DATE_EPOCH`, locale, Apple deployment targets, `INCLUDE`…),
  and the source's blake3. Each key has a manifest of up to 8 results, each
  listing every file the compile read with its hash. On a miss the compiler
  runs once with `-MD -MF <tmp>` added (or the caller's own `-MD -MF`), or
  `/sourceDependencies <tmp>` for `cl.exe` ≥ 19.27. A hit runs no compiler.
- **Not stored:** files changed during the compile (mtime ≥ start), files
  using `__DATE__`/`__TIME__` (unless `SOURCE_DATE_EPOCH` is set), assembly
  that has `.incbin`/`.include`, `.s` files (gcc writes no depfile for them),
  failed compiles, non-UTF-8 output.
- **Known gap (same as ccache's direct/depend modes), closed below:** a
  header *newly created* earlier in the include path, shadowing one the
  manifest lists, was not noticed.

### Negative probes for shadowing headers (2026-12-06)

The shadowing gap made a stale hit possible, which a default-tier deviation
can't allow. Fix: each entry also lists paths that didn't exist when it was
stored and would have shadowed a header; a hit stats them and misses if
any exists now.

- **First attempt, inferring spellings from the depfile (rejected).** For
  every listed header, every search directory and every includer directory
  it lies under gave a candidate spelling. Probes went into every includer
  directory and every explicit directory before it. Two failures:
  - Cost: aws-lc's `bcm.c` (a unity file with 576 dependencies across ~60
    directories) needed **91,377 probes, 115 ms per hit**. A quadratic
    redundancy filter also made the miss take minutes; I caught it as a hung
    shim in the c-heavy run.
  - Correctness: the depfile doesn't list what `__has_include` tested and
    didn't find. It also says nothing about `#include_next`.
- **Adopted: replay the include search.** On a miss the shim reads every
  file the compile read, after blanking comments and skipping
  string/char literals. It collects `#include`, `#include_next`, `#import`
  and `__has_include(_next)`, whether active or not. For each it walks the
  compiler's search order and records every non-existing path tried before
  the first match:
  - gcc/clang: the includer's directory and `-iquote` for `"..."`, then
    `-I`, `-isystem`, the compiler's own dirs, `-idirafter`, frameworks.
  - MSVC: every includer directory, then `/I`, `/external:I`, `INCLUDE`.
  - `#include_next` probes every place.
  - `-include`/`--include`/`/FI` are looked up from the working directory.
  - gcc's implicit `<stdc-predef.h>` is included in the walk.

  The compiler's own directories come from `cc -x <lang> -E -dM -v -`, run
  once per compiler, language, dir-affecting options and env, and cached in
  `v1/c/dirs-*`. Those dirs are never probed; that is the accepted gap, as
  the brief allowed. The missing paths are compressed: a missing directory
  shared by several (`include/bits` for all of `bits/*.h`) becomes one probe.
  A single path is probed itself, so an unrelated new file nearby doesn't
  cause a miss.
- **Not stored when the model can't explain the compile.**
  - A listed header that no directive leads to.
  - A search whose first match wasn't read while a later match was.
  - A file the search finds that appeared during the compile (mtime or
    ctime ≥ start).
  - An include of a function-like macro outside an `#ifdef X` whose `X` is
    defined nowhere.
  - An object-like macro defined as something other than a header name.
  - Unmodelled include options: `-I-`, `-iprefix`, `-iwithprefix`,
    `-iframework`, `-F`, `-ivfsoverlay`, `--embed-dir`, sysroot-relative
    `=dir`.

  Includes of a macro are resolved through every `#define` of it in the
  files read plus `-D`/`/D`. A macro defined nowhere can't have been used:
  the compiler rejects such an include.
- **Edge cases found on c-heavy, in the order they came up:**
  - A comment line starting `#include's ...` (gcc `stddef.h`): fixed by
    blanking comments.
  - aws-lc's `#include MLD_CONFIG_FILE` (inactive): resolved through
    definitions.
  - `/usr/include/stdc-predef.h` unexplained (gcc's implicit preinclude):
    94 TUs weren't stored until it was modelled.
  - aws-lc `.S` passing `--include=<file>`, which broke the dirs probe: 72
    TUs weren't stored until it was parsed.
  - sqlite's `# include INC_STRINGIFY(SQLITE_CUSTOM_INCLUDE)` inside
    `#ifdef SQLITE_CUSTOM_INCLUDE`: skipped because the guard is defined
    nowhere. The compiler's predefined macros (`-dM`) count as defined, and
    for MSVC, where they're unknown, the guard rule is off.
- **Result** (c-heavy, `-j4`, warm cache, new target dir; release build of
  the fork):
  - Hits are unchanged: 533 of 684 compiles, 680 stored.
  - **143 probes per hit on average** (median 141, max 396). That costs
    **0.20–0.23 ms per hit** (median 0.24 ms), or 6–7% of the shim's hit time
    (median 2.5–3 ms), and 0.11–0.12 CPU-s for the whole build.
  - `bcm.c`: 173 probes, 0.12 ms.
  - Tests:
    - a new header in an earlier `-I` dir misses and compiles it;
    - a `""` include next to the source misses;
    - an unrelated new file keeps hitting;
    - with the real cc, a `stddef.h` dropped into the package's `include`
      misses.
- **Remaining gaps.**
  - New files in the compiler's own directories.
  - Conditional evaluation is not modelled: inactive directives only add
    probes.
  - `#include` spelled across a backslash-newline isn't recognized; the
    header it names then has no directive, so the compile isn't stored.
  - MSVC and macOS frameworks are untested.

## Sharing between checkouts

### Exact paths only (rejected, 2026-12-06)

- **Why not:** `OUT_DIR` is in `-o` and often in `-I`, so nothing would be
  shared between target dirs or worktrees, which is the point of the cache.

### ccache `base_dir`: rewrite absolute paths to relative ones (rejected)

- **Why not:** the compiler runs in the registry and `OUT_DIR` is in the
  target dir, so there is no common base to be relative to. It also changes
  the paths the compiler sees and therefore the objects.

### "Pin if any dependency is under the directory" (rejected, 2026-12-06)

- **Idea:** decide from the dependency list instead of the object.
- **Why not:** over-conservative: pcre2's `config.h` in `OUT_DIR` holds only
  `#define`s and leaves no trace in the object (measured above), yet every
  pcre2 object would be pinned.

### Normalize, then verify against the object (adopted, 2026-12-06)

- **Idea:** cargo passes the directories that differ between checkouts (build
  dir root, package root, workspace root, `CARGO_HOME`, and target/artifact
  roots when they differ) in `__CARGO_OBJCACHE_BASES`. They are replaced by
  placeholders in the key, the dependency list, the requested depfile and
  messages. After a compile the object is searched for each directory (as
  given, symlinks resolved, both separators on Windows, ignoring case on
  Windows/macOS). Every directory it contains pins the entry to that exact
  value. Key + dependency list fix the rest of each path, so equal pins mean
  an identical object. Objects are never rewritten.
- **First attempt failed:** a plain byte search found nothing in `-g`
  objects on this machine: gcc writes zlib-compressed debug sections. The
  scanner now walks ELF section headers and inflates `SHF_COMPRESSED` zlib
  sections (flate2, already a dependency). zstd-compressed or legacy
  `.zdebug` sections make the object opaque, so every directory is pinned.
- **Result:** with `-g`, registry crates' objects name only `CARGO_HOME`
  (comp_dir = package root), so they are shared by every checkout and target
  dir with the same `CARGO_HOME`. Objects that name a header in `OUT_DIR`
  (libgit2-sys: 150 of its 207 files) are pinned to the build dir and
  reused only there. Path crates with `-g` are pinned to their checkout.
- **Remaining hole:** a path that affects the object without appearing in it
  (`sizeof(__FILE__)`, a compile-time hash of `__FILE__`). Very unlikely, and
  ccache's `base_dir` has the same class of hole.

### The object path in the key (superseded, 2026-12-06)

- **Idea:** keep `-o` (normalized) in the key.
- **Why it was dropped:** cc-rs names objects `<hash of the source
  directory>-<name>.o`; for path crates and for sources passed by absolute
  path the hash differs per checkout, so nothing matched. Now `-o` is left
  out of the key, and an object that contains its own path (MSVC's
  `S_OBJNAME`) is pinned to it (`@output`).

## Storage

- Content-addressed objects (`v1/o/<2>/<blake3>`), JSON manifests
  (`v1/m/<2>/<key>`), compiler probes (`v1/c`), all published by write-to-temp
  + rename in the same directory. Objects go *into* the cache by
  reflink-or-copy from the compiler's output and come *out* the same way
  (`materialize`, `FileKind::Mutable`: never hard links, since build tools
  may modify objects in place), with the modification time set to now.
- Budget: `CARGO_FORK_OBJCACHE_MAX_SIZE` (default 5 GiB), enforced at most
  hourly by the first cargo that sets up a build script: delete oldest
  objects/manifests by mtime until under 80%. Hits refresh mtimes at most
  hourly. Stale temp files are removed after a day.
- Concurrency: shims race freely; losing a race loses a manifest entry,
  never correctness. No single-flight: two builds compiling the same file at
  the same moment both compile it.

## Existing compiler caches

Respected, not chained: if `RUSTC_WRAPPER` is sccache/cachepot/buildcache/
kache, `CC`/`CXX` (any target spelling) starts with a known wrapper,
`CC_KNOWN_WRAPPER_CUSTOM` or `CMAKE_<LANG>_COMPILER_LAUNCHER` is set, cargo
adds no shims. A shim whose real compiler resolves to a wrapper passes
through. Chaining (our cache in front of the user's) would store everything
twice and hide their cache's statistics.

## Benchmark (2026-12-06, `bench.py -s objcache`, run `noc1`)

Linux, btrfs, 16 CPUs shared with two other agents' builds (load 10-15),
`--jobs 4`, 2 repeats, medians. Variants: `stock` (toolchain cargo 1.100.1),
`fork`, `fork-noc` (fork, `CARGO_FORK_DISABLE=native-object-cache`),
`fork-stock` (`CARGO_FORK_MODE=stock`). Each scenario starts with an empty
object cache, builds clone A, then a new clone B, a new target dir of A and
a new worktree of A. The noise is large (one identical `fork-noc` build took
42 s in one repeat and 78 s in another), so compare CPU more than wall time.

| project | step | fork wall / CPU | fork-noc wall / CPU | hits (fork) |
|---|---|---|---|---|
| c-heavy | build (empty cache) | 48.6 s / 174.8 s | 47.8 s / 175.6 s | 680 stored |
| c-heavy | new clone | **33.5 s / 104.0 s** | 63.2 s / 205.4 s | 533 hit, 150 miss |
| c-heavy | new target dir | **38.6 s / 115.0 s** | 70.3 s / 217.4 s | 533 hit, 150 miss |
| c-heavy | new worktree | 4.4 s / 6.3 s | 7.1 s / 7.3 s | none (seeded by `shared-store`) |
| ripgrep-pcre2 | build (empty cache) | 26.2 s / 78.0 s | 21.0 s / 62.5 s | 30 stored |
| ripgrep-pcre2 | new clone | 20.2 s / 64.0 s | 31.4 s / 78.8 s | 30/30 hit |
| ripgrep-pcre2 | new target dir | 27.4 s / 74.2 s | 26.2 s / 74.3 s | 30/30 hit |
| ripgrep-pcre2 | new worktree | 14.8 s / 32.2 s | 14.2 s / 29.8 s | none (seeded) |

- c-heavy: a new clone or target dir with a warm cache takes **~47% less
  wall time and ~49% less CPU**; hit rate 78% (533 of 684 compiles; every
  miss is libgit2-sys, whose `-g` objects name headers in `OUT_DIR`).
  Storing costs nothing measurable (empty-cache build equal to `fork-noc`).
- ripgrep-pcre2: 30/30 hits (pcre2's `OUT_DIR/include/config.h` has only
  `#define`s, so nothing is pinned), but its C is ~10 CPU-s in dev, below
  this machine's noise: the new-clone step is 15 CPU-s lower, the target-dir
  step equal.
- Bytes written barely change (801 vs 806 MB for c-heavy): objects go in and
  out of the cache by reflink on btrfs, and rustc's output dominates.
- New worktrees are already seeded by `shared-store` (build-script outputs
  copied from the sibling), so build scripts don't run and the cache isn't
  used. The cache helps where seeding doesn't: new clones, new target dirs,
  `cargo install`, profile-independent rebuilds, Windows (no seeding yet).
- `stock` vs `fork-stock` differ because `stock` is the older toolchain
  cargo; byte identity of stock mode wasn't re-checked here (the deviation
  adds nothing in stock mode: tested in `stock_mode_and_disabled_deviation_do_nothing`).

## Open decisions

- **Opt-in path remapping for `-g` objects:** adding
  `-fdebug-prefix-map=<build dir>=<placeholder>` would let libgit2-style
  objects be shared, but changes debug paths (debuggers can't find generated
  headers). Better done through `trim-paths`/`portable-paths`, whose remap
  flags cc ≥ 1.2 already passes; the cache then shares those objects
  automatically.
  - **Checked after portable-paths (PR #9) merged (2026-12-06):** not yet.
    portable-paths only adds `--remap-path-prefix` to rustc. Build scripts
    still get `CARGO_TRIM_PATHS_SCOPE=none` and an empty
    `CARGO_TRIM_PATHS_REMAP` unless the profile sets `trim-paths`
    (`custom_build.rs`; `trim-paths` is nightly-only), so cc 1.13 adds no
    `-fdebug-prefix-map`. On the c-heavy re-run after the merge, the 150
    libgit2-sys objects still missed in a new target dir. With a remap the
    objects would stop naming the build dir, so the pin wouldn't apply. The
    `-fdebug-prefix-map=<build dir>=…` argument normalizes through the
    `build` base, so these objects would then hit. Open item: have
    portable-paths pass the build-dir remap to build scripts (it changes
    debug paths in C objects, so it's the same debuginfo trade-off as
    `portable-debuginfo`).
- **`-MMD`** (make/autotools, openssl-src): needs a preprocessor run on a
  miss to learn system headers (ccache direct mode), or deriving `-MMD`
  output from `-MD`. Passed through for now.
- **Windows/MSVC reach:** `cl.exe` is cached only when found on `PATH`
  (Developer Prompt). Reaching registry-found `cl.exe` needs the
  `RUSTC_WRAPPER`-named-sccache trick (rejected above) or upstream cc
  support for a launcher variable. clang-cl isn't shimmed.
- **Stat cache for dependency hashing** (hits re-hash every header) and
  single-flight for concurrent identical misses: not needed at these sizes.
- **Config:** the budget is an env var only (`CARGO_FORK_OBJCACHE_MAX_SIZE`);
  a `[fork]` key may be nicer. GC beyond the size budget belongs to `gc`.
