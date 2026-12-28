//! Updates this Cargo if `fork/install.sh` or `fork/install.ps1` installed it.

use std::env::consts::EXE_SUFFIX;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail};
use cargo::CargoResult;
use cargo::util::errors::HttpNotSuccessful;
use cargo::util::fork;
use cargo::util::network::retry::with_retry;
use cargo_util::{ProcessBuilder, Sha256};

use crate::command_prelude::*;

const RELEASES: &str = "https://github.com/Rajaniraiyn/cargo/releases";
const TARGET: &str = env!("RUST_HOST_TARGET");
/// Like `1.103.0-1`. Only set for releases.
const VERSION: Option<&str> = option_env!("CARGO_FORK_RELEASE");

pub fn cli() -> Command {
    subcommand("self-update")
        .about("Update this fork of Cargo")
        .arg_silent_suggestion()
}

pub fn exec(gctx: &mut GlobalContext, _args: &ArgMatches) -> CliResult {
    Ok(update(gctx)?)
}

fn update(gctx: &GlobalContext) -> CargoResult<()> {
    let Some((exe, _)) = installation(gctx) else {
        bail!(
            "this Cargo wasn't installed by the fork's install script\n\n\
             help: update it with the tool that installed it"
        );
    };
    if let Some(flag) = gctx.offline_flag() {
        bail!("can't update with `{flag}`");
    }
    let checksums = download(gctx, &format!("{RELEASES}/latest/download/SHA256SUMS"))?;
    let checksums = String::from_utf8(checksums).context("invalid checksums")?;
    let (checksum, version) = find_release(&checksums)?;
    if VERSION == Some(version) {
        let message = format!("Cargo {version} is the latest");
        return gctx.shell().status("Unchanged", message);
    }
    let name = format!("Cargo {version}");
    gctx.shell().status("Downloading", &name)?;
    let archive = download(
        gctx,
        &format!("{RELEASES}/download/v{version}/cargo-{version}-{TARGET}.tar.gz"),
    )?;
    if Sha256::new().update(&archive).finish_hex() != checksum {
        bail!("the checksum of the download is wrong, nothing was changed");
    }
    replace(&exe, &archive)?;
    gctx.shell().status("Installed", &name)
}

/// Checks for an update once a day, without waiting for it.
pub fn start_in_background(gctx: &GlobalContext, command: &str) {
    // The script creates this file unless a certain version was requested.
    let stamp = gctx
        .cargo_home()
        .as_path_unlocked()
        .join("fork/auto-update");
    if command == "self-update"
        || VERSION.is_none()
        || !stamp.exists()
        || fork::is_recent(&stamp, Duration::from_secs(24 * 60 * 60))
        || cargo_util::is_ci()
        || gctx.offline_flag().is_some()
        || !fork::enabled(gctx, "auto-update")
    {
        return;
    }
    let Some((exe, dir)) = installation(gctx) else {
        return;
    };
    if fs::write(&stamp, "").is_err() {
        return;
    }
    let mut process = Process::new(exe);
    process
        .arg("self-update")
        // The working directory may have configuration, or be deleted meanwhile.
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        process.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = process.spawn();
}

/// This program and the directory of the install script, `$CARGO_HOME/fork`, if that installed it.
fn installation(gctx: &GlobalContext) -> Option<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let dir = gctx.cargo_home().as_path_unlocked().join("fork");
    let is_installed = exe.parent()?.canonicalize().ok()? == dir.join("bin").canonicalize().ok()?;
    is_installed.then_some((exe, dir))
}

fn download(gctx: &GlobalContext, url: &str) -> CargoResult<Vec<u8>> {
    with_retry(gctx, || {
        let request = http::Request::get(url).body(Vec::new())?;
        let response = gctx.http_async()?.request_blocking(request)?;
        if response.status() != http::StatusCode::OK {
            return Err(HttpNotSuccessful::new_from_response(response, url).into());
        }
        Ok(response.into_body())
    })
    .with_context(|| format!("failed to download `{url}`"))
}

/// Finds the checksum and the version for this platform.
fn find_release(checksums: &str) -> CargoResult<(&str, &str)> {
    checksums
        .lines()
        .find_map(|line| {
            let (checksum, name) = line.split_once("  ")?;
            let version = name
                .strip_prefix("cargo-")?
                .strip_suffix(".tar.gz")?
                .strip_suffix(TARGET)?
                .strip_suffix('-')?;
            Some((checksum, version))
        })
        .with_context(|| format!("the latest release doesn't support `{TARGET}`"))
}

fn replace(exe: &Path, archive: &[u8]) -> CargoResult<()> {
    let dir = exe.parent().unwrap();
    let name = format!("cargo{EXE_SUFFIX}");
    let mut new = tempfile::Builder::new()
        .prefix(".new-")
        .suffix(EXE_SUFFIX)
        .tempfile_in(dir)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()? == Path::new(&name) {
            io::copy(&mut entry, &mut new)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        new.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    // It can't be started while it is open.
    let new = new.into_temp_path();
    ProcessBuilder::new(&*new)
        .arg("--version")
        .exec_with_output()
        .context("the new version doesn't run on this system, nothing was changed")?;

    // Windows doesn't delete a running program, but it can be renamed.
    for entry in fs::read_dir(dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with(".old-") {
            let _ = fs::remove_file(entry.path());
        }
    }
    if cfg!(windows) {
        let old = dir.join(format!(".old-{}{EXE_SUFFIX}", std::process::id()));
        fs::rename(exe, &old)?;
        if let Err(e) = new.persist(exe) {
            fs::rename(&old, exe)?;
            return Err(e.into());
        }
    } else {
        new.persist(exe)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_release() {
        let checksums =
            format!("ab  cargo-1.2.3-4-other.tar.gz\ncd  cargo-1.2.3-4-{TARGET}.tar.gz\n");
        assert_eq!(find_release(&checksums).unwrap(), ("cd", "1.2.3-4"));
        assert!(find_release("ab  cargo-1.2.3-4-other.tar.gz\n").is_err());
    }

    #[test]
    fn replaces_only_with_a_working_program() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(format!("cargo{EXE_SUFFIX}"));
        fs::write(&exe, "old").unwrap();
        let pack = |contents: &[u8]| {
            let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            tar.append_data(&mut header, format!("cargo{EXE_SUFFIX}"), contents)
                .unwrap();
            tar.into_inner().unwrap().finish().unwrap()
        };
        assert!(replace(&exe, &pack(b"broken")).is_err());
        assert_eq!(fs::read(&exe).unwrap(), b"old");

        // Something that has `--version`.
        let program = cargo_util::paths::resolve_executable(Path::new("git")).unwrap();
        let program = fs::read(program).unwrap();
        if replace(&exe, &pack(&program)).is_ok() {
            assert!(fs::read(&exe).unwrap() == program);
        }
    }
}
