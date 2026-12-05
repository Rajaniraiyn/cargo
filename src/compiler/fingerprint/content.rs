//! Content-based freshness on stable rustc (fork deviation `content-freshness`).
//!
//! Upstream's `-Zchecksum-freshness` asks rustc for the checksum of every
//! source file it read, which needs `-Z` flags and so a nightly compiler.
//! Here Cargo hashes the inputs listed in rustc's dep-info itself, right after
//! rustc exits. That is only sound if no input changed between rustc reading it
//! and Cargo hashing it, so a file that changed (by ctime on Unix, which tools
//! can't set) at or after the unit's invocation timestamp is recorded *without*
//! a checksum, which makes the unit stale on the next build (the "racy git"
//! rule).
//!
//! Hashing every input on every build would make no-op builds slower, so
//! checksums are kept in a [`StatCache`] keyed by `(size, mtime, ctime, inode,
//! device)`, like git's index, ccache and Zig's cache manifests. A cache entry
//! is only trusted if the file last changed at least [`RACY_WINDOW_SECS`]
//! before the moment it was read, so a change made within the same timestamp
//! granule as the read is never hidden by the cache.
//!
//! Content freshness alone doesn't help an undo: the unit's outputs were
//! overwritten by the build of the edit. So each eligible unit also keeps its
//! previous generation (`out/` and `fingerprint/`, moved aside by rename, which
//! writes no file data) and switches back to it when its recorded inputs match
//! again ([`UnitGenerations`]). Which generation of each dependency a unit was
//! built against is tracked by a nonce written to every invocation timestamp
//! ([`set_invocation_time`], [`read_generation`]).

use cargo_util::collections::HashMap;
use std::fs;
use std::fs::File;
use std::hash::Hash;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use cargo_util::paths;
use filetime::FileTime;
use tracing::debug;

use super::dep_info::{Checksum, ChecksumAlgo};
use crate::util::errors::CargoResult;

/// The checksum algorithm Cargo uses when it hashes inputs itself.
pub const ALGO: ChecksumAlgo = ChecksumAlgo::Blake3;

/// How much older than the moment of reading a file's timestamps must be for
/// its checksum to be cached. Covers 2-second FAT timestamps and 1-second
/// HFS+/ext3 ones, and the coarse clock some kernels stamp files with.
pub const RACY_WINDOW_SECS: i64 = 2;

/// Recorded "file length" meaning the entry is a directory whose checksum
/// covers every file below it (for build-script `rerun-if-changed`).
pub const DIR_LEN: u64 = u64::MAX;

/// File name of the input checksums of a build script run, next to `output`.
pub const BUILD_SCRIPT_INPUTS: &str = "fork-input-checksums";

/// The parts of a file's metadata that change whenever its content does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    size: u64,
    mtime: (i64, u32),
    ctime: (i64, u32),
    ino: u64,
    dev: u64,
}

impl FileStat {
    pub fn new(meta: &fs::Metadata) -> FileStat {
        let mtime = FileTime::from_last_modification_time(meta);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            FileStat {
                size: meta.len(),
                mtime: (mtime.unix_seconds(), mtime.nanoseconds()),
                ctime: (meta.ctime(), meta.ctime_nsec() as u32),
                ino: meta.ino(),
                dev: meta.dev(),
            }
        }
        #[cfg(not(unix))]
        {
            // No change time or stable file id in std here. Size and mtime are
            // what stock Cargo trusts too.
            FileStat {
                size: meta.len(),
                mtime: (mtime.unix_seconds(), mtime.nanoseconds()),
                ctime: (mtime.unix_seconds(), mtime.nanoseconds()),
                ino: 0,
                dev: 0,
            }
        }
    }

    /// When the file last changed: its ctime on Unix, which every write sets
    /// to the current time and which, unlike mtime, can't be set by tools
    /// (`touch -d`, `tar`, `git` restoring mtimes). Elsewhere, its mtime.
    ///
    /// A file with an mtime in the future is therefore not "racy" forever.
    pub fn changed(&self) -> FileTime {
        FileTime::from_unix_time(self.ctime.0, self.ctime.1)
    }

    /// Whether the file could still change without its stat changing, as seen
    /// from `now`.
    fn racy_at(&self, now: FileTime) -> bool {
        let changed = self.changed();
        changed.unix_seconds() + RACY_WINDOW_SECS > now.unix_seconds()
            || (changed.unix_seconds() + RACY_WINDOW_SECS == now.unix_seconds()
                && changed.nanoseconds() > now.nanoseconds())
    }
}

