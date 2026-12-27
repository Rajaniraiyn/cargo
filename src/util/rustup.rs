//! Avoids starting rustup for every rustc.
//!
//! If `rustc` on `PATH` is a rustup proxy, each use of it first starts rustup, which finds the
//! toolchain to use and then starts the real rustc. On Windows this takes about 100 ms.
//!
//! Cargo already avoids it (see `GlobalContext::get_tool`), and can cache what it learns about
//! rustc, but only if rustup started Cargo and thus has set `RUSTUP_TOOLCHAIN`. This finds the
//! toolchain in the same way as rustup so that this also works if Cargo is started directly.
//!
//! It also understands `cargo +nightly`, for which usually rustup has to start Cargo.
//!
//! If anything is unusual, or rustup may have to install something, then it is asked once, in the
//! current directory. Otherwise, it would decide for each crate in the directory of that crate, and
//! use the `rust-toolchain.toml` that packages like `quote` contain.

use std::env::consts::EXE_EXTENSION;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cargo_util::paths;
use serde::Deserialize;

/// rustup's `settings.toml`.
#[derive(Deserialize)]
struct Settings {
    default_toolchain: Option<String>,
    default_host_triple: Option<String>,
    #[serde(default)]
    overrides: toml::Table,
}

/// `rust-toolchain.toml`. rustup has to be asked if there are other settings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolchainFile {
    toolchain: ToolchainSection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolchainSection {
    channel: String,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default)]
    targets: Vec<String>,
    /// This only matters when a toolchain is installed.
    #[serde(default, rename = "profile")]
    _profile: Option<String>,
}

/// Sets what rustup would have set if it had started Cargo.
///
/// This has to be called before anything reads the environment or starts a thread.
#[expect(
    clippy::disallowed_methods,
    reason = "runs before `GlobalContext` reads the environment"
)]
pub fn skip_proxies() {
    if let Some((toolchain, home)) = find_toolchain() {
        // SAFETY: The caller makes sure that there are no other threads.
        unsafe {
            std::env::set_var("RUSTUP_TOOLCHAIN", toolchain);
            std::env::set_var("RUSTUP_HOME", home);
        }
    }
}

/// The arguments without a `+toolchain`.
pub fn args() -> Vec<OsString> {
    let mut args = std::env::args_os().collect::<Vec<_>>();
    if requested_toolchain().is_some() {
        args.remove(1);
    }
    args
}

/// The `nightly` of `cargo +nightly`, if there is a rustup that can provide it.
#[expect(
    clippy::disallowed_methods,
    reason = "runs before `GlobalContext` reads the environment"
)]
fn requested_toolchain() -> Option<String> {
    let arg = std::env::args_os().nth(1)?.into_string().ok()?;
    let name = arg.strip_prefix('+').filter(|name| !name.is_empty())?;
    // Upstream's tests expect that this is an error.
    let is_supported = std::env::var_os("__CARGO_TEST_NO_FORK_DEFAULTS").is_none()
        && paths::resolve_executable(Path::new("rustup")).is_ok();
    is_supported.then(|| name.to_owned())
}

