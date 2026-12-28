# Dependencies are compiled once

Compiled dependencies are kept in `$CARGO_HOME/storage/v1`. Another checkout, another project, or a
build after `cargo clean` uses them from there if the compiler, the version, the features, the flags
and everything else that affects the result are the same. Otherwise they are compiled as usual.

Not shared: your own crates, path dependencies, vendored crates, custom targets, builds with
`target-cpu=native`, and all builds with a `RUSTC_WRAPPER` like sccache.

The build directory has to be on the same file system as `$CARGO_HOME`. If your projects are on
another drive, set `CARGO_HOME` to a folder there.

- Turn off: `fork.shared-units = false`
- Code: `src/compiler/action_cache.rs`
