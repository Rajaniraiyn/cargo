//! A machine-wide job pool shared by every cargo process of the user (the
//! `job-pool` deviation, see `fork/design/deviations.md`).
//!
//! Stock Cargo gives every invocation its own jobserver with `-j` tokens, so K
//! concurrent cargo processes run up to K × `-j` compiler threads. This module
//! makes them share one pool of N **slots**, where N is the effective CPU count
//! (cgroup quota and affinity aware on Linux, every processor group on
//! Windows).
//!
//! # Slots
//!
//! A slot is the exclusive lock on the file `slot-<i>` in
//! `$CARGO_HOME/.fork-job-pool/`. Locks are `flock` on Unix and `LockFileEx` on
//! Windows, which the OS releases when the process dies, so nothing leaks on a
//! crash and there is no daemon.
//!
//! # Feeding the local jobserver
//!
//! Cargo still creates its own jobserver with `-j` tokens, and rustc, build
//! scripts and `make` draw from it with the usual protocol. With the pool on,
//! the [`JobPool`] feeder thread first takes all but the implicit token out of
//! that jobserver, and then puts one back for each slot it holds:
//!
//! * The implicit token (cargo's own first job) is backed by a *base* slot if
//!   one is free when the build starts. If none is, cargo still runs one job,
//!   like a `make` sub-process does.
//! * It *grows* (takes a slot, adds a token) when the local jobserver is empty
//!   and either the job queue has jobs waiting for tokens, or a probe shows a
//!   rustc wants more threads (a token added on spec was consumed at once).
//!   Probes back off exponentially while nobody consumes them.
//! * It *shrinks* (takes a token back, releases the slot) when a token has sat
//!   unused in the local jobserver for [`IDLE`], or when it holds more than its
//!   share and other processes are waiting. The job queue also hands back free
//!   tokens between jobs when asked ([`JobPool::try_yield`]).
//!
//! # Waiting
//!
//! A process that needs a slot and finds none free takes a ticket (a counter
//! in the file `ticket`) and blocks, in a helper thread, on the lock of slot
//! `ticket mod N`. Waiters thus queue on different slots and the OS wakes them
//! when the holder releases it; the feeder also rescans every [`RESCAN`] in
//! case another slot frees first. Nothing spins.
//!
//! # Foreground and background
//!
//! A process is *background* if `CARGO_FORK_JOB_CLASS=background`, if it runs
//! at a lowered OS priority (nice > 0, macOS `PRIO_DARWIN_BG`, Windows idle or
//! below-normal priority class), or if it is a `check` with JSON messages (what
//! rust-analyzer and other IDEs run). Everything else is *foreground*.
//!
//! * The first N/4 slots are reserved for foreground processes.
//! * While a foreground process is waiting for a slot, background processes
//!   shrink to their base slot.
//!
//! Processes announce themselves with the lock files `member-<m>` (alive),
//! `fg-<m>` (foreground) and `wait-<m>` (waiting for a slot).
//!
//! # Memory pressure
//!
//! Every second the feeder checks the OS memory-pressure signal (Linux PSI,
//! macOS `kern.memorystatus_vm_pressure_level`, Windows low-memory resource
//! notification). Under pressure it stops growing and halves what it holds.
//!
//! # What is left alone
//!
//! * An inherited jobserver (cargo run by `make`) is used as is: the pool is
//!   off, so nothing is limited twice.
//! * `-j` still caps how many tokens this cargo can hold.
//! * `fork.mode = "stock"` or `fork.disable = ["job-pool"]` turns all of this
//!   off.
//! * Any I/O error in the pool (for example a filesystem without locks) puts
//!   the remaining tokens back into the local jobserver, which is then exactly
//!   stock Cargo's.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jobserver::{Client, HelperThread};
use tracing::debug;

use crate::GlobalContext;
use crate::fork::Deviation;
use crate::util::errors::CargoResult;
use crate::util::flock;

/// Overrides the number of slots in the pool.
pub const SLOTS_ENV: &str = "CARGO_FORK_JOB_POOL_SLOTS";
/// Forces the class of this process: `foreground` or `background`.
pub const CLASS_ENV: &str = "CARGO_FORK_JOB_CLASS";

