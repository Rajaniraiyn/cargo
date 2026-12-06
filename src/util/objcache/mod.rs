//! The fork's `native-object-cache` deviation: a machine-wide cache of the C,
//! C++ and assembly objects that build scripts compile.
//!
//! Crates like ring, aws-lc-sys, libgit2-sys, zstd-sys and libsqlite3-sys
//! compile hundreds of C files in their build scripts, and every new
//! worktree, clone, target directory, profile or `cargo install` compiles
//! them again. This module makes those compiles come from a cache under
//! `$CARGO_HOME/.fork/objcache`, with no extra programs to install.
//!
//! # How the compiler is intercepted
//!
//! Cargo puts a directory of *shims* first on each build script's `PATH`:
//! links named after the C compilers found on `PATH` (`cc`, `c++`, `gcc`,
//! `clang`, `aarch64-linux-gnu-gcc`, ..., and `cl.exe` on Windows), all
//! pointing at the cargo executable. When cargo starts under one of those
//! names it runs [`shim_main`] instead of its CLI. This is the same trick
//! as ccache's "masquerade" mode and Forge's compiler aliases. It works for
//! every tool that finds the compiler on `PATH`: the `cc` crate's default
//! compilers and `CC=gcc`-style settings, `cmake` (the `cmake` crate passes
//! the resolved path, which is the shim), make and autotools builds. A
//! compiler named by absolute path (`CC=/usr/bin/gcc`, or `cl.exe` found
//! through the registry outside a Developer Prompt) isn't intercepted.
//! Only names that exist on `PATH` get a shim, so tools that probe for a
//! compiler (`which clang`) see what they would see without the cache.
//!
//! # What is cached
//!
//! One source file compiled to one object (`cc -c x.c -o x.o`, `cl /c x.c
//! /Fox.obj`); see [`args`] for what is passed through untouched.
//!
//! The key covers the compiler's identity (resolved path, size, mtime and
//! its `-v` output), every argument, the working directory, the
//! environment variables compilers read, and the source's content. The
//! headers aren't known before compiling, so each key maps to a *manifest*
//! of results, each listing the files the compile read with their content
//! hashes (ccache's "depend mode"). A hit needs no compiler process at all;
//! a miss runs the compiler once, with `-MD -MF` (or `/sourceDependencies`)
//! added to learn what it read. This beats hashing preprocessor output
//! (ccache's and sccache's default), which costs a preprocessor run on every
//! hit and miss — expensive on Windows and on macOS, where `cc` is an
//! `xcrun` stub.
//!
//! # Sharing between checkouts without changing objects
//!
//! Paths that differ between checkouts (the build directory, which holds
//! `OUT_DIR`, the package and workspace roots, `CARGO_HOME`) are replaced
//! by placeholders in the key and the stored dependency list, so a compile
//! in another worktree or target directory finds the same manifest. The
//! object is never modified, so it can only be reused where it is still
//! exactly what the compiler would produce. After each compile the object
//! is searched (with compressed ELF debug sections inflated) for each of
//! those directories. Any directory it contains (in debug info such as
//! `DW_AT_comp_dir`, or a `__FILE__` string) *pins* the entry to that
//! directory's exact value. So a `-g` object built from registry sources is
//! shared by every checkout, because it only names `CARGO_HOME`. One that
//! names a header in `OUT_DIR` is reused only by builds in the same target
//! directory. Remapping paths with `-fdebug-prefix-map` (trim-paths) would
//! let more be shared but changes object bytes, so it is left to the
//! profile's `trim-paths` setting, which the cache then benefits from.
//!
//! Objects are content-addressed and published atomically ([`store`]);
//! hits are materialized by reflink where the filesystem allows, else by
//! copy (never by hard link, since build tools may modify objects).
//!
//! # Never failing a build
//!
//! Any failure of the cache (unreadable files, a full disk, a corrupt
//! manifest) falls back to running the compiler. A compile that fails isn't
//! cached. Compiles reading files changed during the compile, or using
//! `__DATE__`/`__TIME__`, aren't stored.
//!
//! # Existing compiler caches
//!
//! If the build already uses a compiler cache, cargo stays out of the way
//! and doesn't add shims: `RUSTC_WRAPPER` naming sccache/cachepot/
//! buildcache/kache (which the `cc` crate uses for C too), `CC`/`CXX`
//! (any target-specific spelling) starting with a known wrapper (ccache,
//! sccache, distcc, icecc, ...), `CC_KNOWN_WRAPPER_CUSTOM`, or
//! `CMAKE_<LANG>_COMPILER_LAUNCHER`. A compiler on `PATH` that is itself a
//! wrapper (a ccache masquerade directory) gets no shim either. Wrapping a
//! user's cache would only store everything twice.

pub mod args;
pub mod bases;
mod inject;
pub mod scan;
pub mod search;
mod shim;
pub mod store;

pub use inject::configure_build_script;

/// The cache directory; when unset, shims run the compiler untouched.
pub const ENV_DIR: &str = "__CARGO_OBJCACHE_DIR";
/// The directories to replace with placeholders (see [`bases`]).
pub const ENV_BASES: &str = "__CARGO_OBJCACHE_BASES";
/// When set, each shim appends `outcome<TAB>detail<TAB>source` to this file.
pub const ENV_LOG: &str = "CARGO_FORK_OBJCACHE_LOG";
/// The size budget, e.g. `10G` (default [`DEFAULT_MAX_SIZE`]).
pub const ENV_MAX_SIZE: &str = "CARGO_FORK_OBJCACHE_MAX_SIZE";
/// The default size budget.
pub const DEFAULT_MAX_SIZE: u64 = 5 << 30;
/// A file that marks a directory of shims.
pub const SHIM_MARKER: &str = ".cargo-objcache-shims";

/// Runs the compiler shim if cargo was started under a compiler's name,
/// returning the exit code. Call this first thing in `main`.
pub fn shim_main() -> Option<i32> {
    let argv0 = std::env::args_os().next()?;
    let name = shim::shim_name(&argv0)?;
    Some(shim::run(&name))
}