#[derive(Clone, Copy)]
struct Entry {
    stat: FileStat,
    checksum: Checksum,
}

#[derive(Default)]
struct Inner {
    loaded: bool,
    entries: HashMap<PathBuf, Entry>,
    /// Records in the file, including superseded ones.
    on_disk: usize,
    /// Whether the file needs rewriting (missing, corrupt or bloated).
    rewrite: bool,
    pending: Vec<PathBuf>,
}

/// Persistent `path → (stat, checksum)` cache, so unchanged files aren't read.
///
/// Stored as an append-only log in the build directory. Each process appends
/// what it learned; the file is rewritten when it is mostly superseded records.
/// Concurrent cargo processes can only lose entries, never corrupt them: each
/// record carries its own check value, and every entry is re-validated against
/// the file's current stat before use.
pub struct StatCache {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// Stats seen by this process before the units that read those files
    /// started (see [`StatCache::observe`]). Not persisted.
    observed: Mutex<HashMap<PathBuf, FileStat>>,
}

const HEADER: &[u8] = b"cargo-fork-stat-cache 1\n";

impl StatCache {
    pub fn new(path: PathBuf) -> StatCache {
        StatCache {
            path,
            inner: Mutex::new(Inner::default()),
            observed: Mutex::new(HashMap::default()),
        }
    }

    /// Remembers the current stat of `path` (and of everything below it, for
    /// a directory). Call before the unit that reads it starts.
    ///
    /// Off Unix a file's "changed" time is its mtime, so a file whose mtime
    /// was set into the future (`touch -d`, archives, clock skew) looks as if
    /// it changed during every build and would never be recorded. If such a
    /// file's stat is still the one seen before the unit started, it wasn't
    /// written since: any write sets the mtime to the present.
    pub fn observe(&self, path: &Path) {
        let Ok(meta) = fs::metadata(path) else {
            return;
        };
        let mut observed = self.observed.lock().unwrap();
        if meta.is_dir() {
            for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
                if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                    observed.insert(entry.path().to_path_buf(), FileStat::new(&meta));
                }
            }
        } else {
            observed.insert(path.to_path_buf(), FileStat::new(&meta));
        }
    }

    /// Whether `path` changed at or after `started` as far as its stat can
    /// tell; see [`StatCache::observe`] for the one exception.
    fn changed_since(&self, path: &Path, stat: &FileStat, started: FileTime) -> bool {
        if stat.changed() < started {
            return false;
        }
        let in_future = stat.changed() > FileTime::now();
        !(in_future && self.observed.lock().unwrap().get(path) == Some(stat))
    }

    fn with_inner<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        if !inner.loaded {
            inner.loaded = true;
            self.load(&mut inner);
        }
        f(&mut inner)
    }

    fn load(&self, inner: &mut Inner) {
        let Ok(data) = fs::read(&self.path) else {
            inner.rewrite = true;
            return;
        };
        let Some(mut rest) = data.strip_prefix(HEADER) else {
            inner.rewrite = true;
            return;
        };
        while !rest.is_empty() {
            match decode_record(&mut rest) {
                Some((path, entry)) => {
                    inner.entries.insert(path, entry);
                    inner.on_disk += 1;
                }
                None => {
                    inner.rewrite = true;
                    break;
                }
            }
        }
        debug!(
            "loaded {} stat cache entries from {}",
            inner.entries.len(),
            self.path.display()
        );
    }

    fn lookup(&self, path: &Path, stat: &FileStat, algo: ChecksumAlgo) -> Option<Checksum> {
        self.with_inner(|inner| {
            inner
                .entries
                .get(path)
                .filter(|e| e.stat == *stat && e.checksum.algo() == algo)
                .map(|e| e.checksum)
        })
    }

    fn insert(&self, path: &Path, stat: FileStat, checksum: Checksum) {
        self.with_inner(|inner| {
            inner
                .entries
                .insert(path.to_path_buf(), Entry { stat, checksum });
            inner.pending.push(path.to_path_buf());
        })
    }

    /// The checksum of `path`, whose metadata is `meta`, reading the file only
    /// if the cache has no trusted entry for its current stat.
    pub fn checksum(
        &self,
        path: &Path,
        meta: &fs::Metadata,
        algo: ChecksumAlgo,
    ) -> io::Result<Checksum> {
        let stat = FileStat::new(meta);
        if let Some(checksum) = self.lookup(path, &stat, algo) {
            return Ok(checksum);
        }
        let now = FileTime::from_system_time(SystemTime::now());
        let checksum = Checksum::compute(algo, File::open(path)?)?;
        let unchanged = fs::metadata(path).is_ok_and(|m| FileStat::new(&m) == stat);
        if unchanged && !stat.racy_at(now) {
            self.insert(path, stat, checksum);
        }
        Ok(checksum)
    }

    /// Writes what this process learned. Errors are ignored: the cache is
    /// only an optimization.
    pub fn save(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut inner.pending);
        let bloated = inner.on_disk > 2 * inner.entries.len() + 1024;
        let result = if inner.rewrite || bloated {
            let mut buf = HEADER.to_vec();
            for (path, entry) in &inner.entries {
                encode_record(&mut buf, path, entry);
            }
            inner.on_disk = inner.entries.len();
            inner.rewrite = false;
            paths::write_atomic(&self.path, &buf).map_err(|e| io::Error::other(e.to_string()))
        } else {
            let mut buf = Vec::new();
            for path in &pending {
                if let Some(entry) = inner.entries.get(path) {
                    encode_record(&mut buf, path, entry);
                    inner.on_disk += 1;
                }
            }
            // A single `write` with `O_APPEND`, so concurrent appenders don't
            // interleave records.
            fs::OpenOptions::new()
                .append(true)
                .open(&self.path)
                .and_then(|mut f| f.write_all(&buf))
        };
        if let Err(e) = result {
            debug!("failed to save stat cache {}: {e}", self.path.display());
        }
    }
}