/// Directory under `CARGO_HOME` that holds the lock files.
const DIR_NAME: &str = ".fork-job-pool";
/// How many processes can announce themselves at once (others still use slots).
const MAX_MEMBERS: usize = 32;
/// A token unused in the local jobserver for this long is returned to the pool.
const IDLE: Duration = Duration::from_millis(50);
/// How often a waiting process rescans every slot, besides its blocking wait.
const RESCAN: Duration = Duration::from_millis(100);
/// How often the fair share is recomputed.
const POLICY_PERIOD: Duration = Duration::from_millis(250);
/// How often memory pressure is checked.
const PRESSURE_PERIOD: Duration = Duration::from_secs(1);
/// How long after adding a speculative token we check if it was consumed.
const PROBE_CHECK: Duration = Duration::from_millis(2);
const PROBE_MIN_BACKOFF: Duration = Duration::from_millis(5);
const PROBE_MAX_BACKOFF: Duration = Duration::from_millis(200);
/// How long to wait for the job queue to pick up a token we just added.
const GROW_SETTLE: Duration = Duration::from_millis(1);
/// The longest the feeder sleeps without anything to do.
const MAX_SLEEP: Duration = Duration::from_millis(250);

/// Whether a process is interactive (foreground) or not (background).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Class {
    Foreground,
    Background,
}

/// What the job queue needs to start a [`JobPool`].
#[derive(Clone, Debug)]
pub struct JobPoolPlan {
    dir: PathBuf,
    slots: usize,
    class: Class,
    /// Tokens of the local jobserver beyond the implicit one (`-j` minus one).
    cap: usize,
}

impl JobPoolPlan {
    /// Decides whether this build uses the machine-wide pool.
    ///
    /// `background_hint` is true for builds that look like an IDE's background
    /// check (see the module docs).
    pub fn new(
        gctx: &GlobalContext,
        jobs: u32,
        background_hint: bool,
    ) -> CargoResult<Option<JobPoolPlan>> {
        if !gctx.fork()?.is_enabled(Deviation::JobPool) {
            return Ok(None);
        }
        if gctx.jobserver_from_env().is_some() || jobs <= 1 {
            return Ok(None);
        }
        let slots = match gctx.get_env(SLOTS_ENV).ok() {
            Some(n) => match n.trim().parse::<usize>() {
                Ok(n) if n > 0 => n,
                _ => {
                    gctx.shell().warn(format!(
                        "ignoring `{SLOTS_ENV}={n}`; expected a positive number"
                    ))?;
                    effective_cpus()
                }
            },
            None => effective_cpus(),
        };
        let class = classify(gctx.get_env(CLASS_ENV).ok(), background_hint);
        let dir = gctx.cargo_home().as_path_unlocked().join(DIR_NAME);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            debug!("job pool disabled: cannot create {}: {e}", dir.display());
            return Ok(None);
        }
        Ok(Some(JobPoolPlan {
            dir,
            slots,
            class,
            cap: jobs as usize - 1,
        }))
    }

    /// Slots that only foreground processes may take.
    fn reserved(&self) -> usize {
        self.slots / 4
    }

    /// The slots this process may take.
    fn range(&self) -> Range<usize> {
        match self.class {
            Class::Foreground => 0..self.slots,
            Class::Background => self.reserved()..self.slots,
        }
    }

    fn path(&self, name: &str, i: usize) -> PathBuf {
        self.dir.join(format!("{name}-{i}"))
    }
}

/// The effective number of CPUs: what this process may run on.
///
/// `available_parallelism` already honours the cgroup CPU quota and the
/// affinity mask (cpuset) on Linux. On Windows it only counts the current
/// processor group, so all groups are counted instead.
pub fn effective_cpus() -> usize {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    #[cfg(windows)]
    let n = {
        use windows_sys::Win32::System::Threading::{
            ALL_PROCESSOR_GROUPS, GetActiveProcessorCount,
        };
        // SAFETY: plain FFI call without pointers.
        let all = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) } as usize;
        n.max(all)
    };
    n
}

/// Works out the class: the explicit setting, then the OS priority, then the hint.
pub fn classify(explicit: Option<&str>, background_hint: bool) -> Class {
    match explicit.map(str::trim) {
        Some("background") => return Class::Background,
        Some("foreground") => return Class::Foreground,
        _ => {}
    }
    if os_background() || background_hint {
        Class::Background
    } else {
        Class::Foreground
    }
}

/// Whether the OS says this process runs at background priority.
fn os_background() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: `getpriority` has no memory-safety preconditions. A return
        // of -1 can be a real value or an error; both mean "not lowered".
        let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        if nice > 0 {
            return true;
        }
        #[cfg(target_vendor = "apple")]
        {
            // SAFETY: as above.
            let darwin = unsafe { libc::getpriority(libc::PRIO_DARWIN_PROCESS, 0) };
            if darwin > 0 && darwin & libc::PRIO_DARWIN_BG != 0 {
                return true;
            }
        }
        false
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass, IDLE_PRIORITY_CLASS,
        };
        // SAFETY: the pseudo-handle from `GetCurrentProcess` is always valid.
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        class == IDLE_PRIORITY_CLASS || class == BELOW_NORMAL_PRIORITY_CLASS
    }
    #[cfg(not(any(unix, windows)))]
    false
}

