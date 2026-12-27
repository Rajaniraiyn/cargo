# Cargo that compiles dependencies once

An unofficial fork of [Cargo](https://github.com/rust-lang/cargo), not affiliated with the Rust
project. It keeps compiled dependencies in one place, and uses them again in other checkouts,
worktrees and projects. Commands, `Cargo.toml`, `Cargo.lock` and the programs that you build stay the
same.

<a href="https://rajaniraiyn.dev/cargo"><img src="fork/site/chart.svg" alt="Build times in a second git worktree of popular Rust projects, with the official Cargo and with this fork" width="760"></a>

<details>
<summary>All measurements</summary>

Seconds, official Cargo → this fork:

| | First build | `check` after `build` | Second worktree |
|---|---|---|---|
| ripgrep | 4.9 → 5.1 | 2.3 → 0.8 | 4.8 → 2.7 |
| bat | 31.3 → 27.6 | 11.4 → 0.7 | 22.1 → 6.0 |
| starship | 51.1 → 40.0 | 20.9 → 2.9 | 41.8 → 15.0 |
| helix | 46.0 → 52.5 | 14.0 → 5.9 | 47.3 → 20.7 |
| nushell | 139.4 → 118.0 | 38.8 → 11.9 | 123.2 → 82.3 |
| uv | 120.4 → 100.5 | 75.7 → 23.8 | 115.1 → 76.0 |

Debug builds with Rust 1.100.1 and version 1.103.0-1 of this fork, on an Apple M3 with 16 GB of memory.
Downloads aren't included. Each time is a single run, and the first builds only differ by chance. Run
[`fork/bench/projects.py`](fork/bench/projects.py) to measure it on your computer.

</details>

## Install

On Linux and macOS:

```sh
curl -fsSL https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.sh | sh
```

On Windows:

```powershell
irm https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.ps1 | iex
```

Or with [mise](https://mise.jdx.dev): `mise use -g github:Rajaniraiyn/cargo`

Then use `cargo` as always. There are builds for x86-64 and ARM64, for Windows, macOS 11 or later, and
Linux with glibc 2.35 or later (not Alpine).

- **Your setup stays as it is.** The script adds the directory `~/.cargo/fork` and puts it first on
  `PATH`. It uses the Rust toolchains that you have. `rust-toolchain.toml` and `cargo +nightly` still
  choose the compiler, but Cargo itself is always this one. Your projects need no changes, and can
  still be built with the official Cargo.
- **It updates itself** once a day in the background. To turn that off, set `auto-update = false` under
  `[fork]` in `~/.cargo/config.toml`. `cargo self-update` updates immediately.
- **To go back to the official Cargo,** run the script again to remove this one, and delete
  `~/.cargo/storage`:

  ```sh
  curl -fsSL https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.sh | sh -s -- --uninstall
  ```

  ```powershell
  & ([scriptblock]::Create((irm https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.ps1))) -Uninstall
  ```

## What is different

| | |
|---|---|
| **Dependencies are compiled once** | Another worktree, another project, or a build after `cargo clean` takes them from `~/.cargo/storage`. They share the space on disk if the file system supports it. |
| **`check`, `clippy` and `doc` use what `build` compiled** | Dependencies that were already compiled aren't checked again. |
| **Nothing changed, nothing done** | A repeated `build`, `check`, `clippy`, `run` or `doc` finishes almost at once. |
| **rustup starts once at most** | Otherwise it can start before every run of the compiler. |
| **Better use of the computer** | Crates are unpacked in parallel. Fewer compilers run while memory is low, on Windows and Linux. Builds in the background use the fast cores on Windows. |
| **It cleans up** | Compiled dependencies that weren't used for 14 days are deleted automatically. |

Most of this can be turned off. [`fork/features`](fork/features) has a page for each feature. For
example, in `~/.cargo/config.toml`:

```toml
[fork]
shared-units = false
```

## Limits

- The first build on a computer isn't faster, and your own crates are compiled in each checkout.
- Dependencies are only shared if the compiler, version, features, profile and flags are the same, and
  if the project is on the same drive as `~/.cargo`.
- Nothing is shared when a `RUSTC_WRAPPER` like sccache is used.
- It is based on the development version of Cargo, so its version number is higher than that of stable
  Rust. It is tested with the latest stable toolchain on Linux, macOS and Windows.

Please don't report problems with this fork to the Cargo team. [`fork/README.md`](fork/README.md)
explains how it is developed.

The README of Cargo follows.

---

# Cargo

Cargo downloads your Rust project’s dependencies and compiles your project.

**To start using Cargo**, learn more at [The Cargo Book].

**To start developing Cargo itself**, read the [Cargo Contributor Guide].

[The Cargo Book]: https://doc.rust-lang.org/cargo/
[Cargo Contributor Guide]: https://rust-lang.github.io/cargo/contrib/

> The Cargo binary distributed through with Rust is maintained by the Cargo
> team for use by the wider ecosystem.
> For all other uses of this crate (as a binary or library) this is maintained
> by the Cargo team, primarily for use by Cargo and not intended for external
> use (except as a transitive dependency). This crate may make major changes to
> its APIs.


## Compiling from Source

### Requirements

Cargo requires the following tools and packages to build:

* `cargo` and `rustc`
* A C compiler [for your platform](https://github.com/rust-lang/cc-rs#compile-time-requirements)
* `git` (to clone this repository)

**Other requirements:**

The following are optional based on your platform and needs.

* `pkg-config` — This is used to help locate system packages, such as `libssl` headers/libraries. This may not be required in all cases, such as using vendored OpenSSL, or on Windows.
* OpenSSL — Only needed on Unix-like systems and only if the `vendored-openssl` Cargo feature is not used.

  This requires the development headers, which can be obtained from the `libssl-dev` package on Ubuntu or `openssl-devel` with apk or yum or the `openssl` package from Homebrew on macOS.

  If using the `vendored-openssl` Cargo feature, then a static copy of OpenSSL will be built from source instead of using the system OpenSSL.
  This may require additional tools such as `perl` and `make`.

  On macOS, common installation directories from Homebrew, MacPorts, or pkgsrc will be checked. Otherwise it will fall back to `pkg-config`.

  On Windows, the system-provided Schannel will be used instead.

  LibreSSL is also supported.

**Optional system libraries:**

The build will automatically use vendored versions of the following libraries. However, if they are provided by the system and can be found with `pkg-config`, then the system libraries will be used instead:

* [`libcurl`](https://curl.se/libcurl/) — Used for network transfers.
* [`libgit2`](https://libgit2.org/) — Used for fetching git dependencies.
* [`libssh2`](https://www.libssh2.org/) — Used for SSH access to git repositories.
* [`libz`](https://zlib.net/) (AKA zlib) — Used by the above C libraries for data compression. (Rust code uses [`zlib-rs`](https://github.com/trifectatechfoundation/zlib-rs) instead.)

It is recommended to use the vendored versions as they are the versions that are tested to work with Cargo.

### Compiling

First, you'll want to check out this repository

```
git clone https://github.com/rust-lang/cargo.git
cd cargo
```

With `cargo` already installed, you can simply run:

```
cargo build --release
```

## Adding new subcommands to Cargo

Cargo is designed to be extensible with new subcommands without having to modify
Cargo itself. See [Custom subcommands] for more details and the [Cargo Plugins
category] on crates.io for a list of community-developed subcommands.

[Custom subcommands]: https://doc.rust-lang.org/cargo/reference/external-tools.html#custom-subcommands
[Cargo Plugins category]: https://crates.io/categories/development-tools::cargo-plugins


## Releases

Cargo releases coincide with Rust releases.
High level release notes are available as part of [Rust's release notes][rel].
Detailed release notes are available in the [changelog].

[rel]: https://github.com/rust-lang/rust/blob/master/RELEASES.md
[changelog]: https://doc.rust-lang.org/nightly/cargo/CHANGELOG.html

## Reporting issues

Found a bug? We'd love to know about it!

Please report all issues on the GitHub [issue tracker][issues].

[issues]: https://github.com/rust-lang/cargo/issues

## Contributing

See the **[Cargo Contributor Guide]** for a complete introduction
to contributing to Cargo.

Code documentation: <https://doc.rust-lang.org/nightly/nightly-rustc/cargo/>

## License

Cargo is primarily distributed under the terms of both the MIT license
and the Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Third party software

This product includes software developed by the OpenSSL Project
for use in the OpenSSL Toolkit (https://www.openssl.org/).

In binary form, this product includes software that is licensed under the
terms of the GNU General Public License, version 2, with a linking exception,
which can be obtained from the [upstream repository][1].

See [LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY) for details.

[1]: https://github.com/libgit2/libgit2

