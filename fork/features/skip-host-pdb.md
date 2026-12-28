# No `.pdb` files for build scripts and proc macros

Only with the MSVC toolchain on Windows, and only if they are built without debug information, which is
the default. To get debug information and the `.pdb` files, set `debug = 1` under
`[profile.dev.build-override]` in `Cargo.toml`.

- Turn off: `fork.skip-host-pdb = false`
- Code: `build_base_args` in `src/compiler/mod.rs`