/// Opens (creating it if needed) a lock file and tries to lock it exclusively.
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match flock::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether some other open file holds a lock on `path`. Never creates it.
fn is_held(path: &Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    match flock::try_lock_exclusive(&file) {
        Ok(()) => false, // closing the file releases the lock
        Err(_) => true,
    }
}

/// Takes the next ticket: a counter in the file `ticket`, under its lock.
fn next_ticket(dir: &Path) -> io::Result<u64> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("ticket"))?;
    flock::lock_exclusive(&file)?;
    let mut buf = [0u8; 8];
    let n = file.read(&mut buf)?;
    let ticket = if n == 8 { u64::from_le_bytes(buf) } else { 0 };
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&ticket.wrapping_add(1).to_le_bytes())?;
    Ok(ticket) // the lock goes with the file
}

/// What other pool members are doing.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Census {
    pub fg_alive: usize,
    pub bg_alive: usize,
    pub fg_waiting: usize,
    pub bg_waiting: usize,
}

/// How many slots beyond the base slot this process should hold at most.
///
/// * Background processes give way entirely while foreground ones wait.
/// * With others of the same class waiting, each process keeps a fair share
///   of `range_len` (counting the base slot).
/// * Otherwise it may hold up to `cap`.
pub fn target_extras(class: Class, cap: usize, range_len: usize, others: Census) -> usize {
    let (waiting, alive) = match class {
        Class::Foreground => (others.fg_waiting, others.fg_alive),
        Class::Background => {
            if others.fg_waiting > 0 {
                return 0;
            }
            (others.bg_waiting, others.bg_alive)
        }
    };
    if waiting == 0 {
        return cap;
    }
    let fair = (range_len / (alive + 1)).max(1);
    cap.min(fair - 1)
}

/// Parses `/proc/pressure/memory` and says if memory is under pressure:
/// more than 10% of the last 10 s with some task stalled on memory, or more
/// than 2% with all of them stalled.
pub fn psi_under_pressure(text: &str) -> bool {
    let avg10 = |kind: &str| -> f64 {
        text.lines()
            .find(|l| l.starts_with(kind))
            .and_then(|l| l.split_whitespace().find_map(|f| f.strip_prefix("avg10=")))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0)
    };
    avg10("some") > 10.0 || avg10("full") > 2.0
}

/// Reads the OS memory-pressure signal.
struct PressureProbe {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: the notification handle is only queried, which is thread-safe.
#[cfg(windows)]
unsafe impl Send for PressureProbe {}

impl PressureProbe {
    fn new() -> PressureProbe {
        PressureProbe {
            #[cfg(windows)]
            // SAFETY: plain FFI call; a null handle is handled in `check`.
            handle: unsafe {
                windows_sys::Win32::System::Memory::CreateMemoryResourceNotification(
                    windows_sys::Win32::System::Memory::LowMemoryResourceNotification,
                )
            },
        }
    }

    #[cfg(target_os = "linux")]
    fn under_pressure(&self) -> bool {
        std::fs::read_to_string("/proc/pressure/memory")
            .map(|s| psi_under_pressure(&s))
            .unwrap_or(false)
    }

    #[cfg(target_vendor = "apple")]
    fn under_pressure(&self) -> bool {
        let mut level: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is NUL-terminated and `level`/`len` describe a
        // valid buffer.
        let r = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&raw mut level).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        // 1 = normal, 2 = warning, 4 = critical.
        r == 0 && level >= 2
    }

    #[cfg(windows)]
    fn under_pressure(&self) -> bool {
        if self.handle.is_null() {
            return false;
        }
        let mut low = 0;
        // SAFETY: the handle is a valid notification handle and `low` is a
        // valid out pointer.
        let ok = unsafe {
            windows_sys::Win32::System::Memory::QueryMemoryResourceNotification(
                self.handle,
                &mut low,
            )
        };
        ok != 0 && low != 0
    }

    #[cfg(not(any(target_os = "linux", target_vendor = "apple", windows)))]
    fn under_pressure(&self) -> bool {
        false
    }
}

