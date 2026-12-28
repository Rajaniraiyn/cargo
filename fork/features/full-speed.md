# Builds use the fast cores on Windows

On processors with fast and slow cores, Windows may run programs without a visible window only on the
slow ones. Cargo asks Windows not to do that for itself and the compilers it starts. This isn't used
while battery saver is on, or for the program that `cargo run` starts.

- Turn off: `CARGO_FORK_FULL_SPEED=false`, only as an environment variable
- Code: `src/util/full_speed.rs`