/// Finds the toolchain that a rustup proxy would use, and rustup's home.
#[expect(
    clippy::disallowed_methods,
    reason = "runs before `GlobalContext` reads the environment"
)]
fn find_toolchain() -> Option<(String, PathBuf)> {
    if let Some(name) = requested_toolchain() {
        let home = home::rustup_home().ok()?;
        let installed =
            read_settings(&home).and_then(|settings| find_installed(&name, &settings, &home));
        // Otherwise rustup installs it, or says what is wrong, when a compiler is started.
        return Some((installed.unwrap_or(name), home));
    }
    if ["RUSTUP_TOOLCHAIN", "RUSTC"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    let rustc = paths::resolve_executable(Path::new("rustc")).ok()?;
    if !is_proxy(&rustc) {
        return None;
    }
    let home = home::rustup_home().ok()?;
    let toolchain = find_in(&std::env::current_dir().ok()?, &home).or_else(|| ask(&rustc))?;
    Some((toolchain, home))
}

/// Proxies are links to, or copies of, rustup itself, and usually next to it.
fn is_proxy(rustc: &Path) -> bool {
    let is_same = |rustup: &Path| {
        let len = |path: &Path| Some(fs::metadata(path).ok()?.len());
        let (Some(rustc_len), Some(rustup_len)) = (len(rustc), len(rustup)) else {
            return false;
        };
        // Homebrew has scripts that start them.
        let is_script = || {
            let read = |path: &Path| fs::read_to_string(path).unwrap_or_default();
            rustc_len < 4096 && read(rustc).replace("bin/rustc", "bin/rustup") == read(rustup)
        };
        rustc_len == rustup_len || is_script()
    };
    let neighbor = rustc.with_file_name("rustup").with_extension(EXE_EXTENSION);
    if neighbor.exists() {
        is_same(&neighbor)
    } else {
        paths::resolve_executable(Path::new("rustup")).is_ok_and(|rustup| is_same(&rustup))
    }
}

/// Lets rustup choose, and install what is missing. A path is also a valid `RUSTUP_TOOLCHAIN`.
fn ask(rustc: &Path) -> Option<String> {
    let output = Command::new(rustc)
        .args(["--print", "sysroot"])
        .stderr(Stdio::inherit())
        .output()
        .ok()?;
    let sysroot = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !sysroot.trim().is_empty()).then(|| sysroot.trim().to_owned())
}

fn find_in(cwd: &Path, home: &Path) -> Option<String> {
    let settings = read_settings(home)?;
    if !settings.overrides.is_empty() {
        let cwd = cwd.canonicalize().ok()?;
        let applies = |dir: &String| fs::canonicalize(dir).is_ok_and(|dir| cwd.starts_with(dir));
        if settings.overrides.keys().any(applies) {
            return None;
        }
    }
    let file = cwd.ancestors().find_map(|dir| {
        ["rust-toolchain", "rust-toolchain.toml"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.exists())
    });
    let Some(file) = file else {
        return find_installed(settings.default_toolchain.as_ref()?, &settings, home);
    };
    let file: ToolchainFile = toml::from_str(&fs::read_to_string(file).ok()?).ok()?;
    let name = find_installed(&file.toolchain.channel, &settings, home)?;
    has_components(&home.join("toolchains").join(&name), &file.toolchain).then_some(name)
}

/// Whether everything that the `rust-toolchain.toml` asks for is installed.
fn has_components(toolchain: &Path, wanted: &ToolchainSection) -> bool {
    if wanted.components.is_empty() && wanted.targets.is_empty() {
        return true;
    }
    let installed = fs::read_to_string(toolchain.join("lib/rustlib/components"));
    let installed = installed.unwrap_or_default();
    let Some(host) = installed
        .lines()
        .find_map(|line| line.strip_prefix("cargo-"))
    else {
        return false;
    };
    let has = |name: String| installed.lines().any(|line| line == name);
    wanted.components.iter().all(|name| {
        has(name.clone()) || has(format!("{name}-{host}")) || has(format!("{name}-preview-{host}"))
    }) && wanted
        .targets
        .iter()
        .all(|target| has(format!("rust-std-{target}")))
}

fn read_settings(home: &Path) -> Option<Settings> {
    toml::from_str(&fs::read_to_string(home.join("settings.toml")).ok()?).ok()
}

