//! The on-disk cache: content-addressed objects, manifests and compiler probes.
//!
//! ```text
//! $CARGO_HOME/.fork/objcache/
//!   v1/o/<2 hex>/<blake3 of object>     objects, never modified once published
//!   v1/m/<2 hex>/<key>                  manifests (JSON): candidate results for a key
//!   v1/c/<hash of path, size, mtime>    compiler probes (JSON)
//!   shims/<hash>/                        compiler-named links to cargo (see `inject`)
//!   trim.stamp                           when the size budget was last enforced
//! ```
//!
//! Every file is published by writing a temporary file in the same directory
//! and renaming it into place, so readers see whole files or nothing, and any
//! number of cargo processes and shims can use the cache at once. Losing a
//! race only loses a cache entry: two shims storing the same key both write
//! a manifest and the last rename wins.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use filetime::FileTime;
use serde::{Deserialize, Serialize};

use super::args::Family;

/// Bump when the key or manifest format changes; old entries are then ignored.
const VERSION: &str = "v1";
/// Results kept per key (different header contents or pinned directories).
const MAX_ENTRIES: usize = 8;
/// How often hits refresh an entry's modification time (its LRU age).
const TOUCH_AFTER: Duration = Duration::from_secs(3600);
/// How often the size budget is enforced.
const TRIM_EVERY: Duration = Duration::from_secs(3600);
/// Temporary files older than this are leftovers from killed processes.
const STALE_TMP: Duration = Duration::from_secs(24 * 3600);

pub struct Cache {
    root: PathBuf,
}

/// One cached result of a compile.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    /// Every file the compile read, normalized, with its content hash.
    pub deps: Vec<(String, String)>,
    /// Directories the object names, so the entry only matches when they
    /// are the same: `(role, directory)`.
    pub pins: Vec<(String, String)>,
    /// The object's content hash.
    pub obj: String,
    pub stdout: String,
    pub stderr: String,
    /// The dependency file the caller asked for, normalized.
    pub depfile: Option<String>,
    /// Paths that didn't exist and would have shadowed a header (see
    /// `search`), normalized; the entry only matches while none exist.
    pub absent: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Manifest {
    entries: Vec<Entry>,
}

/// What a compiler said about itself, cached per binary.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Probe {
    /// Hash of the compiler's version output (`-v`, or `cl.exe`'s banner).
    pub output: String,
    /// clang's `InstalledDir`: on macOS, `/usr/bin/cc` is a stub that runs
    /// the selected Xcode's clang, so that binary is part of the identity.
    pub installed_dir: Option<String>,
    /// `cl.exe` version (`19.38` → `(19, 38)`).
    pub msvc_version: Option<(u32, u32)>,
}

/// A compiler's own include directories, in search order.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImplicitDirs {
    pub dirs: Vec<String>,
    /// macOS framework directories (`<dir>/<Name>.framework/Headers/...`).
    pub frameworks: Vec<String>,
    /// The macros the compiler defines itself (`-dM`).
    pub predefined: Vec<String>,
}

/// The `#include <...>` list of `-E -v` output (with no `-I`, `-isystem` or
/// `-idirafter` given, so all of it is the compiler's own).
pub fn parse_search_list(stderr: &str) -> Option<ImplicitDirs> {
    let mut lines = stderr.lines();
    lines.find(|l| l.starts_with("#include <...> search starts here:"))?;
    let mut dirs = ImplicitDirs::default();
    for line in lines {
        if line.starts_with("End of search list.") {
            return Some(dirs);
        }
        let line = line.trim();
        if let Some(fw) = line.strip_suffix(" (framework directory)") {
            dirs.frameworks.push(fw.to_string());
        } else if line.ends_with(" (headermap)") {
            return None;
        } else if !line.is_empty() {
            dirs.dirs.push(line.to_string());
        }
    }
    None
}

impl Cache {
    pub fn new(root: PathBuf) -> Cache {
        Cache { root }
    }

    fn dir(&self, kind: &str) -> PathBuf {
        self.root.join(VERSION).join(kind)
    }

    pub fn blob_path(&self, hash: &str) -> PathBuf {
        self.dir("o").join(&hash[..2]).join(hash)
    }

    fn manifest_path(&self, key: &str) -> PathBuf {
        self.dir("m").join(&key[..2]).join(key)
    }

