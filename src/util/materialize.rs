//! Making a file appear at a new path by the cheapest method the filesystem allows.
//!
//! The order follows the decision table in `fork/research/2026-12-mechanisms.md`:
//!
//! 1. **clone** (reflink): `FICLONE` on Linux, `clonefile` on macOS. No data is
//!    written and the copy is a new inode, so it is safe for every kind of file.
//! 2. **hardlink**, only for [`FileKind::Immutable`] files (rlib/rmeta, which
//!    rustc always replaces with a new inode), never on Windows, and never on
//!    filesystems where a link is a hidden copy or a network round trip
//!    (overlayfs, NFS, SMB, FUSE, 9p).
//! 3. **copy**.
//!
//! Whether clone and hardlink work is probed on the first file between a pair
//! of filesystems and remembered for the rest of the [`Materializer`]'s life.
//! A failed clone or link always falls back to the next method; only a failed
//! copy is an error.
//!
//! Every method keeps the source's modification time and permissions, because
//! Cargo's mtime-based freshness compares them.

use std::fs;
use std::io;
use std::path::Path;

use cargo_util::collections::HashMap;
use filetime::FileTime;

/// What a file is, which decides the methods allowed for it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// Never written in place after it is created (rustc's rlib and rmeta:
    /// rustc writes a temporary file and renames it). May be hardlinked.
    Immutable,
    /// Anything else: executables (some linkers and `strip` write in place),
    /// fingerprints, dep-info, build-script output. Never hardlinked.
    Mutable,
}

/// How a file was materialized.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Method {
    Clone,
    Hardlink,
    Copy,
}

/// Bytes materialized, by method.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub cloned: u64,
    pub linked: u64,
    pub copied: u64,
}

impl Totals {
    pub fn bytes(&self) -> u64 {
        self.cloned + self.linked + self.copied
    }

    fn add(&mut self, method: Method, len: u64) {
        self.files += 1;
        match method {
            Method::Clone => self.cloned += len,
            Method::Hardlink => self.linked += len,
            Method::Copy => self.copied += len,
        }
    }
}

/// What is known about a pair of filesystems.
#[derive(Copy, Clone, Debug)]
struct Caps {
    /// `None` until a clone has been tried.
    clone: Option<bool>,
    /// `None` until a link has been tried.
    hardlink: Option<bool>,
}

/// Materializes files, probing each pair of filesystems once.
#[derive(Default)]
pub struct Materializer {
    caps: HashMap<(u64, u64), Caps>,
    pub totals: Totals,
}

impl Materializer {
    pub fn new() -> Materializer {
        Materializer::default()
    }

    /// Creates `to` (which must not exist) with the contents, permissions and
    /// modification time of the regular file `from`.
    pub fn materialize(&mut self, from: &Path, to: &Path, kind: FileKind) -> io::Result<Method> {
        let md = fs::symlink_metadata(from)?;
        if !md.is_file() {
            return Err(io::Error::other(format!(
                "{} is not a regular file",
                from.display()
            )));
        }
        let key = (device(&md), to.parent().map_or(0, device_of_dir));
        let caps = *self.caps.entry(key).or_insert_with(|| Caps {
            clone: if cfg!(any(target_os = "linux", target_os = "macos")) {
                None
            } else {
                Some(false)
            },
            hardlink: if cfg!(windows) || links_are_unsafe(to) {
                Some(false)
            } else {
                None
            },
        });

        if caps.clone != Some(false) {
            match clone(from, to) {
                Ok(()) => {
                    self.caps.get_mut(&key).unwrap().clone = Some(true);
                    keep_metadata(&md, to)?;
                    self.totals.add(Method::Clone, md.len());
                    return Ok(Method::Clone);
                }
                Err(e) => {
                    let _ = fs::remove_file(to);
                    if is_unsupported(&e) {
                        self.caps.get_mut(&key).unwrap().clone = Some(false);
                    }
                    tracing::debug!("clone {} failed: {e}", from.display());
                }
            }
        }

        if kind == FileKind::Immutable && caps.hardlink != Some(false) {
            match fs::hard_link(from, to) {
                Ok(()) => {
                    self.caps.get_mut(&key).unwrap().hardlink = Some(true);
                    self.totals.add(Method::Hardlink, md.len());
                    return Ok(Method::Hardlink);
                }
                Err(e) => {
                    let _ = fs::remove_file(to);
                    // EMLINK and the like are about this one file; EXDEV and
                    // EPERM (`fs.protected_hardlinks`) are about the pair.
                    if is_unsupported(&e) || e.kind() == io::ErrorKind::PermissionDenied {
                        self.caps.get_mut(&key).unwrap().hardlink = Some(false);
                    }
                    tracing::debug!("hardlink {} failed: {e}", from.display());
                }
            }
        }

        fs::copy(from, to)?;
        keep_metadata(&md, to)?;
        self.totals.add(Method::Copy, md.len());
        Ok(Method::Copy)
    }

