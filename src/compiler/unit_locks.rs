//! Per-unit build locks: the fork's `locking` deviation.
//!
//! Stock Cargo locks the whole build directory, so `cargo build`, `cargo
//! check`, `cargo clippy`, `cargo test` and rust-analyzer run one after another
//! even when they share almost nothing. Here every command holds the build
//! directory lock *shared*, and units are locked one at a time. Commands run
//! in parallel, and when two of them need the same unit, one builds it and the
//! other waits and reuses it ("single-flight").
//!
//! Upstream's `-Zfine-grain-locking` ([`super::locking`]) deadlocks
//! (rust-lang/cargo#17508): a unit's job blocks on an exclusive lock while the
//! process holds shared locks on other units, and two processes can each hold
//! what the other is waiting for. This module is built so that cannot happen.
//!
//! # Locks
//!
//! Each unit has a lock file, `<build-dir>/<profile>/build/<pkg>/<hash>/.lock`
//! (the same file upstream uses). A *shared* lock means "I am using this unit's
//! outputs; don't rewrite them". An *exclusive* lock means "I am writing them".
//! The lock file's contents are a *stamp*, a random nonce rewritten after
//! every successful build, so a process can tell whether a unit has been
//! rebuilt since it last looked.
//!
//! # Protocol
//!
//! 1. **Session.** Take `.cargo-build-lock` shared (`cargo clean` and stock
//!    Cargo take it exclusively, so they still exclude us). Commands that
//!    uplift artifacts take `.cargo-artifact-lock` shared; `cargo doc` takes
//!    it exclusively. Session locks are taken before any unit lock, in a fixed
//!    order, while holding nothing else.
//! 2. **Snapshot.** Take a shared lock on every unit of the graph *before*
//!    reading anything about them (previous build script output,
//!    fingerprints). Freshness is therefore decided on a consistent snapshot,
//!    and fresh units stay locked shared until the command ends, so nothing
//!    can rewrite a unit this command depends on. If some units are being
//!    built by another process right now, let go of everything, wait for one
//!    of them, and try again, so that a late command doesn't stop the others
//!    from building the units it holds while it waits. After a few rounds,
//!    wait while holding.
//! 3. **Dirty units** remember their stamp and release their shared lock as
//!    soon as they are found dirty (holding it would stop anyone, including
//!    us, from rebuilding the unit). Planning never writes to a unit: stock
//!    Cargo truncates a dirty unit's fingerprint while planning, which here
//!    the job does once it holds the unit exclusively; otherwise a command
//!    that found the unit fresh would see it change under its shared lock.
//! 4. **Job time** (all of the unit's dependencies are done), for a dirty unit:
//!    - *try* to lock it exclusively. On success, if the stamp changed and the
//!      fingerprint on disk is the one we would write, someone else built it
//!      after we planned: reuse it. Otherwise build it, write a new stamp, and
//!      downgrade to shared.
//!    - if the try fails, *block on a shared lock*. That only waits for a
//!      process that is building the unit right now. Then reuse the unit if it
//!      was built with our fingerprint.
//!    - if it still can't be reused, other processes are *using* an older or
//!      differently configured version of it. Release the lock and poll the
//!      exclusive try with backoff until they finish ("upgrade wait").
//!
//! # Why this cannot deadlock
//!
//! A deadlock needs a cycle of jobs, each waiting for something the next one
//! holds. List every way a job can wait:
//!
//! - **(a) For a session lock.** Only before it holds any unit lock, and
//!   session locks are always taken in the same order. A session lock is
//!   released when its holder finishes, and every holder of one is itself
//!   only waiting in (b)–(d), so these waits can't be part of a cycle.
//! - **(b) Blocking on a shared unit lock** (snapshot, or job time). With no
//!   one blocking on exclusive locks, a shared request is only refused while
//!   some job holds the lock *exclusively*. A job holds an exclusive lock only
//!   between a successful *try* and the downgrade, and in that window it does
//!   nothing but run rustc or a build script, write the stamp and downgrade:
//!   it never waits for a lock. So every (b) wait is on a job that is not
//!   waiting, and ends.
//! - **(c) Upgrade waits**: polling for an exclusive lock that other processes
//!   hold shared. Exclusive locks are only ever *tried*, never blocked on, so
//!   they never delay anyone else's shared request (no writer-preference
//!   queueing, which differs between Linux, macOS and Windows). But a cycle of
//!   (c) waits is possible: A uses unit X and polls for Y while B uses Y and
//!   polls for X. That needs both to have seen different versions of the
//!   world, e.g. a file edited while both were running, or two commands whose
//!   environments differ in a way the unit hash doesn't capture. Upstream's
//!   design deadlocks here; huacnlee's `lock_or_reuse` retries forever.
//!   So every process in an upgrade wait registers in
//!   `<build-dir>/<profile>/.cargo-lock-waiters/`, named by its start time
//!   and pid, and holds a lock on its entry so that dead entries are
//!   recognised. Only the **oldest live waiter waits indefinitely**. Any other
//!   gives up after a grace period: its compilation stops starting jobs,
//!   lets the running ones finish, and returns [`Restart`], which releases
//!   all its unit and session locks (see 5).
//! - **(d) Jobs of the same process** wait for each other only along the unit
//!   graph, which is acyclic.
//!
//! So at any moment every process except possibly the oldest upgrade waiter
//! is making progress or will stop within the grace period, and the oldest
//! waiter waits only for processes that make progress and eventually exit.
//! No cycle can persist.
//!
//! 5. **Restart.** A process that gave up compiles again from scratch the
//!    stock way: `.cargo-build-lock` exclusive, no unit locks. That waits
//!    (holding nothing, so it is an (a) wait) until every per-unit process
//!    using the build directory has finished, then plans against what they
//!    left, reusing what is fresh and rebuilding the rest; nothing can
//!    interfere with it any more. So the younger process of a crossed pair
//!    still succeeds, exactly as stock Cargo would have run it after the
//!    other one. It restarts at most once, and the wait before the restart is
//!    bounded by the grace period. (Processes that start later take the
//!    build directory shared and may overtake the waiting restart, as they
//!    can with a stock `cargo` waiting for the lock; they don't wait for it,
//!    so this can delay the restart but never deadlock it.)
//!
//! # Platforms
//!
//! - Linux and macOS use `flock`. Converting exclusive to shared is not atomic
//!   there: another process can take the exclusive lock in between. That
//!   process re-checks the stamp, so it reuses the unit; and our own shared
//!   request then just waits, which is a (b) wait.
//! - Windows `LockFileEx` doesn't convert: locking shared while holding
//!   exclusive stacks a second lock. [`downgrade`] stacks the shared lock and
//!   then unlocks once, which drops the exclusive one, so the downgrade is
//!   atomic.
//! - On NFS, and on any filesystem where a second handle can take an exclusive
//!   lock while we hold a shared one ([`why_locks_dont_conflict`]), locks protect
//!   nothing. Cargo then falls back to stock behaviour (one exclusive
//!   build-directory lock, itself a no-op on NFS, exactly as in stock Cargo).

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail};
use cargo_util::collections::HashMap;

