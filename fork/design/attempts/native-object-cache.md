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
- **Known gap (same as ccache's direct/depend modes):** a header *newly
  created* earlier in the include path, shadowing one the manifest lists, is
  not noticed. Registry crates' `OUT_DIR` headers come from the same build
  script, so this needs a build script that writes different file *sets*
  with the same inputs.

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
