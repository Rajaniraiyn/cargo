# It updates itself

At most once a day, when you run a command, Cargo starts an update in the background and doesn't wait
for it. The download is checked against the `SHA256SUMS` of the release.

This only happens if the install script installed it, and not in CI, offline, or if you installed a
specific version. `cargo self-update` updates immediately.

- Turn off: `fork.auto-update = false`
- Code: `src/bin/cargo/commands/self_update.rs`