fn encode_record(buf: &mut Vec<u8>, path: &Path, entry: &Entry) {
    let Ok(path) = paths::path2bytes(path) else {
        return;
    };
    let mut payload = Vec::with_capacity(path.len() + 96);
    payload.extend((path.len() as u32).to_le_bytes());
    payload.extend(path);
    let s = &entry.stat;
    payload.extend(s.size.to_le_bytes());
    payload.extend(s.mtime.0.to_le_bytes());
    payload.extend(s.mtime.1.to_le_bytes());
    payload.extend(s.ctime.0.to_le_bytes());
    payload.extend(s.ctime.1.to_le_bytes());
    payload.extend(s.ino.to_le_bytes());
    payload.extend(s.dev.to_le_bytes());
    payload.push(match entry.checksum.algo() {
        ChecksumAlgo::Sha256 => 0,
        ChecksumAlgo::Blake3 => 1,
    });
    payload.extend(entry.checksum.value());
    buf.extend((payload.len() as u32).to_le_bytes());
    buf.extend(&payload);
    buf.extend(check_value(&payload).to_le_bytes());
}

fn check_value(payload: &[u8]) -> u64 {
    let hash = blake3::hash(payload);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap())
}

fn decode_record(bytes: &mut &[u8]) -> Option<(PathBuf, Entry)> {
    fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (head, tail) = (bytes.get(..n)?, bytes.get(n..)?);
        *bytes = tail;
        Some(head)
    }
    fn u32_(b: &mut &[u8]) -> Option<u32> {
        Some(u32::from_le_bytes(take(b, 4)?.try_into().ok()?))
    }
    fn u64_(b: &mut &[u8]) -> Option<u64> {
        Some(u64::from_le_bytes(take(b, 8)?.try_into().ok()?))
    }
    fn i64_(b: &mut &[u8]) -> Option<i64> {
        Some(i64::from_le_bytes(take(b, 8)?.try_into().ok()?))
    }

    let len = u32_(bytes)? as usize;
    let payload = take(bytes, len)?;
    let check = u64_(bytes)?;
    if check != check_value(payload) {
        return None;
    }
    let p = &mut &payload[..];
    let path_len = u32_(p)? as usize;
    let path = paths::bytes2path(take(p, path_len)?).ok()?;
    let stat = FileStat {
        size: u64_(p)?,
        mtime: (i64_(p)?, u32_(p)?),
        ctime: (i64_(p)?, u32_(p)?),
        ino: u64_(p)?,
        dev: u64_(p)?,
    };
    let algo = match take(p, 1)?[0] {
        0 => ChecksumAlgo::Sha256,
        1 => ChecksumAlgo::Blake3,
        _ => return None,
    };
    let value: [u8; 32] = take(p, 32)?.try_into().ok()?;
    Some((
        path,
        Entry {
            stat,
            checksum: Checksum::new(algo, value),
        },
    ))
}