#[cfg(windows)]
impl Drop for PressureProbe {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: the handle came from `CreateMemoryResourceNotification`.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

/// State shared between the job queue and the feeder thread.
#[derive(Default)]
struct Shared {
    /// Jobs running in this cargo.
    active: AtomicUsize,
    /// Tokens the job queue wants but doesn't have.
    unmet: AtomicUsize,
    /// Free tokens the feeder asks the job queue to hand back.
    yield_wanted: AtomicUsize,
    /// Tokens the job queue took out of circulation for the feeder.
    absorbed: AtomicUsize,
}

enum Msg {
    Kick,
    Stop,
    /// A waiter thread got this slot.
    Slot(usize, File),
    /// The reclaimer took a token out of the local jobserver.
    Reclaimed,
}

/// A running machine-wide pool feeding the local jobserver.
///
/// Dropping it stops the feeder, returns every slot and refills the local
/// jobserver to its stock capacity.
pub struct JobPool {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl JobPool {
    /// Starts feeding `client`, which must be cargo's own jobserver with all
    /// its `plan.cap` tokens free.
    pub fn start(plan: JobPoolPlan, client: &Client) -> io::Result<JobPool> {
        // Take every token out of the local jobserver; the feeder puts them back
        // as it gets slots.
        for _ in 0..plan.cap {
            client.acquire_raw()?;
        }
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel();
        let reclaim_tx = tx.clone();
        let reclaimer = client
            .clone()
            .into_helper_thread(move |token| {
                if let Ok(token) = token {
                    token.drop_without_releasing();
                    let _ = reclaim_tx.send(Msg::Reclaimed);
                }
            })
            .inspect_err(|_| {
                // Put the tokens back so the build runs like stock Cargo.
                for _ in 0..plan.cap {
                    let _ = client.release_raw();
                }
            })?;
        let plan_cap = plan.cap;
        let mut feeder = Feeder::new(
            plan,
            client.clone(),
            shared.clone(),
            tx.clone(),
            rx,
            reclaimer,
        );
        let thread = thread::Builder::new()
            .name("cargo-job-pool".to_string())
            .spawn(move || feeder.run());
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                for _ in 0..plan_cap {
                    let _ = client.release_raw();
                }
                return Err(e);
            }
        };
        Ok(JobPool {
            shared,
            tx,
            thread: Some(thread),
        })
    }

    /// Tells the feeder how many jobs run and how many more tokens the job
    /// queue is waiting for.
    pub fn update(&self, active: usize, unmet: usize) {
        self.shared.active.store(active, Ordering::Relaxed);
        let old = self.shared.unmet.swap(unmet, Ordering::Relaxed);
        if unmet > old {
            let _ = self.tx.send(Msg::Kick);
        }
    }

    /// Whether the job queue should hand one free token back to the pool. If
    /// this returns true the caller must take one token out of circulation
    /// (`Acquired::drop_without_releasing`).
    pub fn try_yield(&self) -> bool {
        let wanted = &self.shared.yield_wanted;
        let mut n = wanted.load(Ordering::Relaxed);
        let taken = loop {
            if n == 0 {
                break false;
            }
            match wanted.compare_exchange_weak(n, n - 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break true,
                Err(cur) => n = cur,
            }
        };
        if taken {
            self.shared.absorbed.fetch_add(1, Ordering::Relaxed);
            let _ = self.tx.send(Msg::Kick);
        }
        taken
    }
}

impl Drop for JobPool {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Probe {
    next: Instant,
    backoff: Duration,
    /// When to check whether the speculative token was consumed.
    check_at: Option<Instant>,
}

/// The feeder thread's state.
struct Feeder {
    plan: JobPoolPlan,
    client: Client,
    shared: Arc<Shared>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    reclaimer: Option<HelperThread>,
    reclaim_outstanding: bool,
    /// Tokens taken out of the local jobserver and not put back.
    inventory: usize,
    base: Option<(usize, File)>,
    /// Slots backing tokens in the local jobserver (one token each).
    extras: Vec<(usize, File)>,
    /// Slots that arrived from a waiter thread and aren't used yet.
    spare: Vec<(usize, File)>,
    member: Option<usize>,
    _member_locks: Vec<File>,
    wait_lock: Option<File>,
    waiter_outstanding: bool,
    target: usize,
    next_policy: Instant,
    pressure: PressureProbe,
    pressure_cap: Option<usize>,
    next_pressure: Instant,
    idle_since: Option<Instant>,
    probe: Probe,
    grew_at: Option<Instant>,
    next_rescan: Instant,
}

impl Feeder {
    fn new(
        plan: JobPoolPlan,
        client: Client,
        shared: Arc<Shared>,
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
        reclaimer: HelperThread,
    ) -> Feeder {
        let now = Instant::now();
        Feeder {
            inventory: plan.cap,
            target: plan.cap,
            plan,
            client,
            shared,
            tx,
            rx,
            reclaimer: Some(reclaimer),
            reclaim_outstanding: false,
            base: None,
            extras: Vec::new(),
            spare: Vec::new(),
            member: None,
            _member_locks: Vec::new(),
            wait_lock: None,
            waiter_outstanding: false,
            next_policy: now,
            pressure: PressureProbe::new(),
            pressure_cap: None,
            next_pressure: now,
            idle_since: None,
            probe: Probe {
                next: now,
                backoff: PROBE_MIN_BACKOFF,
                check_at: None,
            },
            grew_at: None,
            next_rescan: now,
        }
    }

