# How this fork is developed

It is upstream Cargo plus a short list of patches. The [README](../README.md) says what they do, and
how to install it.

## Rules

1. **The programs you build don't get worse.** Not slower, not noticeably larger, and they don't
   behave differently. How they are built may change freely.
2. **It is a drop-in replacement.** Commands, `Cargo.toml`, `Cargo.lock` and where final artifacts
   appear stay the same. What is inside `target/` and `CARGO_HOME` may differ.
3. **One topic is one commit** on top of upstream, and fixes go into the commit that they belong to.
   A feature has its own file, small hooks in upstream's files, tests in `tests/testsuite/fork_*.rs`,
   and a file in `fork/features`.
4. **Measured, or it isn't merged.** Use `fork/bench/bench.py`, and put the numbers in the commit
   message.
5. **When in doubt, compile.** A cache may miss, but it must never return a wrong result.

## Features

There is one file for each in [`features/`](features), with what it does, how to turn it off, and
where the code is. `fork.<name> = false` in Cargo's configuration is the same as
`CARGO_FORK_<NAME>=false` in the environment.

## Releases

Push a tag with the version of Cargo and a number, which has to match `Cargo.toml` (`0.104.0` there
is Cargo 1.103.0):

```sh
git tag v1.103.0-1 main && git push origin v1.103.0-1
```

`.github/workflows/fork-release.yml` tests it, builds it for Linux, macOS and Windows, and publishes
the release. `install.sh`, `install.ps1` and `cargo self-update` find it with its `SHA256SUMS`. Start
the workflow by hand to try a build without publishing it.

`.github/workflows/fork-ci.yml` tests every push to `main`, and once a week whether the patches still
work on top of the latest upstream.

## Working on it

```sh
python -I fork/sync.py   # rebase the patches onto the latest upstream
python -I fork/bench/bench.py official=<cargo> fork=<cargo>
python -I fork/bench/projects.py official=<cargo> fork=<cargo>   # well-known projects
cargo test --test testsuite fork_
```

Upstream's own tests compare the exact compiler invocations, so features with a `fork.<name>` switch
are off while they run, see `src/util/fork.rs`. The others are on.
