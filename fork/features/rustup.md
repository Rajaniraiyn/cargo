# rustup starts once at most

If the `rustc` on `PATH` belongs to rustup, every run of it starts rustup first. This Cargo finds the
toolchain once at the start, and then runs the compiler directly. If it can't tell which toolchain to
use, it asks rustup once. `cargo +nightly` works too.

- Turn off: set `RUSTUP_TOOLCHAIN` yourself
- Code: `src/util/rustup.rs`
