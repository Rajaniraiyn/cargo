# `check`, `clippy` and `doc` use what `build` compiled

Dependencies that `cargo build` or `cargo test` compiled aren't checked again, also in other
checkouts.

- Turn off: `fork.shared-units = false`
- Code: `src/compiler/check_after_build.rs`