    /// The cached results for `key`, most recently stored first.
    pub fn entries(&self, key: &str) -> Vec<Entry> {
        fs::read(self.manifest_path(key))
            .ok()
            .and_then(|b| serde_json::from_slice::<Manifest>(&b).ok())
            .map(|m| m.entries)
            .unwrap_or_default()
    }

    /// Records that `key`'s `entry` was used, for LRU eviction.
    pub fn touch(&self, key: &str, entry: &Entry) {
        touch_if_old(&self.manifest_path(key));
        touch_if_old(&self.blob_path(&entry.obj));
    }

    /// Adds `entry` to `key`'s manifest, replacing an entry with the same
    /// inputs and pins.
    pub fn add_entry(&self, key: &str, entry: Entry) -> io::Result<()> {
        let mut entries = self.entries(key);
        entries.retain(|e| !(e.deps == entry.deps && e.pins == entry.pins));
        entries.insert(0, entry);
        entries.truncate(MAX_ENTRIES);
        let json = serde_json::to_vec(&Manifest { entries }).map_err(io::Error::other)?;
        write_atomic(&self.manifest_path(key), &json)
    }

    /// Publishes the object at `obj` (whose content hash is `hash`) by cloning
    /// or copying it into the cache, unless it is already there.
    pub fn add_blob(&self, hash: &str, obj: &Path) -> io::Result<()> {
        let dest = self.blob_path(hash);
        if dest.exists() {
            return Ok(());
        }
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir)?;
        let tmp = tmp_name(dir);
        let mut m = crate::util::materialize::Materializer::new();
        let res = m
            .materialize(obj, &tmp, crate::util::materialize::FileKind::Mutable)
            .and_then(|_| fs::rename(&tmp, &dest));
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// The compiler's identity: its resolved path, size and modification
    /// time, plus what it says about its version (probed once per binary).
    pub fn compiler_identity(
        &self,
        real: &Path,
        family: Family,
        env: &[(String, String)],
    ) -> Option<(String, Probe)> {
        let canon = fs::canonicalize(real).ok()?;
        let md = fs::metadata(&canon).ok()?;
        let mtime = FileTime::from_last_modification_time(&md);
        let mut h = blake3::Hasher::new();
        h.update(canon.to_string_lossy().as_bytes());
        h.update(&md.len().to_le_bytes());
        h.update(&mtime.unix_seconds().to_le_bytes());
        h.update(&mtime.nanoseconds().to_le_bytes());
        h.update(format!("{family:?}").as_bytes());
        for (k, v) in env {
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\0");
        }
        let binary = h.finalize().to_hex().to_string();
        let path = self.dir("c").join(&binary);
        let probe = match fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Probe>(&b).ok())
        {
            Some(p) => p,
            None => {
                let p = probe(real, family)?;
                let _ = serde_json::to_vec(&p).map(|j| write_atomic(&path, &j));
                p
            }
        };
        let mut id = blake3::Hasher::new();
        id.update(binary.as_bytes());
        id.update(probe.output.as_bytes());
        if let Some(dir) = &probe.installed_dir {
            // The binary the stub runs, checked on every call since the stub
            // itself doesn't change when Xcode is updated.
            let name = canon.file_name()?;
            for candidate in [Path::new(dir).join(name), Path::new(dir).join("clang")] {
                if let Ok(md) = fs::metadata(&candidate) {
                    let t = FileTime::from_last_modification_time(&md);
                    id.update(candidate.to_string_lossy().as_bytes());
                    id.update(&md.len().to_le_bytes());
                    id.update(&t.unix_seconds().to_le_bytes());
                    id.update(&t.nanoseconds().to_le_bytes());
                    break;
                }
            }
        }
        Some((id.finalize().to_hex().to_string(), probe))
    }

    /// The directories a gcc-style compiler searches on its own (after `-I`
    /// and `-isystem`, before `-idirafter`) for `lang` with `args` (the
    /// options that can change them), from `<compiler> -x <lang> -E -v -`,
    /// cached per compiler, language, options and environment.
    pub fn implicit_dirs(
        &self,
        real: &Path,
        compiler_id: &str,
        lang: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<ImplicitDirs, String> {
        let mut h = blake3::Hasher::new();
        let mut field = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        field(b"implicit-dirs-v2");
        field(compiler_id.as_bytes());
        field(lang.as_bytes());
        for a in args {
            field(a.as_bytes());
        }
        if args.iter().any(|a| a.contains(['/', '\\'])) {
            // Relative paths in options are relative to the working directory.
            field(cwd.to_string_lossy().as_bytes());
        }
        for (k, v) in env {
            field(k.as_bytes());
            field(v.as_bytes());
        }
        let path = self
            .dir("c")
            .join(format!("dirs-{}", h.finalize().to_hex()));
        if let Some(dirs) = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<ImplicitDirs>(&b).ok())
        {
            return Ok(dirs);
        }
        let out = Command::new(real)
            .args(args)
            .args(["-x", lang, "-E", "-dM", "-v", "-"])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove(super::ENV_DIR)
            .output()
            .map_err(|e| format!("could not run the compiler: {e}"))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut dirs = out
            .status
            .success()
            .then(|| parse_search_list(&stderr))
            .flatten()
            .ok_or_else(|| {
                let last = stderr.lines().last().unwrap_or("");
                format!("could not list the compiler's include directories ({args:?}): {last}")
            })?;
        dirs.predefined = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.strip_prefix("#define "))
            .filter_map(|l| l.split([' ', '(']).next())
            .map(|n| n.to_string())
            .collect();
        let _ = serde_json::to_vec(&dirs).map(|j| write_atomic(&path, &j));
        Ok(dirs)
    }

    /// Deletes least recently used objects and manifests until the cache is
    /// under `max_bytes`, at most once per [`TRIM_EVERY`] across processes.
    pub fn maybe_trim(&self, max_bytes: u64) {
        let stamp = self.root.join("trim.stamp");
        let fresh = fs::metadata(&stamp)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map_or(false, |age| age < TRIM_EVERY);
        if fresh {
            return;
        }
        if fs::create_dir_all(&self.root).is_err() || fs::write(&stamp, b"").is_err() {
            return;
        }
        let mut files = Vec::new();
        for kind in ["o", "m"] {
            let Ok(shards) = fs::read_dir(self.dir(kind)) else {
                continue;
            };
            for shard in shards.flatten() {
                let Ok(entries) = fs::read_dir(shard.path()) else {
                    continue;
                };
                for e in entries.flatten() {
                    let Ok(md) = e.metadata() else { continue };
                    let modified = md.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    if e.file_name().to_string_lossy().starts_with(".tmp-") {
                        if modified.elapsed().map_or(false, |age| age > STALE_TMP) {
                            let _ = fs::remove_file(e.path());
                        }
                        continue;
                    }
                    files.push((modified, md.len(), e.path()));
                }
            }
        }
        trim_files(files, max_bytes);
    }
}