use super::Unit;
use super::job_queue::{JobState, Work};
use crate::util::flock;
use crate::util::{CargoResult, GlobalContext};

/// How long a process that is not the oldest upgrade waiter keeps waiting.
const DEFAULT_GRACE: Duration = Duration::from_secs(10);
/// How many times the snapshot lets go of everything to wait for a unit
/// that is being built, before it waits while holding the others.
const SNAPSHOT_ROUNDS: usize = 8;
/// How long an upgrade wait lasts before it is reported and registered.
const ANNOUNCE_AFTER: Duration = Duration::from_millis(250);
/// The longest sleep between two tries in an upgrade wait.
const MAX_BACKOFF: Duration = Duration::from_millis(500);
/// The directory in `<build-dir>/<profile>` where upgrade waiters register.
const WAITERS_DIR: &str = ".cargo-lock-waiters";

/// Whether `unit` is locked shared for the snapshot. Doc tests have no
/// outputs.
pub fn is_snapshotted(unit: &Unit) -> bool {
    !unit.mode.is_doc_test()
}

/// Whether a dirty `unit` is built under the single-flight protocol.
///
/// Doc units write into the artifact directory, which `cargo doc` locks
/// exclusively, and the doc units of one package share a unit directory
/// (and so a lock file), so they are only held shared for the whole command.
pub fn is_single_flight(unit: &Unit) -> bool {
    !unit.mode.is_doc() && !unit.mode.is_doc_test()
}

