# Nothing is done if nothing changed

When `cargo build`, `check`, `clippy`, `run`, `doc`, `rustc`, `rustdoc` or `test --no-run` had nothing
to do, and the same command is started again, it only looks whether its inputs are still the same. It
doesn't resolve dependencies or look at them. `run` then starts the program.

Warnings are printed again. If you delete files of a dependency from `target` by hand, this may not
notice until something else changes. `cargo clean` is always noticed.

- Turn off: `fork.skip-unchanged = false`
- Code: `src/compiler/up_to_date.rs`