/// Deletes the oldest of `files` until their total size is at most 80% of
/// `max_bytes` (if it was over `max_bytes`).
fn trim_files(mut files: Vec<(SystemTime, u64, PathBuf)>, max_bytes: u64) -> u64 {
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max_bytes {
        return 0;
    }
    let goal = max_bytes / 10 * 8;
    files.sort_by_key(|f| f.0);
    let mut removed = 0;
    for (_, len, path) in files {
        if total <= goal {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total -= len;
            removed += 1;
        }
    }
    removed
}

/// Runs the compiler to ask what it is.
fn probe(real: &Path, family: Family) -> Option<Probe> {
    let mut cmd = Command::new(real);
    if family == Family::Gnu {
        cmd.arg("-v");
    }
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove(super::ENV_DIR)
        .output()
        .ok()?;
    let mut h = blake3::Hasher::new();
    h.update(&out.stdout);
    h.update(&out.stderr);
    let text =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    if family == Family::Gnu && !out.status.success() {
        return None;
    }
    let installed_dir = text
        .lines()
        .find_map(|l| l.strip_prefix("InstalledDir: "))
        .map(|d| d.trim().to_string());
    let msvc_version = (family == Family::Msvc)
        .then(|| parse_msvc_version(&text))
        .flatten();
    Some(Probe {
        output: h.finalize().to_hex().to_string(),
        installed_dir,
        msvc_version,
    })
}

/// `... Compiler Version 19.38.33133 for x64` → `(19, 38)`.
pub fn parse_msvc_version(banner: &str) -> Option<(u32, u32)> {
    banner.split_whitespace().find_map(|word| {
        let mut parts = word.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        parts.next()?.parse::<u32>().ok()?;
        (major >= 10).then_some((major, minor))
    })
}