/// The per-unit locks of one cargo invocation.
pub struct UnitLocks {
    /// Orders processes for the upgrade-wait rule: zero-padded start time and
    /// pid, so string order is age order.
    ticket: String,
    waiters_dir: PathBuf,
    grace: Duration,
    units: Mutex<HashMap<PathBuf, Arc<UnitLock>>>,
    waiting: Mutex<Waiting>,
    /// Set once a job stopped an upgrade wait; see [`Restart`].
    gave_up: AtomicBool,
}

/// The error a job returns when it stops an upgrade wait to break a possible
/// cycle. It is not a build failure: the job queue doesn't report it, and
/// `ops::compile_ws` restarts the compilation with the whole build directory
/// locked (see the module docs).
#[derive(Debug)]
pub struct Restart {
    reason: String,
}

impl std::fmt::Display for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Restart {}

impl Restart {
    pub fn new(reason: String) -> Restart {
        Restart { reason }
    }

    /// Whether `err` is, or was caused by, a [`Restart`].
    pub fn is(err: &anyhow::Error) -> bool {
        err.chain().any(|e| e.is::<Restart>())
    }
}

/// This process's registration as an upgrade waiter.
#[derive(Default)]
struct Waiting {
    jobs: usize,
    entry: Option<(PathBuf, File)>,
}

struct UnitLock {
    name: String,
    path: PathBuf,
    file: File,
    held: Mutex<Held>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Held {
    None,
    Shared,
    Exclusive,
}

/// What a dirty unit's job should do once it has the lock it needs.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// We hold the unit exclusively: build it.
    Build,
    /// Another process built it the way we would have: use it as if fresh.
    Reuse,
}

