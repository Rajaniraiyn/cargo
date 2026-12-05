# lean-writes

Goal: fewer SSD writes without changing any artifact. Gated on
`Deviation::LeanWrites` (separately from `content-freshness`, though the two
help each other). Numbers: `fork/bench` in CI; on Linux bytes are counted per
process tree from `/proc/self/io` (`write_bytes`, pages dirtied). See
`## Results`.

## `write_if_changed` for Cargo's own bookkeeping files (2026-12-06, branch `dev/freshness`, adopted)

Status: adopted

- **Idea:** `cargo_util::paths::write_if_changed` existed but was used once
  (`custom_build.rs`, the build script's `output` copy). Use it for the
  fingerprint hash and JSON (`write_fingerprint`), the fingerprint dep-info
  (`translate_dep_info`), and a build script's `run/stdout`, `run/stderr` and
  `run/root-output`. A build script that reruns but prints the same output,
  or a unit rebuilt to the same dep-info, then writes nothing.
- **Where:** `fingerprint::write_maybe_lean`, called from those places.
- **Why it is safe with mtime freshness:** every file whose mtime Cargo reads
  as a reference (dep-info, `run/stdout`) gets its mtime set explicitly right
  after, unless content freshness makes that unnecessary (next entry).
- **Result:** these files are small (a few KB per unit), so the saving is a
  small part of a rebuild's bytes: rustc's outputs and incremental state
  dominate. Test: `lean_writes_keep_unchanged_files`.
- **Limits:** the fingerprint hash file is still truncated before every
  rebuild (so an interrupted build isn't taken as fresh), and the JSON changes
  whenever a dependency's generation does.

## No mtime-only rewrites under content freshness (2026-12-06, `dev/freshness`, adopted)

Status: adopted

- **Idea:** after a unit builds, Cargo rewinds the fingerprint dep-info's
  mtime (`compiler/mod.rs`, rustc and rustdoc) and the build script's
  `run/stdout` mtime (`custom_build.rs`) to the invocation time, because those
  mtimes are what stock Cargo compares sources against. With content
  freshness nothing reads them (inputs are compared by checksum, and
  dependencies by their invocation timestamp and generation), so with both
  deviations on the rewinds are skipped.
- **Result:** saves a metadata update per unit; `/proc/self/io` doesn't count
  metadata, so it doesn't show in the byte numbers.
- **Not changed:** `-Zmtime-on-use` (`fingerprint/mod.rs`, `compare_old_fingerprint`)
  still touches the fingerprint on every use. It exists so that external
  cleaners can see what was used, the user asked for it explicitly, and
  content freshness doesn't replace that.

## Previous generations instead of rebuilding (2026-12-06, `dev/freshness`, adopted, via `content-freshness`)

Status: adopted (implemented in `content-freshness`)

- Switching back to a unit's previous generation is a handful of renames, so
  an undo or a switch back to a branch writes no artifact bytes at all where
  stock Cargo rewrote the binary and the incremental state. This is by far the
  biggest write saving on this branch; see the results.

## Not done here

- **Reflink-first copies:** uplifting to `target/<profile>/` already
  hardlinks (`link_or_copy`); a reflink would only help where hardlinks fail.
  Left for `shared-store`, which needs the full decision table anyway.
- **No fsync on scratch:** there are no `fsync`/`sync_all` calls in Cargo's
  build path today, so there is nothing to remove.
- **Incremental state:** rustc rewrites `dep-graph.bin`/`query-cache.bin`
  whole on every incremental compile; that is rustc's, not Cargo's, and is
  most of a `check`'s writes.

## Results

Bytes written per step (`/proc/self/io` on Linux, job object on Windows),
`fork-bench.yml` run 47567139675. "fork-stock" is the same binary with
`CARGO_FORK_MODE=stock`, so it isolates the deviations from the version
difference between rustup's cargo and this branch.

| OS | Project | Step | stock | fork-stock | fork |
|---|---|---|---|---|---|
| Linux | cargo | undo core edit | 1212 MB | 1212 MB | 0 MB |
| Linux | cargo | undo leaf edit | 416 MB | 416 MB | 0 MB |
| Linux | cargo | switch back | 1241 MB | 1241 MB | 0 MB |
| Linux | ripgrep | switch back | 120 MB | 116 MB | 0 MB |
| Windows | cargo | undo core edit | 1533 MB | 1533 MB | 0 MB |
| Windows | cargo | switch back | 1568 MB | 1569 MB | 0 MB |
| Linux | cargo | build (empty target) | 3386 MB | 3275 MB | 3279 MB |
| Linux | ripgrep | build (empty target) | 386 MB | 329 MB | 329 MB |

- Undo and switch back write nothing: the previous generation is renamed
  back into place (`content-freshness`). That is where this branch's write
  savings are.
- From-scratch builds and edits write the same as fork-stock. The 3–15% drop
  from rustup's cargo to this branch is the newer upstream base, not this
  deviation. The bookkeeping files `write_if_changed` covers are a few KB
  per unit, below what these numbers resolve.