/// The length and checksum to record for an input of a unit whose invocation
/// started at `started`, or `None` if it can't be recorded soundly.
///
/// `None` (no checksum) makes the unit stale on the next build. That's what
/// happens when the file changed at or after `started` (see
/// [`FileStat::changed`]), because then the content Cargo hashes now may not
/// be what the compiler or build script read.
pub fn record(path: &Path, cache: &StatCache, started: FileTime) -> Option<(u64, Checksum)> {
    let meta = fs::metadata(path).ok()?;
    if meta.is_dir() {
        let checksum = match dir_checksum(path, cache, Some(started)) {
            Ok(checksum) => checksum?,
            Err(e) => {
                debug!("not recording checksum of {path:?}: {e}");
                return None;
            }
        };
        return Some((DIR_LEN, checksum));
    }
    let stat = FileStat::new(&meta);
    if cache.changed_since(path, &stat, started) {
        debug!("not recording checksum of {path:?}: modified during the build");
        return None;
    }
    let checksum = cache.checksum(path, &meta, ALGO).ok()?;
    let after = fs::metadata(path).ok()?;
    (FileStat::new(&after) == stat).then_some((meta.len(), checksum))
}

/// A checksum over every entry below the directory `dir`: relative paths, file
/// contents and symlink targets.
///
/// With `started`, returns `Ok(None)` if anything in it was modified at or
/// after that time (see [`record`]).
pub fn dir_checksum(
    dir: &Path,
    cache: &StatCache,
    started: Option<FileTime>,
) -> io::Result<Option<Checksum>> {
    let mut hasher = blake3::Hasher::new();
    for entry in walkdir::WalkDir::new(dir).sort_by_file_name() {
        let entry = entry.map_err(io::Error::other)?;
        let meta = fs::symlink_metadata(entry.path())?;
        if let Some(started) = started
            && cache.changed_since(entry.path(), &FileStat::new(&meta), started)
        {
            debug!(
                "not recording checksum of {dir:?}: {:?} modified during the build",
                entry.path()
            );
            return Ok(None);
        }
        let rel = entry.path().strip_prefix(dir).unwrap_or(entry.path());
        let rel = paths::path2bytes(rel).map_err(|e| io::Error::other(e.to_string()))?;
        hasher.update(&(rel.len() as u64).to_le_bytes());
        hasher.update(rel);
        let ty = entry.file_type();
        if ty.is_file() {
            hasher.update(b"f");
            hasher.update(cache.checksum(entry.path(), &meta, ALGO)?.value());
        } else if ty.is_symlink() {
            hasher.update(b"l");
            let target = fs::read_link(entry.path())?;
            let target = paths::path2bytes(&target).map_err(|e| io::Error::other(e.to_string()))?;
            hasher.update(&(target.len() as u64).to_le_bytes());
            hasher.update(target);
        } else {
            hasher.update(b"d");
        }
    }
    Ok(Some(Checksum::new(ALGO, *hasher.finalize().as_bytes())))
}

/// A content fingerprint of a whole path package, replacing stock Cargo's
/// "newest mtime in the package" for build scripts without `rerun-if-*` and
/// for rustdoc.
pub fn package_checksum(
    root: &Path,
    files: impl IntoIterator<Item = PathBuf>,
    cache: &StatCache,
) -> String {
    let mut files: Vec<PathBuf> = files.into_iter().collect();
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for file in &files {
        let rel = file.strip_prefix(root).unwrap_or(file);
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        // An unreadable file (broken symlink, race with `rm`) hashes as
        // missing, the way stock Cargo treats its mtime as zero.
        match fs::metadata(file).and_then(|m| cache.checksum(file, &m, ALGO)) {
            Ok(c) => hasher.update(c.value()),
            Err(_) => hasher.update(b"missing"),
        };
    }
    format!("content {}", &hasher.finalize().to_hex()[..32])
}

static GENERATION_COUNTER: AtomicUsize = AtomicUsize::new(0);

const TIMESTAMP_CONTENTS: &str = "This file has an mtime of when this was started.";