impl UnitLocks {
    /// `profile_dir` is the host `<build-dir>/<profile>` directory.
    pub fn new(profile_dir: &Path, gctx: &GlobalContext) -> UnitLocks {
        // For tests: how long a younger upgrade waiter waits.
        let grace = gctx
            .get_env("__CARGO_FORK_LOCK_GRACE_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_GRACE);
        UnitLocks::with_grace(profile_dir, grace)
    }

    fn with_grace(profile_dir: &Path, grace: Duration) -> UnitLocks {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        UnitLocks {
            ticket: format!("{now:030}-{:010}", std::process::id()),
            waiters_dir: profile_dir.join(WAITERS_DIR),
            grace,
            units: Mutex::new(HashMap::default()),
            waiting: Mutex::new(Waiting::default()),
            gave_up: AtomicBool::new(false),
        }
    }

    /// Step 2: takes a shared lock on every unit, blocking only while a unit
    /// is being built by another process. Must be called before any
    /// fingerprint is computed.
    pub fn lock_all_shared(
        &self,
        gctx: &GlobalContext,
        units: impl IntoIterator<Item = (PathBuf, String)>,
    ) -> CargoResult<()> {
        let mut map = self.units.lock().unwrap();
        let mut ours = Vec::new();
        for (path, name) in units {
            if map.contains_key(&path) {
                continue;
            }
            let file = open_lock_file(&path)?;
            let lock = Arc::new(UnitLock {
                name,
                path: path.clone(),
                file,
                held: Mutex::new(Held::None),
            });
            map.insert(path, Arc::clone(&lock));
            ours.push(lock);
        }
        drop(map);

        // Units that another process is building right now can't be locked
        // until it is done. Rather than wait while holding every other unit
        // (which would keep the other processes from building any of them),
        // let go of everything, wait for one busy unit, and start over. Each
        // round waits for at least one build to finish, and after a few
        // rounds we wait while holding, which is still deadlock-free (a
        // builder never waits for a lock).
        let block = |lock: &UnitLock| -> CargoResult<()> {
            gctx.shell().status_with_color(
                "Blocking",
                format!("waiting for file lock on build unit {}", lock.name),
                &crate::util::style::NOTE,
            )?;
            lock.shared()
        };
        for round in 0.. {
            let mut busy = Vec::new();
            for lock in &ours {
                if lock.held() == Held::None && !lock.try_shared()? {
                    busy.push(lock);
                }
            }
            let Some(first) = busy.first() else {
                break;
            };
            if round >= SNAPSHOT_ROUNDS {
                for lock in busy {
                    block(lock)?;
                }
                break;
            }
            for lock in &ours {
                if lock.held() == Held::Shared {
                    lock.unlock()?;
                }
            }
            block(first)?;
            first.unlock()?;
        }
        Ok(())
    }

    fn get(&self, path: &Path) -> CargoResult<Arc<UnitLock>> {
        match self.units.lock().unwrap().get(path) {
            Some(lock) => Ok(lock.clone()),
            None => bail!("build unit lock was not taken: {}", path.display()),
        }
    }

    /// Step 3: the unit at `path` is dirty. Returns its stamp, read while
    /// still holding the shared lock from planning, and releases that lock.
    ///
    /// Releasing it before planning ends is safe: by the time a unit's own
    /// job is prepared, every fingerprint (which is what reads the files of
    /// a unit's dependencies) has been computed.
    pub fn record_dirty(&self, path: &Path) -> CargoResult<Vec<u8>> {
        let lock = self.get(path)?;
        let stamp = read_stamp(lock.file())
            .with_context(|| format!("failed to read {}", path.display()))?;
        lock.unlock()?;
        Ok(stamp)
    }

    /// Fork `early-cutoff`: takes the dirty unit at `path` exclusively, if
    /// that is possible without waiting and nobody has touched it since
    /// [`UnitLocks::record_dirty`] returned `planned_stamp`. On `true` the
    /// caller holds it and must call [`UnitLocks::release_claim`] or
    /// [`UnitLocks::abandon_claim`]. Never waits, so it can't be part of a
    /// cycle; on `false` the job takes the usual dirty path.
    pub fn try_claim(&self, path: &Path, planned_stamp: &[u8]) -> CargoResult<bool> {
        let lock = self.get(path)?;
        if lock.held() != Held::None || !lock.try_exclusive()? {
            return Ok(false);
        }
        let stamp = read_stamp(lock.file())
            .with_context(|| format!("failed to read {}", path.display()))?;
        if stamp != planned_stamp {
            lock.unlock()?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Ends a [`UnitLocks::try_claim`] after the unit's fingerprint was
    /// rewritten: a new stamp, then back to the shared lock a fresh unit holds.
    pub fn release_claim(&self, path: &Path) -> CargoResult<()> {
        let lock = self.get(path)?;
        write_stamp(lock.file()).with_context(|| format!("failed to write {}", path.display()))?;
        lock.downgrade()
    }

    /// Ends a [`UnitLocks::try_claim`] without having changed the unit.
    pub fn abandon_claim(&self, path: &Path) -> CargoResult<()> {
        self.get(path)?.unlock()
    }

    /// Runs `f` while holding the unit at `path` exclusively, if that is
    /// possible right now without waiting and nobody has rebuilt the unit
    /// since the snapshot. Writes a new stamp afterwards (the unit's outputs
    /// changed) and goes back to the shared lock either way.
    ///
    /// The one exception to "planning never writes to a unit" (step 3):
    /// `content-freshness` switches a unit back to its previous generation
    /// while planning. The exclusive lock is only *tried*, and holding it we
    /// only rename files, so this adds no wait that could be part of a cycle;
    /// getting the shared lock back is a (b) wait.
    pub fn try_rewrite_now<T>(&self, path: &Path, f: impl FnOnce() -> T) -> CargoResult<Option<T>> {
        let lock = self.get(path)?;
        if lock.held() != Held::Shared {
            return Ok(None);
        }
        let read = |lock: &UnitLock| {
            read_stamp(lock.file()).with_context(|| format!("failed to read {}", path.display()))
        };
        let stamp = read(&lock)?;
        lock.unlock()?;
        if lock.try_exclusive()? {
            let mut out = None;
            if read(&lock)? == stamp {
                out = Some(f());
                write_stamp(lock.file())
                    .with_context(|| format!("failed to write {}", path.display()))?;
            }
            lock.downgrade()?;
            return Ok(out);
        }
        if !lock.try_shared()? {
            lock.shared()?;
        }
        Ok(None)
    }

    /// Step 4: wraps a dirty unit's job. `build` is the job's own work;
    /// `reuse` is what a fresh unit would do (replay its diagnostics, uplift
    /// its artifacts); `reusable` says whether the fingerprint on disk is the
    /// one this process would write.
    pub fn wrap(
        self: &Arc<Self>,
        path: PathBuf,
        stamp: Vec<u8>,
        reusable: Box<dyn Fn() -> bool + Send>,
        build: Work,
        reuse: Work,
    ) -> Work {
        let locks = Arc::clone(self);
        Work::new(move |state| {
            let lock = locks.get(&path)?;
            match locks.acquire(state, &lock, &stamp, &*reusable)? {
                Decision::Reuse => reuse.call(state),
                Decision::Build => match build.call(state) {
                    Ok(()) => {
                        write_stamp(lock.file())
                            .with_context(|| format!("failed to write {}", path.display()))?;
                        lock.downgrade()
                    }
                    Err(e) => {
                        // Let waiters in; they will find the unit still dirty
                        // and build it themselves.
                        let _ = lock.unlock();
                        Err(e)
                    }
                },
            }
        })
    }

    fn acquire(
        &self,
        state: &JobState<'_, '_>,
        lock: &UnitLock,
        planned_stamp: &[u8],
        reusable: &dyn Fn() -> bool,
    ) -> CargoResult<Decision> {
        let built_elsewhere = || -> CargoResult<bool> {
            let stamp = read_stamp(lock.file())?;
            tracing::debug!(
                "unit {}: stamp {:?}, planned {:?}",
                lock.name,
                String::from_utf8_lossy(&stamp),
                String::from_utf8_lossy(planned_stamp)
            );
            Ok(stamp != planned_stamp && reusable())
        };
        let mut backoff = Duration::from_millis(1);
        let mut announced = false;
        let mut registered = None;
        let mut not_oldest_since: Option<Instant> = None;
        let mut upgrade_started: Option<Instant> = None;
        loop {
            if self.gave_up() {
                // Another job of this process already gave up; the whole
                // compilation is about to restart.
                return Err(self.give_up(&lock.name));
            }
            if lock.try_exclusive()? {
                if built_elsewhere()? {
                    lock.downgrade()?;
                    return Ok(Decision::Reuse);
                }
                return Ok(Decision::Build);
            }
            // Someone is building the unit, or using it. A shared lock only
            // waits for a builder.
            if !lock.try_shared()? {
                if !announced {
                    state.blocking(format!("waiting for file lock on build unit {}", lock.name));
                    announced = true;
                }
                // Holding nothing on this unit; the token is back before we
                // try for the exclusive lock again (see `JobState::while_blocked`).
                state.while_blocked(|| lock.shared())??;
            }
            if built_elsewhere()? {
                return Ok(Decision::Reuse);
            }
            lock.unlock()?;

            // Other processes are using a version of the unit we can't use.
            // Wait for them to finish with it. Most such waits are for a
            // process that is still planning (it holds every unit shared
            // until it has looked at its fingerprint), so only register and
            // say so once the wait gets noticeable.
            let upgrade_started = *upgrade_started.get_or_insert_with(Instant::now);
            if registered.is_none() && upgrade_started.elapsed() >= ANNOUNCE_AFTER {
                registered = Some(self.enter_upgrade_wait()?);
                if !announced {
                    state.blocking(format!(
                        "waiting for file lock on build unit {} (in use by another cargo process)",
                        lock.name
                    ));
                    announced = true;
                }
            }
            if registered.is_none() {
                // Not waiting long enough to matter yet.
            } else if self.is_oldest_waiter()? {
                not_oldest_since = None;
            } else {
                let since = *not_oldest_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= self.grace {
                    return Err(self.give_up(&lock.name));
                }
            }
            if registered.is_some() {
                // A noticeable wait: lend this job's jobserver token (and its
                // machine-wide pool slot) to whoever can use it. It is taken
                // back before the next exclusive try, so a job never holds a
                // unit exclusively while waiting for a slot.
                state.while_blocked(|| std::thread::sleep(backoff))?;
            } else {
                std::thread::sleep(backoff);
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// For tests: wait between planning and running jobs, so that commands
    /// started together have all planned before any of them builds.
    pub fn pause_for_tests(&self, gctx: &GlobalContext) {
        if let Some(ms) = gctx
            .get_env("__CARGO_TEST_FORK_LOCK_PAUSE_MS")
            .ok()
            .and_then(|ms| ms.parse().ok())
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    /// Whether a job of this compilation has given up (see [`Restart`]).
    pub fn gave_up(&self) -> bool {
        self.gave_up.load(Ordering::SeqCst)
    }

    fn give_up(&self, unit: &str) -> anyhow::Error {
        self.gave_up.store(true, Ordering::SeqCst);
        anyhow::Error::new(Restart::new(format!(
            "build unit {unit} is in use by another cargo process that may in turn be \
             waiting for this one"
        )))
    }

    /// Registers this process as an upgrade waiter until the guard is dropped.
    fn enter_upgrade_wait(&self) -> CargoResult<WaitGuard<'_>> {
        let mut waiting = self.waiting.lock().unwrap();
        if waiting.entry.is_none() {
            // Lock the entry before it becomes visible under its final name,
            // so no one mistakes it for a dead one.
            std::fs::create_dir_all(&self.waiters_dir)?;
            let tmp = self.waiters_dir.join(format!("tmp-{}", self.ticket));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .with_context(|| format!("failed to create {}", tmp.display()))?;
            flock::lock_exclusive(&file)?;
            let entry = self.waiters_dir.join(&self.ticket);
            std::fs::rename(&tmp, &entry)?;
            waiting.entry = Some((entry, file));
        }
        waiting.jobs += 1;
        Ok(WaitGuard(self))
    }

    /// Whether no live process that started before this one is upgrade
    /// waiting. Entries of dead processes are removed.
    fn is_oldest_waiter(&self) -> CargoResult<bool> {
        let entries = match std::fs::read_dir(&self.waiters_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with("tmp-") || name >= self.ticket.as_str() {
                continue;
            }
            let Ok(file) = File::open(entry.path()) else {
                continue; // removed meanwhile
            };
            match flock::try_lock_shared(&file) {
                // Its owner is gone.
                Ok(()) => {
                    let _ = std::fs::remove_file(entry.path());
                }
                Err(TryLockError::WouldBlock) => return Ok(false),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        Ok(true)
    }
}

struct WaitGuard<'a>(&'a UnitLocks);

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        let mut waiting = self.0.waiting.lock().unwrap();
        waiting.jobs -= 1;
        if waiting.jobs == 0 {
            if let Some((path, file)) = waiting.entry.take() {
                let _ = std::fs::remove_file(path);
                drop(file);
            }
        }
    }
}

impl UnitLock {
    fn file(&self) -> &File {
        &self.file
    }

    fn held(&self) -> Held {
        *self.held.lock().unwrap()
    }

    fn set(&self, held: Held) {
        *self.held.lock().unwrap() = held;
    }

    fn try_exclusive(&self) -> CargoResult<bool> {
        debug_assert_eq!(*self.held.lock().unwrap(), Held::None);
        match flock::try_lock_exclusive(self.file()) {
            Ok(()) => {
                self.set(Held::Exclusive);
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(self.error(e)),
        }
    }

    fn try_shared(&self) -> CargoResult<bool> {
        match flock::try_lock_shared(self.file()) {
            Ok(()) => {
                self.set(Held::Shared);
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(self.error(e)),
        }
    }

    fn shared(&self) -> CargoResult<()> {
        flock::lock_shared(self.file()).map_err(|e| self.error(e))?;
        self.set(Held::Shared);
        Ok(())
    }

    fn downgrade(&self) -> CargoResult<()> {
        debug_assert_eq!(*self.held.lock().unwrap(), Held::Exclusive);
        downgrade(self.file()).map_err(|e| self.error(e))?;
        self.set(Held::Shared);
        Ok(())
    }

    fn unlock(&self) -> CargoResult<()> {
        flock::unlock(self.file()).map_err(|e| self.error(e))?;
        self.set(Held::None);
        Ok(())
    }

    fn error(&self, e: io::Error) -> anyhow::Error {
        anyhow::Error::from(e).context(format!("failed to lock file: {}", self.path.display()))
    }
}

/// Turns an exclusive lock on `file` into a shared one.
fn downgrade(file: &File) -> io::Result<()> {
    // flock (and fcntl on Solaris) convert the lock in place.
    flock::lock_shared(file)?;
    // LockFileEx stacks a shared lock on top of the exclusive one instead.
    // The first unlock releases the exclusive lock and keeps the shared one.
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFile;

        // SAFETY: the handle is valid for the lifetime of `file`.
        if unsafe { UnlockFile(file.as_raw_handle(), 0, 0, u32::MAX, u32::MAX) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether locks at `path` work. The caller holds a shared lock on it, so a
/// second handle must not be able to lock it exclusively.
///
/// This also catches filesystems that only emulate locks per process (as
/// NFS clients do for `flock`), and ones where locking "succeeds" because it
/// is unsupported. Returns why not, or `None` if they do.
pub fn why_locks_dont_conflict(path: &Path) -> Option<String> {
    let other = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) => return Some(format!("can't open a second handle: {e}")),
    };
    match flock::try_lock_exclusive(&other) {
        Err(TryLockError::WouldBlock) => None,
        Ok(()) => {
            let _ = flock::unlock(&other);
            Some("a second handle locked it exclusively while it was held shared".to_string())
        }
        Err(TryLockError::Error(e)) => Some(format!("locking failed: {e}")),
    }
}

fn open_lock_file(path: &Path) -> CargoResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    let file = opts.open(path).or_else(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            cargo_util::paths::create_dir_all(path.parent().unwrap())?;
            Ok(opts.open(path)?)
        } else {
            Err(anyhow::Error::from(e))
        }
    });
    file.with_context(|| format!("failed to open: {}", path.display()))
}

fn read_stamp(file: &File) -> io::Result<Vec<u8>> {
    let mut f = file;
    f.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

fn write_stamp(file: &File) -> io::Result<()> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stamp = format!(
        "{:x}-{now:x}-{:x}\n",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    file.set_len(0)?;
    let mut f = file;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(stamp.as_bytes())
}

/// `create_dir_all` for a unit's output directory while planning, when other
/// processes may be building the unit: its job clears the directory with
/// `remove_dir_all` first, and on Windows creating a directory that is being
/// deleted fails with "Access is denied" until the deletion completes.
pub fn create_unit_dir_all(path: &Path) -> CargoResult<()> {
    let mut attempts = 0;
    loop {
        match std::fs::create_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                return Err(anyhow::Error::from(e))
                    .with_context(|| format!("failed to create directory `{}`", path.display()));
            }
        }
    }
}

/// Hard-links (or copies) `src` to `dst` so that `dst` is replaced
/// atomically. Several commands may uplift the same artifact at once now that
/// they share the artifact directory; stock Cargo's remove-then-link would
/// race.
pub fn link_or_copy_atomic(src: &Path, dst: &Path) -> CargoResult<()> {
    if src.is_dir() || same_file::is_same_file(src, dst).unwrap_or(false) {
        return Ok(cargo_util::paths::link_or_copy(src, dst)?);
    }
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let name = dst.file_name().unwrap().to_string_lossy();
    let tmp = dst.with_file_name(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    cargo_util::paths::link_or_copy(src, &tmp)?;
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        // E.g. Windows refuses to replace a running executable; let the stock
        // path report the error.
        tracing::debug!(
            "failed to rename {} to {}: {e}",
            tmp.display(),
            dst.display()
        );
        return Ok(cargo_util::paths::link_or_copy(src, dst)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    #[test]
    fn downgrade_keeps_a_shared_lock_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        let a = open(&path);
        let b = open(&path);
        flock::lock_exclusive(&a).unwrap();
        assert!(matches!(
            flock::try_lock_shared(&b),
            Err(TryLockError::WouldBlock)
        ));
        downgrade(&a).unwrap();
        // Others can share it now, but not take it exclusively.
        assert!(matches!(
            flock::try_lock_exclusive(&b),
            Err(TryLockError::WouldBlock)
        ));
        flock::try_lock_shared(&b).unwrap();
        flock::unlock(&b).unwrap();
        // After one unlock nothing is left.
        flock::unlock(&a).unwrap();
        flock::try_lock_exclusive(&b).unwrap();
    }

    #[test]
    fn probe_detects_working_locks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".cargo-build-lock");
        let a = open(&path);
        flock::lock_shared(&a).unwrap();
        assert_eq!(why_locks_dont_conflict(&path), None);
    }

    #[test]
    fn stamps_change_on_every_write() {
        let dir = tempfile::tempdir().unwrap();
        let f = open(&dir.path().join(".lock"));
        assert_eq!(read_stamp(&f).unwrap(), b"");
        write_stamp(&f).unwrap();
        let one = read_stamp(&f).unwrap();
        write_stamp(&f).unwrap();
        let two = read_stamp(&f).unwrap();
        assert!(!one.is_empty());
        assert_ne!(one, two);
    }

    #[test]
    fn only_the_oldest_waiter_waits() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = UnitLocks::with_grace(dir.path(), DEFAULT_GRACE);
        old.ticket = format!("{:030}-{:010}", 1, 1);
        let mut young = UnitLocks::with_grace(dir.path(), DEFAULT_GRACE);
        young.ticket = format!("{:030}-{:010}", 2, 2);
        let y = young.enter_upgrade_wait().unwrap();
        assert!(young.is_oldest_waiter().unwrap());
        let o = old.enter_upgrade_wait().unwrap();
        assert!(!young.is_oldest_waiter().unwrap());
        assert!(old.is_oldest_waiter().unwrap());
        drop(o);
        assert!(young.is_oldest_waiter().unwrap());
        drop(y);
        assert_eq!(
            std::fs::read_dir(dir.path().join(WAITERS_DIR))
                .unwrap()
                .count(),
            0
        );
    }
}