fn find_installed(name: &str, settings: &Settings, home: &Path) -> Option<String> {
    if Path::new(name).components().count() != 1 || name.starts_with('.') {
        return None;
    }
    let is_installed = |name: &str| {
        home.join("toolchains")
            .join(name)
            .join("bin")
            .join("rustc")
            .with_extension(EXE_EXTENSION)
            .is_file()
    };
    // The full name first, `stable-x86_64-unknown-linux-gnu` instead of `stable`.
    let host = settings.default_host_triple.as_deref().or_else(|| {
        // If it isn't set, it is the one that rustup was built for, as this Cargo most likely.
        let host = env!("RUST_HOST_TARGET");
        let default = settings.default_toolchain.as_deref()?;
        default.ends_with(host).then_some(host)
    });
    if let Some(host) = host {
        let full = format!("{name}-{host}");
        if is_installed(&full) {
            return Some(full);
        }
    }
    is_installed(name).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxies() {
        let bin = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &str| {
            let path = bin.path().join(name).with_extension(EXE_EXTENSION);
            fs::write(&path, contents).unwrap();
            path
        };
        write("rustup", "#!/bin/bash\nexec /opt/libexec/bin/rustup \"$@\"");
        let rustc = write("rustc", "#!/bin/bash\nexec /opt/libexec/bin/rustc \"$@\"");
        assert!(is_proxy(&rustc));
        write("rustc", "#!/bin/bash\nexec /opt/other/bin/rustc \"$@\"");
        assert!(!is_proxy(&rustc));
    }

    fn home(settings: &str, installed: &[&str]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("settings.toml"), settings).unwrap();
        for name in installed {
            let bin = home.path().join("toolchains").join(name).join("bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join("rustc").with_extension(EXE_EXTENSION), "").unwrap();
        }
        home
    }

    #[test]
    fn default_toolchain() {
        let cwd = tempfile::tempdir().unwrap();
        let find = |settings: &str, installed: &[&str]| {
            find_in(cwd.path(), home(settings, installed).path())
        };
        let full = "default_toolchain = 'stable-x'";
        assert_eq!(find(full, &["stable-x"]).as_deref(), Some("stable-x"));
        assert_eq!(find(full, &["nightly-x"]), None);
        assert_eq!(find("", &["stable-x"]), None);
        let short = "default_toolchain = 'stable'\ndefault_host_triple = 'x'";
        assert_eq!(find(short, &["stable-x"]).as_deref(), Some("stable-x"));
        let overridden = |dir: &Path| {
            let dir = dir.display();
            let settings =
                format!("default_toolchain = 'stable-x'\n[overrides]\n'{dir}' = 'nightly-x'");
            find(&settings, &["stable-x", "nightly-x"])
        };
        assert_eq!(overridden(cwd.path()), None);
        let other = tempfile::tempdir().unwrap();
        assert_eq!(overridden(other.path()).as_deref(), Some("stable-x"));
        let host = env!("RUST_HOST_TARGET");
        let nightly = format!("nightly-{host}");
        let settings = |default: &str| {
            toml::from_str::<Settings>(&format!("default_toolchain = '{default}'")).unwrap()
        };
        let home = home("", &[&nightly]);
        let find = |default: &str| find_installed("nightly", &settings(default), home.path());
        assert_eq!(find(&format!("stable-{host}")), Some(nightly.clone()));
        assert_eq!(find("mine"), None);
    }

    #[test]
    fn toolchain_file() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path().join("src");
        fs::create_dir(&cwd).unwrap();
        let home = home(
            "default_toolchain = 'stable-x'\ndefault_host_triple = 'x'",
            &["stable-x", "nightly-x"],
        );
        let find = |contents: &str| {
            fs::write(project.path().join("rust-toolchain.toml"), contents).unwrap();
            find_in(&cwd, home.path())
        };
        let nightly = find("[toolchain]\nchannel = 'nightly'");
        assert_eq!(nightly.as_deref(), Some("nightly-x"));
        assert_eq!(find("[toolchain]\nchannel = 'beta'"), None);
        assert_eq!(find("[toolchain]\nchannel = '../nightly-x'"), None);
        let rustlib = home.path().join("toolchains/nightly-x/lib/rustlib");
        fs::create_dir_all(&rustlib).unwrap();
        let installed = "cargo-x\nrust-src\nclippy-preview-x\nrust-std-x\nrust-std-wasm\n";
        fs::write(rustlib.join("components"), installed).unwrap();
        let has = |settings: &str| {
            find(&format!("[toolchain]\nchannel = 'nightly'\n{settings}")).is_some()
        };
        assert!(has(
            "components = ['rust-src', 'clippy']\ntargets = ['wasm']"
        ));
        assert!(!has("components = ['miri']"));
        assert!(!has("targets = ['arm']"));
        assert!(has("profile = 'complete'"));
        assert!(!has("path = 'x'"));
    }
}