/// Writes a unit's invocation timestamp file. With `generation`, the file also
/// gets a nonce identifying this build of the unit (see [`read_generation`]).
pub fn set_invocation_time(timestamp: &Path, generation: bool) -> CargoResult<FileTime> {
    if !generation {
        return paths::set_invocation_time(timestamp);
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let nonce = crate::util::hash_u64((
        nanos,
        std::process::id(),
        timestamp,
        GENERATION_COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    paths::write(
        timestamp,
        format!("{TIMESTAMP_CONTENTS}\ngeneration {nonce:016x}\n"),
    )?;
    Ok(paths::mtime(timestamp)?)
}

/// Identifies which build of a unit its outputs come from: the nonce written
/// by [`set_invocation_time`], else the timestamp's mtime, else 0 if the unit
/// has never been built (or has no outputs).
pub fn read_generation(timestamp: &Path) -> u64 {
    let Ok(contents) = fs::read_to_string(timestamp) else {
        return 0;
    };
    if let Some(nonce) = contents
        .lines()
        .find_map(|l| l.strip_prefix("generation "))
        .and_then(|n| u64::from_str_radix(n, 16).ok())
    {
        return nonce;
    }
    match paths::mtime(timestamp) {
        Ok(t) => crate::util::hash_u64((t.unix_seconds(), t.nanoseconds())),
        Err(_) => 0,
    }
}

/// A digest of a list of values, for fingerprint fields.
pub fn digest<T: Hash>(value: T) -> u64 {
    crate::util::hash_u64(value)
}

/// A unit's current and previous generation of outputs.
///
/// The unit directory (`build/<pkg>/<hash>/`) holds `out/` and `fingerprint/`,
/// which belong to that unit alone (the rustc job deletes `out/` before every
/// build). Before a rebuild both move to `fork-prev/`; if a later build finds
/// the inputs recorded there match again, the two generations swap places.
/// Renames move no file data, so this costs no SSD writes, only disk space for
/// one extra generation of the unit.
pub struct UnitGenerations {
    unit_dir: PathBuf,
    out: PathBuf,
    fingerprint: PathBuf,
}

const PREV: &str = "fork-prev";
const SWAP: &str = "fork-swap";

impl UnitGenerations {
    pub fn new(out: PathBuf, fingerprint: PathBuf) -> Option<UnitGenerations> {
        let unit_dir = fingerprint.parent()?.to_path_buf();
        // Only the layout where both live directly in the unit directory.
        if out.parent() != Some(unit_dir.as_path()) {
            return None;
        }
        Some(UnitGenerations {
            unit_dir,
            out,
            fingerprint,
        })
    }

    fn prev(&self) -> PathBuf {
        self.unit_dir.join(PREV)
    }

    pub fn prev_out(&self) -> PathBuf {
        self.prev().join("out")
    }

    pub fn prev_fingerprint(&self) -> PathBuf {
        self.prev().join("fingerprint")
    }

    /// `path` inside the current generation, moved to the previous one.
    pub fn in_prev(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(rel) = path.strip_prefix(&self.out) {
            Some(self.prev_out().join(rel))
        } else if let Ok(rel) = path.strip_prefix(&self.fingerprint) {
            Some(self.prev_fingerprint().join(rel))
        } else {
            None
        }
    }

    pub fn has_prev(&self) -> bool {
        self.prev_fingerprint().is_dir()
    }

    /// Moves the current generation aside, replacing the previous one.
    ///
    /// The fingerprint moves first: if Cargo dies halfway, the unit has no
    /// fingerprint and is rebuilt.
    pub fn stash_current(&self) -> io::Result<()> {
        let prev = self.prev();
        if prev.exists() {
            fs::remove_dir_all(&prev)?;
        }
        fs::create_dir_all(&prev)?;
        let result = (|| {
            fs::rename(&self.fingerprint, self.prev_fingerprint())?;
            if self.out.exists() {
                fs::rename(&self.out, self.prev_out())?;
            }
            Ok(())
        })();
        fs::create_dir_all(&self.fingerprint)?;
        result
    }

    /// Swaps the previous and current generations.
    ///
    /// The current fingerprint is moved away first and the previous one moved
    /// in last, so a unit is never left with one generation's fingerprint and
    /// another's outputs.
    pub fn swap(&self) -> io::Result<()> {
        let swap = self.unit_dir.join(SWAP);
        if swap.exists() {
            fs::remove_dir_all(&swap)?;
        }
        fs::create_dir_all(&swap)?;
        let result = (|| {
            if self.fingerprint.exists() {
                fs::rename(&self.fingerprint, swap.join("fingerprint"))?;
            }
            if self.out.exists() {
                fs::rename(&self.out, swap.join("out"))?;
            }
            fs::rename(self.prev_out(), &self.out)?;
            fs::rename(self.prev_fingerprint(), &self.fingerprint)?;
            fs::remove_dir_all(self.prev())?;
            fs::rename(&swap, self.prev())
        })();
        if result.is_err() {
            let _ = fs::create_dir_all(&self.fingerprint);
        }
        result
    }
}
