//! The fork's `fast-rustc` deviation: skip the rustup proxy.
//!
//! When `rustc` on `PATH` is a [rustup] proxy, every invocation first spends
//! 10-30 ms working out which toolchain to run, and Cargo starts rustc hundreds
//! of times per build. Upstream already avoids the proxy when `RUSTUP_TOOLCHAIN`
//! is set (see `GlobalContext::get_tool`), which is the case when Cargo itself
//! was started by rustup. When Cargo is started directly (as this fork usually
//! is) that isn't the case, so we ask the proxy once which toolchain it would
//! run (`rustc --print sysroot`) and use `<sysroot>/bin/rustc` from then on.
//!
//! This never changes *which* toolchain runs. Whenever anything is uncertain
//! we return `None` and Cargo behaves as stock Cargo does:
//!
//! - `RUSTC`, `build.rustc`, `RUSTC_WRAPPER` or `RUSTC_WORKSPACE_WRAPPER` is set;
//! - `RUSTUP_TOOLCHAIN` is set (upstream's own shortcut handles that case);
//! - `rustc` on `PATH` is not a rustup proxy (it isn't next to a `rustup` binary of
//!   the same size, e.g. a mise or asdf shim, or a real compiler);
//! - the proxy's answer isn't `<RUSTUP_HOME>/toolchains/<name>`, such as for a
//!   linked toolchain whose name we can't recover;
//! - `<sysroot>/bin/rustc` doesn't exist or is itself a proxy.
//!
//! The proxy also sets `RUSTUP_TOOLCHAIN`, `RUSTUP_HOME` and prepends the
//! toolchain's `bin` to `PATH` for the processes it starts. Proc macros and
//! linkers run inside rustc can call `cargo`/`rustc` and rely on that, so we
//! set the same variables on the rustc and rustdoc processes we start
//! ([`FastToolchain::env`]). The probe runs in the workspace root, because that
//! is where the proxy would look for `rust-toolchain.toml` and directory
//! overrides when rustc runs there.
//!
//! [rustup]: https://rustup.rs

use std::env::consts::EXE_EXTENSION;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use cargo_util::ProcessBuilder;
use tracing::debug;

use crate::GlobalContext;
use crate::fork::Deviation;

/// The real toolchain a rustup proxy would have run.
#[derive(Debug, Clone)]
pub struct FastToolchain {
    /// `<RUSTUP_HOME>/toolchains/<name>`.
    pub sysroot: PathBuf,
    /// What rustup's proxy sets for the processes it starts.
    pub env: Vec<(&'static str, OsString)>,
}

impl FastToolchain {
    /// `<sysroot>/bin/<tool>`, if it exists.
    pub fn tool(&self, tool: &str) -> Option<PathBuf> {
        let path = self
            .sysroot
            .join("bin")
            .join(tool)
            .with_extension(EXE_EXTENSION);
        path.is_file().then_some(path)
    }

    /// Whether `program` is one of this toolchain's tools.
    pub fn owns(&self, program: &Path) -> bool {
        program.starts_with(self.sysroot.join("bin"))
    }

    /// Sets the environment rustup's proxy would have set on `cmd`.
    pub fn apply_env(&self, cmd: &mut ProcessBuilder) {
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
    }
}

/// Resolves the real toolchain behind the rustup proxy, or `None` to leave
/// everything as stock Cargo has it. `dir` is where rustc will run.
pub fn resolve(gctx: &GlobalContext, dir: &Path) -> Option<FastToolchain> {
    if !gctx.fork().ok()?.is_enabled(Deviation::FastRustc) {
        return None;
    }
    let build = gctx.build_config().ok()?;
    let uncertain = build.rustc.is_some()
        || build.rustc_wrapper.is_some()
        || build.rustc_workspace_wrapper.is_some()
        || [
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
        ]
        .iter()
        .any(|var| gctx.get_env_os(var).is_some());
    if uncertain {
        return None;
    }

    // Is `rustc` on PATH a rustup proxy? Proxies are links to (or copies of)
    // the `rustup` binary next to them.
    let path = gctx.get_env_os("PATH")?;
    let proxy = std::env::split_paths(path)
        .map(|d| d.join("rustc").with_extension(EXE_EXTENSION))
        .find(|c| c.is_file())?;
    let rustup = proxy.with_file_name("rustup").with_extension(EXE_EXTENSION);
    let proxy_len = proxy.metadata().ok()?.len();
    if rustup.metadata().ok()?.len() != proxy_len {
        return None;
    }

    let mut probe = ProcessBuilder::new(&proxy);
    probe
        .cwd(dir)
        .arg("--print")
        .arg("sysroot")
        .env_remove("RUSTC_LOG");
    let output = probe.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let sysroot = PathBuf::from(String::from_utf8(output.stdout).ok()?.trim());

    // `<RUSTUP_HOME>/toolchains/<name>`, so that we know what to tell nested
    // processes.
    let name = sysroot.file_name()?.to_owned();
    let toolchains = sysroot.parent()?;
    if toolchains.file_name()? != "toolchains" {
        return None;
    }
    let rustup_home = toolchains.parent()?.to_path_buf();

    let real = sysroot
        .join("bin")
        .join("rustc")
        .with_extension(EXE_EXTENSION);
    if !real.is_file() || real.metadata().ok()?.len() == proxy_len {
        return None;
    }

    let bin = sysroot.join("bin");
    let mut dirs = vec![bin];
    dirs.extend(std::env::split_paths(path));
    let new_path = std::env::join_paths(dirs).ok()?;
    debug!(
        "fast-rustc: using {} instead of {}",
        real.display(),
        proxy.display()
    );
    Some(FastToolchain {
        sysroot,
        env: vec![
            ("RUSTUP_TOOLCHAIN", name),
            ("RUSTUP_HOME", rustup_home.into_os_string()),
            ("PATH", new_path),
        ],
    })
}