fn touch_if_old(path: &Path) {
    let old = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(false, |age| age > TOUCH_AFTER);
    if old {
        let _ = filetime::set_file_mtime(path, FileTime::now());
    }
}

fn tmp_name(dir: &Path) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    dir.join(format!(
        ".tmp-{}-{}-{nanos}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Writes `data` to `path` so that readers never see a partial file.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent"))?;
    fs::create_dir_all(dir)?;
    let tmp = tmp_name(dir);
    let res = fs::write(&tmp, data).and_then(|_| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Parses a size like `5G`, `500M`, `1048576`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().find(|(_, c)| c.is_ascii_alphabetic()) {
        Some((i, _)) => {
            let unit = s[i..].trim().to_ascii_uppercase();
            let mult: u64 = match unit.trim_end_matches("IB").trim_end_matches('B') {
                "" => 1,
                "K" => 1 << 10,
                "M" => 1 << 20,
                "G" => 1 << 30,
                "T" => 1 << 40,
                _ => return None,
            };
            (&s[..i], mult)
        }
        None => (s, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_list() {
        let gcc = "Using built-in specs.\n#include \"...\" search starts here:\n\
                   #include <...> search starts here:\n /usr/lib/gcc/x/16/include\n /usr/include\n\
                   End of search list.\n";
        assert_eq!(
            parse_search_list(gcc).unwrap(),
            ImplicitDirs {
                dirs: vec!["/usr/lib/gcc/x/16/include".into(), "/usr/include".into()],
                frameworks: vec![],
                predefined: vec![],
            }
        );
        let clang = "#include <...> search starts here:\n /sdk/usr/include\n\
                     /sdk/System/Library/Frameworks (framework directory)\nEnd of search list.\n";
        let dirs = parse_search_list(clang).unwrap();
        assert_eq!(dirs.frameworks, ["/sdk/System/Library/Frameworks"]);
        assert_eq!(parse_search_list("no list"), None);
        assert_eq!(
            parse_search_list("#include <...> search starts here:\n /a\n"),
            None
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("5G"), Some(5 << 30));
        assert_eq!(parse_size("500 MiB"), Some(500 << 20));
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("2kb"), Some(2048));
        assert_eq!(parse_size("lots"), None);
    }

    #[test]
    fn msvc_banner() {
        let banner = "Microsoft (R) C/C++ Optimizing Compiler Version 19.38.33133 for x64\n\
                      Copyright (C) Microsoft Corporation.  All rights reserved.";
        assert_eq!(parse_msvc_version(banner), Some((19, 38)));
        assert_eq!(parse_msvc_version("no version here 1.2"), None);
    }

    #[test]
    fn manifest_round_trip_and_trim() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().to_path_buf());
        let key = "ab".repeat(32);
        let entry = |obj: &str| Entry {
            deps: vec![("x.c".into(), "h".into())],
            pins: vec![],
            obj: obj.into(),
            stdout: String::new(),
            stderr: "warning".into(),
            depfile: None,
            absent: vec![],
        };
        assert!(cache.entries(&key).is_empty());
        cache.add_entry(&key, entry("1")).unwrap();
        cache.add_entry(&key, entry("2")).unwrap();
        // Same inputs and pins replace the older entry.
        assert_eq!(cache.entries(&key), vec![entry("2")]);

        let src = dir.path().join("obj.o");
        fs::write(&src, b"object").unwrap();
        let hash = blake3::hash(b"object").to_hex().to_string();
        cache.add_blob(&hash, &src).unwrap();
        cache.add_blob(&hash, &src).unwrap();
        assert_eq!(fs::read(cache.blob_path(&hash)).unwrap(), b"object");

        let now = SystemTime::now();
        let files: Vec<_> = (0..10u64)
            .map(|i| {
                let p = dir.path().join(format!("f{i}"));
                fs::write(&p, vec![0u8; 100]).unwrap();
                (now - Duration::from_secs(100 - i), 100, p)
            })
            .collect();
        assert_eq!(trim_files(files.clone(), 2000), 0);
        assert_eq!(trim_files(files, 500), 6);
        assert!(!dir.path().join("f0").exists());
        assert!(dir.path().join("f9").exists());
    }
}