    /// Writes `contents` to a new file `to`, with the permissions and
    /// modification time of `like`. Used for files that are rewritten while
    /// they are materialized.
    pub fn write_like(&mut self, like: &Path, to: &Path, contents: &[u8]) -> io::Result<()> {
        let md = fs::symlink_metadata(like)?;
        fs::write(to, contents)?;
        keep_metadata(&md, to)?;
        self.totals.add(Method::Copy, contents.len() as u64);
        Ok(())
    }
}

/// Gives `to` the permissions and modification time in `md`.
fn keep_metadata(md: &fs::Metadata, to: &Path) -> io::Result<()> {
    fs::set_permissions(to, md.permissions())?;
    let mtime = FileTime::from_last_modification_time(md);
    let atime = FileTime::from_last_access_time(md);
    filetime::set_file_times(to, atime, mtime)
}

fn is_unsupported(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices | io::ErrorKind::InvalidInput
    ) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        return [
            libc::EOPNOTSUPP,
            libc::ENOTSUP,
            libc::ENOTTY,
            libc::EXDEV,
            libc::EINVAL,
            libc::ENOSYS,
        ]
        .contains(&code);
    }
    false
}

#[cfg(unix)]
fn device(md: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    md.dev()
}

#[cfg(not(unix))]
fn device(_md: &fs::Metadata) -> u64 {
    0
}

fn device_of_dir(dir: &Path) -> u64 {
    fs::metadata(dir).map_or(0, |md| device(&md))
}

#[cfg(target_os = "linux")]
fn clone(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let src = fs::File::open(from)?;
    let dst = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    // SAFETY: both descriptors are open for the duration of the call.
    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE as _, src.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn clone(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    // SAFETY: both are valid NUL-terminated paths.
    let rc = unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn clone(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Whether a hardlink under `path` is really a copy or a network round trip:
/// overlayfs (a link from a lower layer is a silent copy-up), NFS, SMB, FUSE
/// and 9p. Decided from `statfs`, not from errors, because none of these fail.
#[cfg(target_os = "linux")]
fn links_are_unsafe(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const OVERLAYFS: i64 = 0x794c_7630;
    const NFS: i64 = 0x6969;
    const SMB: i64 = 0x517b;
    const SMB2: i64 = 0xfe53_4d42;
    const CIFS: i64 = 0xff53_4d42;
    const FUSE: i64 = 0x6573_5546;
    const V9FS: i64 = 0x0102_1997;
    let dir = path.parent().unwrap_or(path);
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `statfs` is plain data and `c` is a valid path.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return true;
    }
    #[allow(clippy::unnecessary_cast)]
    let kind = st.f_type as i64;
    [OVERLAYFS, NFS, SMB, SMB2, CIFS, FUSE, V9FS].contains(&kind)
}

#[cfg(not(target_os = "linux"))]
fn links_are_unsafe(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_contents_and_mtime() {
        let dir = std::env::temp_dir().join(format!("cargo-materialize-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let from = dir.join("a.rlib");
        fs::write(&from, b"hello").unwrap();
        let mtime = FileTime::from_unix_time(1_000_000_000, 123_000_000);
        filetime::set_file_mtime(&from, mtime).unwrap();

        let mut m = Materializer::new();
        for (i, kind) in [FileKind::Immutable, FileKind::Mutable]
            .into_iter()
            .enumerate()
        {
            let to = dir.join(format!("b{i}"));
            m.materialize(&from, &to, kind).unwrap();
            assert_eq!(fs::read(&to).unwrap(), b"hello");
            let md = fs::metadata(&to).unwrap();
            assert_eq!(FileTime::from_last_modification_time(&md), mtime);
        }
        assert_eq!(m.totals.files, 2);
        assert_eq!(m.totals.bytes(), 10);
        fs::remove_dir_all(&dir).unwrap();
    }
}