    fn run(&mut self) {
        if let Err(e) = self.join() {
            debug!("job pool: falling back to a local jobserver: {e}");
            return self.finish();
        }
        loop {
            let timeout = self.timeout(Instant::now());
            match self.rx.recv_timeout(timeout) {
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Msg::Kick) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Msg::Slot(i, f)) => {
                    self.waiter_outstanding = false;
                    self.spare.push((i, f));
                }
                Ok(Msg::Reclaimed) => {
                    self.reclaim_outstanding = false;
                    self.inventory += 1;
                    self.extras.pop();
                }
            }
            if let Err(e) = self.step(Instant::now()) {
                debug!("job pool: falling back to a local jobserver: {e}");
                break;
            }
        }
        self.finish();
    }

    /// Announces this process and takes a base slot if one is free.
    fn join(&mut self) -> io::Result<()> {
        for m in 0..MAX_MEMBERS {
            if let Some(f) = try_lock(&self.plan.path("member", m))? {
                self._member_locks.push(f);
                if self.plan.class == Class::Foreground {
                    if let Some(f) = try_lock(&self.plan.path("fg", m))? {
                        self._member_locks.push(f);
                    }
                }
                self.member = Some(m);
                break;
            }
        }
        self.base = self.scan()?;
        debug!(
            "job pool: {} slots, class {:?}, cap {}, member {:?}, base {:?}",
            self.plan.slots,
            self.plan.class,
            self.plan.cap,
            self.member,
            self.base.as_ref().map(|b| b.0)
        );
        Ok(())
    }

    /// Stops feeding: returns every slot and refills the local jobserver.
    fn finish(&mut self) {
        self.reclaimer.take(); // stops the reclaimer thread
        // Tokens the reclaimer took after we stopped listening still count.
        while let Ok(msg) = self.rx.try_recv() {
            if let Msg::Reclaimed = msg {
                self.inventory += 1;
            }
        }
        for _ in 0..self.inventory {
            if self.client.release_raw().is_err() {
                break;
            }
        }
        self.inventory = 0;
        self.extras.clear();
        self.spare.clear();
        self.base = None;
        self.wait_lock = None;
    }

    fn held(&self, i: usize) -> bool {
        self.base.as_ref().is_some_and(|b| b.0 == i)
            || self.extras.iter().chain(&self.spare).any(|e| e.0 == i)
    }

    /// Tries every slot this process may take, without blocking.
    fn scan(&self) -> io::Result<Option<(usize, File)>> {
        let range = self.plan.range();
        let len = range.len();
        if len == 0 {
            return Ok(None);
        }
        let start = std::process::id() as usize % len;
        for k in 0..len {
            let i = range.start + (start + k) % len;
            if self.held(i) {
                continue;
            }
            if let Some(f) = try_lock(&self.plan.path("slot", i))? {
                return Ok(Some((i, f)));
            }
        }
        Ok(None)
    }

    /// Starts a thread that blocks on one slot until it is free.
    fn spawn_waiter(&mut self) -> io::Result<()> {
        if self.waiter_outstanding {
            return Ok(());
        }
        let range = self.plan.range();
        let len = range.len();
        if len == 0 {
            return Ok(());
        }
        let ticket = next_ticket(&self.plan.dir)? as usize;
        let Some(i) = (0..len)
            .map(|k| range.start + (ticket + k) % len)
            .find(|&i| !self.held(i))
        else {
            return Ok(());
        };
        let path = self.plan.path("slot", i);
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("cargo-job-pool-wait".to_string())
            .spawn(move || {
                let Ok(file) = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                else {
                    return;
                };
                if flock::lock_exclusive(&file).is_ok() {
                    // If the feeder is gone the slot is released right away.
                    let _ = tx.send(Msg::Slot(i, file));
                }
            })?;
        self.waiter_outstanding = true;
        Ok(())
    }

    fn set_waiting(&mut self, waiting: bool) -> io::Result<()> {
        let Some(m) = self.member else { return Ok(()) };
        if waiting && self.wait_lock.is_none() {
            self.wait_lock = try_lock(&self.plan.path("wait", m))?;
        } else if !waiting {
            self.wait_lock = None;
        }
        Ok(())
    }

    fn census(&self) -> Census {
        let mut c = Census::default();
        for m in (0..MAX_MEMBERS).filter(|&m| Some(m) != self.member) {
            if !is_held(&self.plan.path("member", m)) {
                continue;
            }
            let fg = is_held(&self.plan.path("fg", m));
            let waiting = is_held(&self.plan.path("wait", m));
            match (fg, waiting) {
                (true, w) => {
                    c.fg_alive += 1;
                    c.fg_waiting += w as usize;
                }
                (false, w) => {
                    c.bg_alive += 1;
                    c.bg_waiting += w as usize;
                }
            }
        }
        c
    }

    fn timeout(&self, now: Instant) -> Duration {
        let mut deadline = now + MAX_SLEEP;
        let mut at = |t: Instant| deadline = deadline.min(t);
        if let Some(t) = self.probe.check_at {
            at(t);
        }
        if let Some(t) = self.grew_at {
            at(t + GROW_SETTLE);
        }
        if let Some(t) = self.idle_since {
            at(t + IDLE);
        }
        if self.wait_lock.is_some() {
            at(self.next_rescan);
        }
        if self.shared.active.load(Ordering::Relaxed) > 0 && self.probe.check_at.is_none() {
            at(self.probe.next);
        }
        if !self.extras.is_empty() {
            at(self.next_policy);
        }
        deadline
            .saturating_duration_since(now)
            .max(Duration::from_micros(500))
    }

    fn step(&mut self, now: Instant) -> io::Result<()> {
        // Tokens the job queue handed back.
        let absorbed = self.shared.absorbed.swap(0, Ordering::Relaxed);
        for _ in 0..absorbed {
            self.inventory += 1;
            self.extras.pop();
        }

        if now >= self.next_pressure {
            self.next_pressure = now + PRESSURE_PERIOD;
            let pressure = self.pressure.under_pressure();
            match (pressure, self.pressure_cap) {
                (true, None) => {
                    let cap = self.extras.len() / 2;
                    debug!("job pool: memory pressure, holding at most {cap} extra slots");
                    self.pressure_cap = Some(cap);
                }
                (false, Some(_)) => self.pressure_cap = None,
                _ => {}
            }
        }
        if now >= self.next_policy {
            self.next_policy = now + POLICY_PERIOD;
            let census = if self.extras.is_empty() {
                Census::default()
            } else {
                self.census()
            };
            self.target = target_extras(
                self.plan.class,
                self.plan.cap,
                self.plan.range().len(),
                census,
            );
        }
        let target = self
            .pressure_cap
            .map_or(self.target, |c| c.min(self.target));
        let over = self.extras.len().saturating_sub(target);
        self.shared.yield_wanted.store(over, Ordering::Relaxed);

        let avail = self.client.available()?;
        let unmet = self.shared.unmet.load(Ordering::Relaxed);
        let active = self.shared.active.load(Ordering::Relaxed);

        if let Some(at) = self.probe.check_at {
            if now >= at {
                self.probe.check_at = None;
                if avail == 0 {
                    // Someone took it: there is demand, keep growing.
                    self.probe.backoff = PROBE_MIN_BACKOFF;
                    self.probe.next = now;
                } else {
                    self.probe.backoff = (self.probe.backoff * 2).min(PROBE_MAX_BACKOFF);
                    self.probe.next = now + self.probe.backoff;
                }
            }
        }
        if self.grew_at.is_some_and(|t| now >= t + GROW_SETTLE) {
            self.grew_at = None;
        }

        // Shrink: give back tokens nobody uses, or that are over our share.
        if avail > 0 {
            self.idle_since.get_or_insert(now);
        } else {
            self.idle_since = None;
        }
        let idle = self.idle_since.is_some_and(|t| now >= t + IDLE);
        if avail > 0
            && !self.reclaim_outstanding
            && !self.extras.is_empty()
            && (over > 0 || idle)
            && self.probe.check_at.is_none()
        {
            if let Some(r) = &self.reclaimer {
                r.request_token();
                self.reclaim_outstanding = true;
            }
            self.idle_since = None;
        }

        // Grow.
        let room = self.extras.len() < target.min(self.plan.cap) && self.inventory > 0;
        let wants = unmet > 0 && self.grew_at.is_none();
        let probing = active > 0
            && unmet == 0
            && now >= self.probe.next
            && self.probe.check_at.is_none()
            && self.pressure_cap.is_none();
        let mut waiting = false;
        if avail == 0 && room && (wants || probing) {
            let slot = match self.spare.pop() {
                Some(s) => Some(s),
                None => self.scan()?,
            };
            match slot {
                Some(slot) => {
                    self.extras.push(slot);
                    self.inventory -= 1;
                    self.client.release_raw()?;
                    self.grew_at = Some(now);
                    if !wants {
                        self.probe.check_at = Some(now + PROBE_CHECK);
                    }
                }
                None if wants => {
                    waiting = true;
                    if now >= self.next_rescan {
                        self.next_rescan = now + RESCAN;
                    }
                    self.spawn_waiter()?;
                }
                None => {
                    self.probe.backoff = (self.probe.backoff * 2).min(PROBE_MAX_BACKOFF);
                    self.probe.next = now + self.probe.backoff;
                }
            }
        } else if unmet > 0 && room && self.wait_lock.is_some() {
            waiting = true; // still waiting; the token was not used yet
        }
        self.set_waiting(waiting)?;
        // Slots from waiter threads are kept while we still want tokens, so
        // a waiter doesn't lose its place to a momentary lull.
        if unmet == 0 || !room {
            self.spare.clear();
        }

        // Push every deadline that has passed without action into the future,
        // so the feeder never spins.
        if self.probe.check_at.is_none() && now >= self.probe.next {
            self.probe.next = now + self.probe.backoff;
        }
        if now >= self.next_rescan {
            self.next_rescan = now + RESCAN;
        }
        if self.idle_since.is_some_and(|t| now >= t + IDLE) {
            self.idle_since = Some(now);
        }
        Ok(())
    }
}

