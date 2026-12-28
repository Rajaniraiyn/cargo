# An unused `default` feature doesn't prevent sharing

Often, projects only differ in whether they turn on the `default` feature of a dependency. If the
dependency never looks at that feature, it is the same with and without it, and compiled only once.

- Turn off: `fork.shared-units = false`
- Code: `src/compiler/default_feature.rs`