/// Runs `lock_block`, the blocking half of a file-lock acquisition, without
/// holding a jobserver token (cargo#6747).
///
/// This only does something when the `job-pool` deviation is on and cargo
/// inherited a jobserver (e.g. it runs under `make`): it then lends its
/// implicit token to the jobserver while it waits, so `make` can run other
/// jobs. With a cargo-created jobserver nothing is held at this point (pool
/// slots are only held while the job queue runs).
///
/// The first attempt at this (cargo#6750) was reverted in cargo#7201 because
/// it re-acquired the token with a blocking read *while holding the file
/// lock*: if the token went to another cargo that was waiting for that same
/// lock, both waited forever (cargo#7200). Here the token is only waited for
/// briefly while holding the lock; otherwise the lock is released first, the
/// token is waited for, and the lock taken again without blocking. Neither
/// resource is ever waited for indefinitely while holding the other.
pub fn block_without_token(
    gctx: &GlobalContext,
    lock_try: &dyn Fn() -> Result<(), std::fs::TryLockError>,
    lock_block: &dyn Fn() -> io::Result<()>,
    unlock: &dyn Fn() -> io::Result<()>,
) -> io::Result<()> {
    // Check the jobserver first: it is rarely inherited, and reading the fork
    // settings loads config.
    let Some(client) = gctx.jobserver_from_env() else {
        return lock_block();
    };
    let enabled = gctx
        .fork()
        .map(|f| f.is_enabled(Deviation::JobPool))
        .unwrap_or(false);
    if !enabled {
        return lock_block();
    }
    let (tx, rx) = mpsc::channel();
    let helper = match client.clone().into_helper_thread(move |t| {
        let _ = tx.send(t);
    }) {
        Ok(h) => h,
        Err(_) => return lock_block(),
    };
    // Take a token from the jobserver (the helper thread does the reading),
    // keeping it without returning it on drop.
    let take = |timeout: Option<Duration>| -> io::Result<bool> {
        let got = match timeout {
            Some(t) => match rx.recv_timeout(t) {
                Ok(t) => t,
                Err(RecvTimeoutError::Timeout) => return Ok(false),
                Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::BrokenPipe.into()),
            },
            None => rx
                .recv()
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?,
        };
        got?.drop_without_releasing();
        Ok(true)
    };
    loop {
        client.release_raw()?;
        let locked = lock_block();
        // Exactly one `take` below consumes this request.
        helper.request_token();
        if let Err(e) = locked {
            take(None)?;
            return Err(e);
        }
        if take(Some(Duration::from_millis(50)))? {
            return Ok(());
        }
        unlock()?;
        take(None)?;
        match lock_try() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => continue,
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_order() {
        assert_eq!(classify(Some("background"), false), Class::Background);
        assert_eq!(classify(Some("foreground"), true), Class::Foreground);
        assert_eq!(classify(None, true), Class::Background);
    }

    #[test]
    fn psi_parsing() {
        let calm = "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\n\
                    full avg10=0.00 avg60=0.00 avg300=0.00 total=1\n";
        assert!(!psi_under_pressure(calm));
        let some = "some avg10=12.50 avg60=1.00 avg300=0.00 total=1\n\
                    full avg10=0.50 avg60=0.00 avg300=0.00 total=1\n";
        assert!(psi_under_pressure(some));
        let full = "some avg10=3.00 avg60=1.00 avg300=0.00 total=1\n\
                    full avg10=2.50 avg60=0.00 avg300=0.00 total=1\n";
        assert!(psi_under_pressure(full));
        assert!(!psi_under_pressure("garbage"));
    }

    #[test]
    fn fair_share() {
        let none = Census::default();
        assert_eq!(target_extras(Class::Foreground, 15, 16, none), 15);
        let fg_wait = Census {
            fg_alive: 1,
            fg_waiting: 1,
            ..Census::default()
        };
        // Two foreground processes share 16 slots: 8 each, one of them the base.
        assert_eq!(target_extras(Class::Foreground, 15, 16, fg_wait), 7);
        // Background gives way to a waiting foreground process.
        assert_eq!(target_extras(Class::Background, 15, 12, fg_wait), 0);
        let bg_wait = Census {
            bg_alive: 3,
            bg_waiting: 2,
            ..Census::default()
        };
        assert_eq!(target_extras(Class::Background, 15, 12, bg_wait), 2);
        // Foreground ignores waiting background processes.
        assert_eq!(target_extras(Class::Foreground, 15, 16, bg_wait), 15);
        // Never below the base slot.
        let crowd = Census {
            fg_alive: 40,
            fg_waiting: 40,
            ..Census::default()
        };
        assert_eq!(target_extras(Class::Foreground, 15, 16, crowd), 0);
    }

    fn plan(dir: &Path, slots: usize, class: Class, cap: usize) -> JobPoolPlan {
        JobPoolPlan {
            dir: dir.to_path_buf(),
            slots,
            class,
            cap,
        }
    }

    #[test]
    fn reserve_and_ranges() {
        let p = plan(Path::new("x"), 16, Class::Background, 15);
        assert_eq!(p.range(), 4..16);
        let p = plan(Path::new("x"), 16, Class::Foreground, 15);
        assert_eq!(p.range(), 0..16);
        let p = plan(Path::new("x"), 2, Class::Background, 15);
        assert_eq!(p.range(), 0..2);
    }

    fn tempdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cargo-job-pool-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn slots_are_exclusive_and_released_on_drop() {
        let dir = tempdir("slots");
        let p = plan(&dir, 2, Class::Foreground, 1);
        let a = try_lock(&p.path("slot", 0)).unwrap().unwrap();
        assert!(try_lock(&p.path("slot", 0)).unwrap().is_none());
        assert!(is_held(&p.path("slot", 0)));
        assert!(!is_held(&p.path("slot", 1)));
        assert!(!is_held(&p.path("never-created", 0)));
        drop(a);
        assert!(!is_held(&p.path("slot", 0)));
        assert!(try_lock(&p.path("slot", 0)).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tickets_count_up() {
        let dir = tempdir("tickets");
        assert_eq!(next_ticket(&dir).unwrap(), 0);
        assert_eq!(next_ticket(&dir).unwrap(), 1);
        assert_eq!(next_ticket(&dir).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pool_feeds_and_refills_local_jobserver() {
        let dir = tempdir("feed");
        let client = Client::new(4).unwrap();
        let pool = JobPool::start(plan(&dir, 3, Class::Foreground, 4), &client).unwrap();
        // One job running and two more wanted: the pool has 3 slots, one is the
        // base slot, so at most two tokens appear.
        pool.update(1, 2);
        let a = client.acquire().unwrap();
        let b = client.acquire().unwrap();
        assert!(is_held(&dir.join("slot-0")));
        assert!(is_held(&dir.join("slot-1")));
        assert!(is_held(&dir.join("slot-2")));
        drop((a, b));
        pool.update(1, 0);
        drop(pool);
        // After the pool stops, every slot is free and all 4 tokens are back.
        for i in 0..3 {
            assert!(!is_held(&dir.join(format!("slot-{i}"))));
        }
        assert_eq!(client.available().unwrap(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_tokens_return_slots() {
        let dir = tempdir("idle");
        let client = Client::new(4).unwrap();
        let pool = JobPool::start(plan(&dir, 4, Class::Foreground, 3), &client).unwrap();
        pool.update(1, 3);
        let toks: Vec<_> = (0..3).map(|_| client.acquire().unwrap()).collect();
        drop(toks);
        pool.update(1, 0);
        // The tokens now sit unused, so the slots go back to the pool.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let held = (0..4)
                .filter(|i| is_held(&dir.join(format!("slot-{i}"))))
                .count();
            if held <= 2 {
                break; // base slot plus at most a probe token
            }
            assert!(Instant::now() < deadline, "slots not returned: {held}");
            thread::sleep(Duration::from_millis(20));
        }
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiter_gets_released_slot() {
        let dir = tempdir("wait");
        let other = try_lock(&dir.join("slot-0")).unwrap().unwrap();
        let other2 = try_lock(&dir.join("slot-1")).unwrap().unwrap();
        let client = Client::new(2).unwrap();
        let pool = JobPool::start(plan(&dir, 2, Class::Foreground, 2), &client).unwrap();
        pool.update(1, 1);
        let (tx, rx) = mpsc::channel();
        let c2 = client.clone();
        thread::spawn(move || {
            let t = c2.acquire().unwrap();
            tx.send(()).unwrap();
            t.drop_without_releasing();
        });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(other);
        drop(other2);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("token after slot freed");
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
