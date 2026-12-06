#!/usr/bin/env python3
"""Measure where Cargo spends time, CPU, memory, disk and SSD writes.

Runs realistic scenarios (cold, warm edits, branch switches, worktrees,
concurrent commands, installs) against one or more cargo binaries and writes
one JSON line per step. Uses only the standard library; runs on Linux, macOS
and Windows.

    python3 -I fork/bench/bench.py run -p ripgrep -s cold,warm
    python3 -I fork/bench/bench.py run -p cargo -s all --cargo fork=target/release/cargo
    python3 -I fork/bench/bench.py report results/*.jsonl

Each step runs in a fresh child process that accounts for every process it
starts, so peak memory is per step. How bytes written are counted:

    linux    the step's process tree (/proc/self/io includes reaped children),
             counted when pages are dirtied, so independent of writeback timing
    windows  the step's job object (all processes; includes pipe/console writes)
    macos    the whole machine's block devices (macOS has no per-tree counter);
             use on an otherwise idle machine
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import stat
import statistics
import subprocess
import sys
import time
import tomllib
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_ROOT = Path(os.environ.get("CARGO_BENCH_ROOT", Path.home() / ".cache" / "cargo-fork-bench"))
EDIT_MARKER = "\n// cargo-fork-bench edit\n"
LOCK_WAIT = "Blocking waiting for file lock"
SCENARIOS = ["identity", "paths", "cold", "warm", "branch", "concurrent", "cross-command", "worktrees",
             "worktrees-parallel", "install", "objcache", "edit-patterns"]
# Status lines of a package being compiled (cut-off and fresh units print none).
COMPILED = re.compile(r"^\s*(Compiling|Checking) ", re.M)
EXE = ".exe" if sys.platform == "win32" else ""


# --- accounting (runs inside the step child) -----------------------------------

class Accounting:
    """CPU, peak memory and I/O of every process started after `start()`."""

    write_scope = "none"

    def start(self): ...

    def finish(self) -> dict:
        return {}


class UnixAccounting(Accounting):
    def start(self):
        self.io0 = self.read_io()

    def finish(self):
        import resource
        ru = resource.getrusage(resource.RUSAGE_CHILDREN)
        res = {"user_s": ru.ru_utime, "sys_s": ru.ru_stime,
               # ru_maxrss is KiB on Linux, bytes on macOS
               "maxrss_bytes": ru.ru_maxrss * (1 if sys.platform == "darwin" else 1024)}
        io1 = self.read_io()
        for k in ("write_bytes", "cancelled_write_bytes", "read_bytes"):
            if k in io1 and k in self.io0:
                res[k] = io1[k] - self.io0[k]
        return res


class LinuxAccounting(UnixAccounting):
    write_scope = "process-tree"

    @staticmethod
    def read_io():
        text = Path("/proc/self/io").read_text()
        return {k: int(v) for k, v in (line.split(": ") for line in text.splitlines())}


class MacAccounting(UnixAccounting):
    write_scope = "device"

    @staticmethod
    def read_io():
        out = subprocess.run(["ioreg", "-c", "IOBlockStorageDriver", "-r", "-w0", "-d1"],
                             text=True, capture_output=True).stdout
        return {"write_bytes": sum(map(int, re.findall(r'"Bytes \(Write\)"=(\d+)', out))),
                "read_bytes": sum(map(int, re.findall(r'"Bytes \(Read\)"=(\d+)', out)))}


class WindowsAccounting(Accounting):
    """Put this process in a job object; every process it starts joins the job."""

    write_scope = "job-object"

    def start(self):
        import ctypes
        from ctypes import wintypes
        self.ct, self.wt = ctypes, wintypes
        k32 = self.k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CreateJobObjectW.restype = wintypes.HANDLE
        k32.GetCurrentProcess.restype = wintypes.HANDLE
        k32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        self.job = k32.CreateJobObjectW(None, None)
        if not self.job or not k32.AssignProcessToJobObject(self.job, k32.GetCurrentProcess()):
            raise OSError(ctypes.get_last_error(), "could not create or join a job object")

    def finish(self):
        ct, wt = self.ct, self.wt

        class IoCounters(ct.Structure):
            _fields_ = [(n, ct.c_ulonglong) for n in ("ReadOps", "WriteOps", "OtherOps",
                                                      "ReadBytes", "WriteBytes", "OtherBytes")]

        class BasicAccounting(ct.Structure):
            _fields_ = [("TotalUserTime", ct.c_longlong), ("TotalKernelTime", ct.c_longlong),
                        ("ThisPeriodUser", ct.c_longlong), ("ThisPeriodKernel", ct.c_longlong),
                        ("PageFaults", wt.DWORD), ("TotalProcesses", wt.DWORD),
                        ("ActiveProcesses", wt.DWORD), ("Terminated", wt.DWORD)]

        class BasicAndIo(ct.Structure):
            _fields_ = [("Basic", BasicAccounting), ("Io", IoCounters)]

        class BasicLimit(ct.Structure):
            _fields_ = [("PerProcessUserTimeLimit", ct.c_longlong), ("PerJobUserTimeLimit", ct.c_longlong),
                        ("LimitFlags", wt.DWORD), ("MinWs", ct.c_size_t), ("MaxWs", ct.c_size_t),
                        ("ActiveProcessLimit", wt.DWORD), ("Affinity", ct.c_size_t),
                        ("PriorityClass", wt.DWORD), ("SchedulingClass", wt.DWORD)]

        class ExtendedLimit(ct.Structure):
            _fields_ = [("Basic", BasicLimit), ("Io", IoCounters), ("ProcessMemoryLimit", ct.c_size_t),
                        ("JobMemoryLimit", ct.c_size_t), ("PeakProcessMemoryUsed", ct.c_size_t),
                        ("PeakJobMemoryUsed", ct.c_size_t)]

        query = self.k32.QueryInformationJobObject
        query.argtypes = [wt.HANDLE, ct.c_int, ct.c_void_p, wt.DWORD, ct.c_void_p]
        acct, ext = BasicAndIo(), ExtendedLimit()
        query(self.job, 8, ct.byref(acct), ct.sizeof(acct), None)  # JobObjectBasicAndIoAccountingInformation
        query(self.job, 9, ct.byref(ext), ct.sizeof(ext), None)  # JobObjectExtendedLimitInformation
        return {"user_s": acct.Basic.TotalUserTime / 1e7, "sys_s": acct.Basic.TotalKernelTime / 1e7,
                # peak commit of the largest process, the closest Windows has to peak RSS
                "maxrss_bytes": ext.PeakProcessMemoryUsed,
                "write_bytes": acct.Io.WriteBytes, "read_bytes": acct.Io.ReadBytes}


def accounting() -> Accounting:
    if sys.platform.startswith("linux"):
        return LinuxAccounting()
    if sys.platform == "darwin":
        return MacAccounting()
    if sys.platform == "win32":
        return WindowsAccounting()
    return Accounting()


def exec_step(spec: dict) -> dict:
    """Run the commands of one step at the same time and account for all of them."""
    acct = accounting()
    acct.start()
    start = time.perf_counter()
    procs = []
    for cmd in spec["cmds"]:
        log = open(cmd["log"], "w")
        procs.append((cmd, subprocess.Popen(cmd["argv"], cwd=cmd["cwd"], stdout=log, stderr=subprocess.STDOUT), log))
    ends: dict[int, float] = {}
    while len(ends) < len(procs):
        for i, (_, p, log) in enumerate(procs):
            if i not in ends and p.poll() is not None:
                ends[i] = time.perf_counter() - start
                log.close()
        time.sleep(0.005)
    wall = time.perf_counter() - start
    usage = acct.finish()
    cmds = []
    for i, (cmd, p, _) in enumerate(procs):
        out = Path(cmd["log"]).read_text(errors="replace")
        cmds.append({"label": cmd["label"], "exit": p.returncode, "wall_s": round(ends[i], 3),
                     "lock_waits": out.count(LOCK_WAIT), "compiled": len(COMPILED.findall(out))})
    rounded = {k: round(v, 3) if isinstance(v, float) else v for k, v in usage.items()}
    return {"wall_s": round(wall, 3), **rounded, "write_scope": acct.write_scope, "cmds": cmds}


# --- filesystem ----------------------------------------------------------------

def disk_usage(paths: list[Path]) -> dict:
    """Allocated bytes per path; a hardlinked file counts once across all paths."""
    seen: set[tuple[int, int]] = set()
    usage = {}
    for root in (p for p in paths if p.exists()):
        total = 0
        for dirpath, dirnames, filenames in os.walk(root):
            for name in filenames + dirnames:
                try:
                    st = os.lstat(os.path.join(dirpath, name))
                except OSError:
                    continue
                if stat.S_ISDIR(st.st_mode) and name in dirnames:
                    continue  # directories are walked; count only files and links
                key = (st.st_dev, st.st_ino)
                if st.st_ino and key in seen:
                    continue
                seen.add(key)
                total += st.st_blocks * 512 if hasattr(st, "st_blocks") else st.st_size
        usage[str(root)] = total
    usage["total"] = sum(usage.values())
    existing = [str(p) for p in paths if p.exists()]
    if existing and shutil.which("btrfs") and fs_type(Path(existing[0])) == "btrfs":
        # Reflinked extents are counted once per file above; btrfs knows what is shared.
        r = subprocess.run(["btrfs", "filesystem", "du", "-s", "--raw", *existing], text=True, capture_output=True)
        if r.returncode == 0:
            rows = [l.split() for l in r.stdout.strip().splitlines()[1:]]
            usage["btrfs_exclusive"] = sum(int(row[1]) for row in rows)
            usage["btrfs_shared"] = sum(int(row[2]) for row in rows if row[2] != "-")
    return usage


def fs_type(path: Path) -> str:
    path = path.resolve()
    if sys.platform == "win32":
        import ctypes
        vol, name = ctypes.create_unicode_buffer(260), ctypes.create_unicode_buffer(260)
        k32 = ctypes.windll.kernel32
        if k32.GetVolumePathNameW(str(path), vol, 260) and \
                k32.GetVolumeInformationW(vol, None, 0, None, None, None, name, 260):
            return name.value
        return "unknown"
    if shutil.which("findmnt"):
        r = subprocess.run(["findmnt", "-no", "FSTYPE", "-T", str(path)], text=True, capture_output=True)
        if r.stdout.strip():
            return r.stdout.strip()
    # macOS / BSD: the longest mount point containing the path, from `mount`.
    best, kind = "", "unknown"
    for line in subprocess.run(["mount"], text=True, capture_output=True).stdout.splitlines():
        m = re.match(r".+? on (.+?) \((\w+)", line)
        if m and (str(path) + "/").startswith(m.group(1).rstrip("/") + "/") and len(m.group(1)) > len(best):
            best, kind = m.group(1), m.group(2)
    return kind


def artifact_manifest(target: Path) -> dict[str, str]:
    """Hash every compiled artifact so builds by different cargos can be compared."""
    keep = {".rlib", ".rmeta", ".so", ".dylib", ".dll", ".a", ".lib", ".exe", ".wasm", ".pdb"}
    manifest = {}
    for p in sorted(target.rglob("*")):
        rel = p.relative_to(target)
        if not p.is_file() or p.is_symlink() or {"incremental", ".fingerprint"} & set(rel.parts):
            continue
        if p.suffix in keep or (p.suffix == "" and os.access(p, os.X_OK)):
            manifest[rel.as_posix()] = hashlib.sha256(p.read_bytes()).hexdigest()
    return manifest


def path_independence(a: Path, b: Path) -> dict:
    """Compare the units two checkouts of one commit built (`paths` scenario).

    A unit directory (`<profile>/build/<pkg>/<hash>`) present in both is
    *portable* if none of its outputs names checkout `a` or its build dir;
    those must be byte-identical in `b`. Units that name their checkout are
    expected to differ (debuginfo of non-remapped units, `env!` paths).
    Fingerprint files are skipped (they carry per-build generation nonces), as
    are rustc's `.d` files and a build script's `root-output` (absolute
    paths Cargo itself relocates).
    """
    needles = {str(a).encode(), str(a.resolve()).encode()}
    ta, tb = a / "target", b / "target"

    def units(t: Path) -> dict[str, Path]:
        out = {}
        for build in t.glob("*/build"):
            for unit in build.glob("*/*"):
                if unit.is_dir():
                    out[unit.relative_to(t).as_posix()] = unit
        return out

    def files(unit: Path) -> dict[str, bytes]:
        out = {}
        for p in unit.rglob("*"):
            rel = p.relative_to(unit)
            if not p.is_file() or p.is_symlink() or rel.parts[0] not in ("out", "run"):
                continue
            if p.suffix == ".d" or p.name in ("root-output", ".lock"):
                continue
            out[rel.as_posix()] = p.read_bytes()
        return out

    def scrub(data: bytes, unit: Path) -> bytes:
        for spelling in {str(unit / "out"), (unit / "out").as_posix()}:
            data = data.replace(spelling.encode(), b"OUT_DIR")
        return data

    def kind(unit: Path) -> str:
        """`run` (build script run), `build-script` (its compilation) or `lib` (anything else)."""
        names = [f.name for f in (unit / "fingerprint").glob("*.json")]
        if any(n.startswith("run-build-script") for n in names):
            return "run"
        if any(n.startswith("build-script-") for n in names):
            return "build-script"
        return "lib"

    def ident(unit: Path) -> tuple[str, str]:
        return unit.parent.name.replace("-", "_"), kind(unit)

    def deps_of(unit: Path) -> set[tuple[str, str]]:
        """The units this one was built against, from its fingerprint: (package, kind)."""
        own_pkg, own_kind = ident(unit)
        out = set()
        for f in (unit / "fingerprint").glob("*.json"):
            try:
                deps = json.loads(f.read_text()).get("deps", [])
            except (OSError, ValueError):
                continue
            for d in deps:
                if d[1] == "build_script_build":
                    # A run depends on the script's compilation; a library on the run.
                    out.add((own_pkg, "build-script" if own_kind == "run" else "run"))
                else:
                    out.add((d[1], "lib"))
        return out

    ua, ub = units(ta), units(tb)
    res = {"portable_identical": [], "portable_differ": [], "not_portable": [], "not_portable_via_dep": [],
           "only_a": sorted(ua.keys() - ub.keys()), "only_b": sorted(ub.keys() - ua.keys())}
    names_checkout = set()
    for key in sorted(ua.keys() & ub.keys()):
        fa, fb = files(ua[key]), files(ub[key])
        names = any(n in scrub(data, ua[key]) for data in fa.values() for n in needles)
        if names:
            res["not_portable"].append(key)
            names_checkout.add(key)
    # A unit built against a path-dependent one is path-dependent too, even if
    # it names no path (its crate hash includes the dependency's). Seeding
    # only copies a unit whose dependencies are all copied. Matched by package
    # and kind, not by hash, so this can only over-approximate.
    tainted = set(names_checkout)
    changed = True
    while changed:
        changed = False
        bad = {ident(ua[k]) for k in tainted}
        for key in sorted(ua.keys() & ub.keys()):
            if key not in tainted and deps_of(ua[key]) & bad:
                tainted.add(key)
                changed = True
    for key in sorted(ua.keys() & ub.keys()):
        if key in names_checkout:
            continue
        if key in tainted:
            res["not_portable_via_dep"].append(key)
            continue
        fa, fb = files(ua[key]), files(ub[key])
        # A build script's stdout names its own OUT_DIR (Cargo relocates it).
        same = fa.keys() == fb.keys() and all(
            scrub(fa[k], ua[key]) == scrub(fb[k], ub[key]) for k in fa)
        res["portable_identical" if same else "portable_differ"].append(key)
    return res


def rmtree(path: Path):
    def make_writable(func, p, _):
        os.chmod(p, stat.S_IWRITE)  # git marks pack files read-only on Windows
        func(p)
    shutil.rmtree(path, onexc=make_writable)


# --- harness -------------------------------------------------------------------

def sh(*argv, cwd=None, env=None) -> str:
    r = subprocess.run([str(a) for a in argv], cwd=cwd, env=env, text=True,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if r.returncode != 0:
        raise SystemExit(f"command failed ({r.returncode}): {' '.join(map(str, argv))}\n{r.stdout[-4000:]}")
    return r.stdout


def find_toolchain_bin(arg: str | None) -> Path:
    if arg:
        return Path(arg).resolve()
    if shutil.which("rustup"):
        return Path(sh("rustup", "which", "rustc").strip()).parent
    rustc = shutil.which("rustc")
    if not rustc:
        raise SystemExit("no rustc found; pass --toolchain-bin")
    return Path(rustc).resolve().parent


@dataclass
class Project:
    name: str
    repo: str
    rev: str
    old_rev: str
    leaf: str
    core: str
    install: str | None = None
    features: str | None = None  # passed as --features to build/check/clippy/test
    env: dict | None = None  # extra environment for every cargo command


@dataclass
class Bench:
    root: Path
    run_id: str
    toolchain_bin: Path
    variant: str
    cargo: Path
    variant_env: dict
    project: Project
    out: object
    keep: bool
    min_free_gb: float
    jobs: int | None
    worktrees: int
    repeat_index: int = 0
    through_proxy: bool = False
    work: Path = field(init=False)
    logs: Path = field(init=False)

    def __post_init__(self):
        self.work = self.root / "work" / self.run_id
        self.logs = self.root / "results" / f"{self.run_id}-logs"

    # environment ------------------------------------------------------------
    def env(self, cargo_home: Path) -> dict[str, str]:
        drop = ("CARGO", "RUSTC", "RUSTDOC", "RUSTFLAGS", "RUSTDOCFLAGS", "RUSTUP_TOOLCHAIN", "MISE_")
        env = {k: v for k, v in os.environ.items() if not k.upper().startswith(drop)}
        env.update(
            CARGO_HOME=str(cargo_home),
            RUSTC=str(self.toolchain_bin / f"rustc{EXE}"),
            RUSTDOC=str(self.toolchain_bin / f"rustdoc{EXE}"),
            PATH=f"{self.toolchain_bin}{os.pathsep}{os.environ['PATH']}",
            CARGO_TERM_COLOR="never",
            CARGO_TERM_PROGRESS_WHEN="never",
        )
        if self.through_proxy:
            # Like a user whose `rustc` on PATH is rustup's proxy: leave RUSTC
            # and RUSTDOC unset so that Cargo finds the proxies (the default
            # toolchain is the one `toolchain_bin` belongs to).
            # Prefer rustup's own directory: `which` may find a version manager's shim.
            cargo_bin = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo") / "bin"
            proxy = str(cargo_bin / f"rustup{EXE}") if (cargo_bin / f"rustup{EXE}").exists() else shutil.which("rustup")
            if not proxy:
                raise SystemExit("--through-proxy needs rustup on PATH")
            for var in ("RUSTC", "RUSTDOC"):
                del env[var]
            env["PATH"] = f"{Path(proxy).parent}{os.pathsep}{os.environ['PATH']}"
        if self.jobs:
            env["CARGO_BUILD_JOBS"] = str(self.jobs)
        env.update(self.project.env or {})
        env.update(self.variant_env)
        return env

    def warm_home(self) -> Path:
        """A CARGO_HOME whose registry is fetched before measuring (shared across runs)."""
        home = self.root / "homes" / self.variant
        home.mkdir(parents=True, exist_ok=True)
        return home

    # checkouts --------------------------------------------------------------
    def mirror(self) -> Path:
        m = self.root / "mirrors" / f"{self.project.name}.git"
        if not m.exists() and self.project.repo.startswith("local:"):
            # A small project kept in this repository (`local:<dir>` relative
            # to fork/bench), committed once into a mirror.
            src = HERE / self.project.repo.removeprefix("local:")
            tmp = self.root / "mirrors" / f"{self.project.name}.tmp"
            if tmp.exists():
                rmtree(tmp)
            shutil.copytree(src, tmp)
            sh("git", "init", "-q", tmp)
            sh("git", "-C", tmp, "add", "-A")
            sh("git", "-C", tmp, "-c", "user.name=bench", "-c", "user.email=bench@localhost",
               "commit", "-q", "-m", "bench project")
            sh("git", "clone", "-q", "--bare", tmp, m)
            rmtree(tmp)
        if not m.exists():
            print(f"  mirroring {self.project.repo}", file=sys.stderr)
            sh("git", "clone", "-q", "--bare", self.project.repo, m)
        return m

    def checkout(self, dest: Path, rev: str | None = None) -> Path:
        dest.parent.mkdir(parents=True, exist_ok=True)
        sh("git", "clone", "-q", "--shared", "--no-checkout", self.mirror(), dest)
        sh("git", "-C", dest, "checkout", "-q", "--detach", rev or self.project.rev)
        return dest

    def prefetch(self, checkout: Path, home: Path):
        sh(self.cargo, "fetch", cwd=checkout, env=self.env(home))

    # measurement ------------------------------------------------------------
    def cargo_cmd(self, scenario: str, label: str, args: list[str], cwd: Path) -> dict:
        logdir = self.logs / f"{self.project.name}-{self.variant}-{scenario}-{self.repeat_index}"
        logdir.mkdir(parents=True, exist_ok=True)
        if self.project.features and args and args[0] in ("build", "check", "clippy", "test"):
            args = [*args, "--features", self.project.features]
        return {"label": label, "argv": [str(self.cargo), *args], "cwd": str(cwd), "log": str(logdir / f"{label}.log")}

    def step(self, scenario: str, step: str, cmds: list[dict], home: Path, disk: list[Path] = (),
             objcache_log: Path | None = None):
        free = shutil.disk_usage(self.work).free / 2**30
        if free < self.min_free_gb:
            raise SystemExit(f"only {free:.1f} GiB free under {self.work}; stopping (see --min-free-gb)")
        env = self.env(home)
        if objcache_log:
            # The fork's native-object-cache logs one line per compiler call.
            objcache_log.unlink(missing_ok=True)
            env["CARGO_FORK_OBJCACHE_LOG"] = str(objcache_log)
        r = subprocess.run([sys.executable, "-I", __file__, "_exec", json.dumps({"cmds": cmds})],
                           env=env, text=True, capture_output=True)
        if r.returncode != 0:
            raise SystemExit(f"step runner failed: {r.stderr}")
        res = json.loads(r.stdout)
        rec = {"type": "step", "project": self.project.name, "variant": self.variant, "os": sys.platform,
               "scenario": scenario, "step": step, "repeat": self.repeat_index, **res,
               "disk": disk_usage(list(disk)) if disk else None}
        if objcache_log:
            counts: dict[str, int] = {}
            if objcache_log.exists():
                for line in objcache_log.read_text(errors="replace").splitlines():
                    outcome, _, detail = line.partition("\t")
                    key = "stored" if detail.startswith("stored") else outcome
                    counts[key] = counts.get(key, 0) + 1
            rec["objcache"] = counts
        self.out.write(json.dumps(rec) + "\n")
        self.out.flush()
        failed = [c for c in res["cmds"] if c["exit"] != 0]
        written = (res.get("write_bytes") or 0) / 2**20
        cpu = res.get("user_s", 0) + res.get("sys_s", 0)
        print(f"  {scenario:<18} {step:<26} {res['wall_s']:>8.2f}s  cpu {cpu:>8.1f}s"
              f"  rss {res.get('maxrss_bytes', 0) / 2**20:>6.0f}M  written {written:>8.0f}M"
              f"{'  objcache ' + json.dumps(rec['objcache']) if rec.get('objcache') else ''}"
              f"{'  FAILED ' + ','.join(c['label'] for c in failed) if failed else ''}", file=sys.stderr)
        for c in failed:
            log = next(x["log"] for x in cmds if x["label"] == c["label"])
            print(Path(log).read_text(errors="replace")[-3000:], file=sys.stderr)
        return rec

    def cleanup(self, path: Path):
        if not self.keep and path.exists():
            rmtree(path)

    # scenarios --------------------------------------------------------------
    def scenario_dir(self, name: str) -> Path:
        d = self.work / f"{self.project.name}-{self.variant}-{name}-{self.repeat_index}"
        if d.exists():
            rmtree(d)
        d.mkdir(parents=True)
        return d

    def edit(self, checkout: Path, rel: str) -> bytes:
        f = checkout / rel
        original = f.read_bytes()
        f.write_bytes(original + EDIT_MARKER.encode())
        return original

    def run_cold(self):
        d = self.scenario_dir("cold")
        home = d / "cargo-home"
        src = self.checkout(d / "src")
        self.step("cold", "fetch", [self.cargo_cmd("cold", "fetch", ["fetch"], src)], home, [home])
        self.step("cold", "build", [self.cargo_cmd("cold", "build", ["build", "--offline"], src)], home,
                  [src / "target", home])
        self.cleanup(d)

    def run_warm(self):
        d = self.scenario_dir("warm")
        home = self.warm_home()
        src = self.checkout(d / "src")
        self.prefetch(src, home)
        tgt = src / "target"
        cmd = lambda label, *args: [self.cargo_cmd("warm", label, list(args), src)]
        self.step("warm", "build (empty target)", cmd("build", "build"), home, [tgt])
        self.step("warm", "no-op build", cmd("noop", "build"), home)
        for kind in ("leaf", "core"):
            original = self.edit(src, getattr(self.project, kind))
            self.step("warm", f"edit {kind}", cmd(f"edit-{kind}", "build"), home)
            (src / getattr(self.project, kind)).write_bytes(original)
            self.step("warm", f"undo {kind} edit", cmd(f"undo-{kind}", "build"), home)
        self.step("warm", "check after build", cmd("check", "check"), home)
        self.step("warm", "clippy after build", cmd("clippy", "clippy"), home)
        self.step("warm", "test --no-run", cmd("test", "test", "--no-run"), home, [tgt])
        self.cleanup(d)

    def run_cross_command(self):
        """The commands people and agents mix in one workspace, one after another.

        Each step runs after all the previous ones in the same target dir, so it
        shows what a command compiles that an earlier, different command already
        compiled (or invalidated). The RA-like step is rust-analyzer's flycheck
        without `--workspace` (some workspaces have members that need nightly).
        """
        d = self.scenario_dir("cross-command")
        home = self.warm_home()
        src = self.checkout(d / "src")
        self.prefetch(src, home)
        tgt = src / "target"
        sc = "cross-command"
        cmd = lambda label, *args: [self.cargo_cmd(sc, label, list(args), src)]
        self.step(sc, "build (empty target)", cmd("build", "build"), home, [tgt])
        self.step(sc, "check after build", cmd("check", "check"), home, [tgt])
        self.step(sc, "clippy after check", cmd("clippy", "clippy"), home)
        self.step(sc, "check after clippy", cmd("check-2", "check"), home)
        self.step(sc, "doc --no-deps", cmd("doc", "doc", "--no-deps"), home)
        self.step(sc, "test --no-run", cmd("test", "test", "--no-run"), home, [tgt])
        self.step(sc, "RA-like check after test",
                  cmd("ra", "check", "--all-targets", "--message-format=json"), home, [tgt])
        self.edit(src, self.project.leaf)
        self.step(sc, "edit leaf, build", cmd("edit-build", "build"), home)
        self.step(sc, "check after edit+build", cmd("edit-check", "check"), home)
        self.edit(src, self.project.leaf)
        self.step(sc, "edit leaf, check", cmd("edit2-check", "check"), home)
        self.step(sc, "build after edit+check", cmd("edit2-build", "build"), home)
        self.step(sc, "check after that build", cmd("edit2-check2", "check"), home, [tgt])
        self.cleanup(d)

    def run_edit_patterns(self):
        """Realistic single edits to a crate most of the workspace depends on.

        For each pattern: check, then build, with the edit (each pattern starts
        from a checked and built base, unmeasured). `compiled` in the records counts the packages
        Cargo compiled, which is what `early-cutoff` reduces.
        """
        d = self.scenario_dir("edit-patterns")
        home = self.warm_home()
        src = self.checkout(d / "src")
        self.prefetch(src, home)
        sc = "edit-patterns"
        core = src / self.project.core
        original = core.read_text()
        cmd = lambda label, *args: [self.cargo_cmd(sc, label, list(args), src)]
        for i, (name, setup, edit) in enumerate(EDIT_PATTERNS):
            base = original + setup
            core.write_text(base)
            # `check` first, so that `cross-command-reuse` (check after build
            # uses the build units) doesn't hide what `check` compiles.
            for command in ("check", "build"):
                sh(self.cargo, command, cwd=src, env=self.env(home))
            edited = edit(base)
            assert edited != base, name
            core.write_text(edited)
            for command in ("check", "build"):
                self.step(sc, f"{name}: {command}", cmd(f"p{i}-{command}", command), home)
            core.write_text(base)
        core.write_text(original)
        self.cleanup(d)

    def run_identity(self):
        """Build without incremental (whose output is not reproducible) and hash every artifact.

        Compare the manifests of two variants to check that a change keeps compiled output identical.
        Absolute paths end up in artifacts (debuginfo, registry source paths), so every variant
        builds at the same checkout path with the same CARGO_HOME.
        """
        d = self.work / f"{self.project.name}-identity"
        if d.exists():
            rmtree(d)
        home = self.root / "homes" / "identity"
        home.mkdir(parents=True, exist_ok=True)
        src = self.checkout(d / "src")
        self.prefetch(src, home)
        self.step("identity", "build --all-targets", [self.cargo_cmd(
            "identity", "build", ["build", "--all-targets", "--config", "build.incremental=false"], src)], home)
        manifest = artifact_manifest(src / "target")
        path = self.root / "results" / f"{self.run_id}-{self.project.name}-{self.variant}-manifest.json"
        path.write_text(json.dumps(manifest, indent=1))
        rmtree(d)  # the next variant needs this exact path

    def run_paths(self):
        """Build one commit at two paths of different lengths and compare the units.

        The second build has seeding off, so it compiles everything itself.
        Every unit the fork calls portable (names neither checkout) must be
        byte-identical; see `path_independence`.
        """
        d = self.scenario_dir("paths")
        home = self.warm_home()
        a = self.checkout(d / "a")
        b = self.checkout(d / "a-checkout-at-a-longer-path" / "b")
        self.prefetch(a, home)
        args = ["build", "--config", "build.incremental=false"]
        self.step("paths", "build at path a", [self.cargo_cmd("paths", "build-a", args, a)], home)
        self.step("paths", "build at path b", [self.cargo_cmd(
            "paths", "build-b", [*args, "--config", 'fork.disable=["shared-store"]'], b)], home)
        res = path_independence(a, b)
        summary = {k: len(v) for k, v in res.items()}
        rec = {"type": "paths", "project": self.project.name, "variant": self.variant, "os": sys.platform,
               "repeat": self.repeat_index, **summary, "portable_differ_units": res["portable_differ"],
               "not_portable_units": res["not_portable"], "only_a_units": res["only_a"]}
        self.out.write(json.dumps(rec) + "\n")
        self.out.flush()
        verdict = "FAILED" if res["portable_differ"] else "ok"
        print(f"  {'paths':<18} {'path independence':<26} {verdict}: "
              f"{summary['portable_identical']} portable units identical, "
              f"{summary['portable_differ']} portable but different, "
              f"{summary['not_portable']} name their checkout, "
              f"{summary['not_portable_via_dep']} depend on one that does, "
              f"{summary['only_a']} only at a (path-dependent hash)", file=sys.stderr)
        for k in res["portable_differ"][:20]:
            print(f"    portable but different: {k}", file=sys.stderr)
        self.cleanup(d)

    def run_branch(self):
        d = self.scenario_dir("branch")
        home = self.warm_home()
        src = self.checkout(d / "src")
        for rev in (self.project.old_rev, self.project.rev):
            sh("git", "-C", src, "checkout", "-q", "--detach", rev)
            self.prefetch(src, home)
        cmd = lambda label: [self.cargo_cmd("branch", label, ["build"], src)]
        self.step("branch", "build", cmd("build"), home)
        sh("git", "-C", src, "checkout", "-q", "--detach", self.project.old_rev)
        self.step("branch", "switch to old rev", cmd("switch-old"), home)
        sh("git", "-C", src, "checkout", "-q", "--detach", self.project.rev)
        self.step("branch", "switch back", cmd("switch-back"), home, [src / "target"])
        self.cleanup(d)

    def run_concurrent(self):
        d = self.scenario_dir("concurrent")
        home = self.warm_home()
        src = self.checkout(d / "src")
        self.prefetch(src, home)

        def all_at_once(tag):
            return [self.cargo_cmd("concurrent", f"{tag}-{name}", args, src) for name, args in
                    (("build", ["build"]), ("check", ["check"]), ("clippy", ["clippy"]),
                     ("test", ["test", "--no-run"]))]

        self.step("concurrent", "build+check+clippy+test", all_at_once("cold"), home, [src / "target"])
        self.edit(src, self.project.leaf)
        self.step("concurrent", "same, after leaf edit", all_at_once("edit"), home)
        self.cleanup(d)

    def worktree_set(self, d: Path) -> list[Path]:
        primary = self.checkout(d / "wt0")
        trees = [primary]
        for i in range(1, self.worktrees):
            wt = d / f"wt{i}"
            sh("git", "-C", primary, "worktree", "add", "-q", "--detach", wt, self.project.rev)
            trees.append(wt)
        return trees

    def run_worktrees(self):
        d = self.scenario_dir("worktrees")
        home = self.warm_home()
        trees = self.worktree_set(d)
        self.prefetch(trees[0], home)
        targets = [t / "target" for t in trees]
        for i, wt in enumerate(trees):
            self.step("worktrees", f"build worktree {i + 1}/{len(trees)}",
                      [self.cargo_cmd("worktrees", f"build-wt{i}", ["build"], wt)], home, targets)
        for wt in trees:
            self.edit(wt, self.project.leaf)
        self.step("worktrees", f"check {len(trees)} at once after edit",
                  [self.cargo_cmd("worktrees", f"check-wt{i}", ["check"], wt) for i, wt in enumerate(trees)],
                  home, targets)
        self.cleanup(d)

    def run_worktrees_parallel(self):
        d = self.scenario_dir("worktrees-parallel")
        home = self.warm_home()
        trees = self.worktree_set(d)
        self.prefetch(trees[0], home)
        self.step("worktrees-parallel", f"build {len(trees)} at once",
                  [self.cargo_cmd("worktrees-parallel", f"build-wt{i}", ["build"], wt) for i, wt in enumerate(trees)],
                  home, [t / "target" for t in trees])
        self.cleanup(d)

    def run_objcache(self):
        """Build scripts' C compiles after one build: a new clone, target dir and worktree.

        Starts with an empty native object cache (`$CARGO_HOME/.fork/objcache`).
        Each step records the cache's hits and misses (`objcache` in the record).
        """
        d = self.scenario_dir("objcache")
        home = self.warm_home()
        cache = home / ".fork" / "objcache"
        if cache.exists():
            rmtree(cache)
        a = self.checkout(d / "a")
        self.prefetch(a, home)
        logs = self.logs / f"{self.project.name}-{self.variant}-objcache-{self.repeat_index}"

        def build(label, step, cwd, disk, *extra):
            self.step("objcache", step, [self.cargo_cmd("objcache", label, ["build", *extra], cwd)], home, [disk],
                      objcache_log=logs / f"objcache-{label}.log")

        build("build-a", "build (empty cache)", a, a / "target")
        b = self.checkout(d / "b")
        build("build-b", "new clone (warm cache)", b, b / "target")
        build("build-t2", "new target dir (warm cache)", a, d / "t2", "--target-dir", str(d / "t2"))
        wt = d / "wt"
        sh("git", "-C", a, "worktree", "add", "-q", "--detach", wt, self.project.rev)
        build("build-wt", "new worktree (warm cache)", wt, wt / "target")
        self.cleanup(d)

    def run_install(self):
        if not self.project.install:
            print(f"  install: no `install` crate configured for {self.project.name}; skipping", file=sys.stderr)
            return
        d = self.scenario_dir("install")
        home, prefix = d / "cargo-home", d / "prefix"
        args = ["install", "--locked", "--root", str(prefix), self.project.install]
        self.step("install", "cold install", [self.cargo_cmd("install", "install", args, d)], home, [home, prefix])
        self.step("install", "reinstall (--force)", [self.cargo_cmd("install", "reinstall", [*args, "--force"], d)],
                  home, [home, prefix])
        self.cleanup(d)


# `edit-patterns`: edits to the project's `core` file, as (name, setup, edit).
# `setup` is appended before the baseline build (so the edited item exists);
# `edit` maps the file's text to the edited text. Items are appended at the
# end of the file, so body edits there move no other item's span.
EDIT_PATTERNS = [
    ("comment at EOF", "", lambda t: t + "\n// cargo-fork-bench: comment\n"),
    ("comment at top", "", lambda t: "// cargo-fork-bench: comment\n" + t),
    ("private body, same length",
     "\n#[allow(dead_code)]\nfn cargo_fork_bench_private() -> u32 { 1 }\n",
     lambda t: t.replace("fn cargo_fork_bench_private() -> u32 { 1 }", "fn cargo_fork_bench_private() -> u32 { 2 }")),
    ("private body, longer",
     "\n#[allow(dead_code)]\nfn cargo_fork_bench_private() -> u32 { 1 }\n",
     lambda t: t.replace("fn cargo_fork_bench_private() -> u32 { 1 }", "fn cargo_fork_bench_private() -> u32 { 1 + 1 }")),
    ("private item added", "",
     lambda t: t + "\n#[allow(dead_code)]\nfn cargo_fork_bench_added() -> u32 { 3 }\n"),
    ("generic body",
     "\n#[doc(hidden)]\npub fn cargo_fork_bench_generic<T: Into<u64>>(t: T) -> u64 { t.into() + 1 }\n",
     lambda t: t.replace("t.into() + 1 }", "t.into() + 2 }")),
    ("pub signature",
     "\n#[doc(hidden)]\npub fn cargo_fork_bench_pub(x: u32) -> u32 { x }\n",
     lambda t: t.replace("cargo_fork_bench_pub(x: u32) -> u32", "cargo_fork_bench_pub(x: u64) -> u64")),
]


def load_projects() -> dict[str, Project]:
    data = tomllib.loads((HERE / "projects.toml").read_text())
    return {name: Project(name=name, **cfg) for name, cfg in data.items()}


def environment_record(toolchain_bin: Path, variants: dict[str, Path], variant_env: dict, root: Path) -> dict:
    cpu = platform.processor()
    if Path("/proc/cpuinfo").exists():
        cpu = next((l.split(":", 1)[1].strip() for l in Path("/proc/cpuinfo").read_text().splitlines()
                    if l.startswith("model name")), cpu)
    elif sys.platform == "darwin":
        cpu = subprocess.run(["sysctl", "-n", "machdep.cpu.brand_string"], text=True, capture_output=True).stdout.strip()
    return {
        "type": "env", "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "os": sys.platform,
        "platform": platform.platform(), "cpu": cpu, "cpus": os.cpu_count(),
        "runner": os.environ.get("RUNNER_NAME"), "fs": fs_type(root),
        "rustc": sh(toolchain_bin / f"rustc{EXE}", "-vV").strip(),
        "cargo": {k: sh(v, "-V").strip() for k, v in variants.items()},
        "variant_env": variant_env,
    }


def cmd_run(args):
    projects = load_projects()
    root = args.root.resolve()
    toolchain_bin = find_toolchain_bin(args.toolchain_bin)
    variants = {} if args.no_stock else {"stock": toolchain_bin / f"cargo{EXE}"}
    for v in args.cargo:
        label, _, path = v.partition("=")
        variants[label] = Path(path).resolve()
    variant_env: dict[str, dict[str, str]] = {}
    for v in args.variant_env:
        label, _, kv = v.partition(":")
        key, _, value = kv.partition("=")
        if label not in variants or not key:
            raise SystemExit(f"--variant-env {v!r}: expected LABEL:KEY=VALUE for a known --cargo label")
        variant_env.setdefault(label, {})[key] = value
    scenarios = SCENARIOS if args.scenarios == "all" else args.scenarios.split(",")
    unknown = set(scenarios) - set(SCENARIOS)
    if unknown:
        raise SystemExit(f"unknown scenarios: {', '.join(sorted(unknown))} (have: {', '.join(SCENARIOS)})")
    run_id = args.run_id or time.strftime("%Y%m%d-%H%M%S")
    (root / "results").mkdir(parents=True, exist_ok=True)
    (root / "work" / run_id).mkdir(parents=True, exist_ok=True)
    results = root / "results" / f"{run_id}.jsonl"
    with results.open("w") as out:
        out.write(json.dumps(environment_record(toolchain_bin, variants, variant_env, root)) + "\n")
        for pname in args.projects.split(","):
            for rep in range(args.repeat):
                for label, cargo in variants.items():  # interleave variants so drift hits both
                    print(f"{pname} / {label} (repeat {rep + 1}/{args.repeat})", file=sys.stderr)
                    b = Bench(root=root, run_id=run_id, toolchain_bin=toolchain_bin, variant=label, cargo=cargo,
                              variant_env=variant_env.get(label, {}),
                              project=projects[pname], out=out, keep=args.keep, min_free_gb=args.min_free_gb,
                              jobs=args.jobs, worktrees=args.worktrees, repeat_index=rep,
                              through_proxy=args.through_proxy)
                    for s in scenarios:
                        getattr(b, "run_" + s.replace("-", "_"))()
    print(f"results: {results}", file=sys.stderr)


def cmd_report(args):
    steps: dict[tuple, dict[str, list[dict]]] = {}
    variants: list[str] = []
    for path in args.results:
        for line in Path(path).read_text().splitlines():
            rec = json.loads(line)
            if rec["type"] != "step":
                continue
            key = (rec.get("os", "?"), rec["project"], rec["scenario"], rec["step"])
            steps.setdefault(key, {}).setdefault(rec["variant"], []).append(rec)
            if rec["variant"] not in variants:
                variants.append(rec["variant"])

    def med(recs, f):
        vals = [v for v in map(f, recs) if v is not None]
        return statistics.median(vals) if vals else None

    def size(n):
        return "-" if n is None else f"{n / 2**30:.2f}G" if n >= 2**30 else f"{n / 2**20:.0f}M"

    def secs(n):
        return "-" if n is None else f"{n:.2f}s"

    md = args.markdown
    cols = ["wall", "cpu", "peak mem", "written", "disk", "lock waits", "compiled"]
    header = ["os", "project", "scenario", "step"] + [f"{v} {c}" for v in variants for c in cols]
    rows = []
    for (os_, proj, scen, step), by_variant in steps.items():
        row = [os_, proj, scen, step]
        for v in variants:
            recs = by_variant.get(v)
            if not recs:
                row += ["-"] * len(cols)
                continue
            failed = any(c["exit"] for r in recs for c in r["cmds"])
            row += [secs(med(recs, lambda r: r["wall_s"])) + (" FAILED" if failed else ""),
                    secs(med(recs, lambda r: r.get("user_s", 0) + r.get("sys_s", 0))),
                    size(med(recs, lambda r: r.get("maxrss_bytes"))),
                    size(med(recs, lambda r: r.get("write_bytes"))),
                    size(med(recs, lambda r: (r["disk"] or {}).get("total"))),
                    str(max(sum(c["lock_waits"] for c in r["cmds"]) for r in recs)),
                    str(max(sum(c.get("compiled", 0) for c in r["cmds"]) for r in recs))]
        rows.append(row)
    if md:
        print("| " + " | ".join(header) + " |")
        print("|" + "---|" * len(header))
        for row in rows:
            print("| " + " | ".join(row) + " |")
        return
    widths = [max(len(str(x)) for x in col) for col in zip(header, *rows)]
    for row in [header, ["-" * w for w in widths], *rows]:
        print("  ".join(str(x).ljust(w) if i < 4 else str(x).rjust(w) for i, (x, w) in enumerate(zip(row, widths))))


def cmd_identity(args):
    """Compare artifact manifests from the `identity` scenario; exit 1 if any artifact differs."""
    a, b = (json.loads(Path(m).read_text()) for m in (args.a, args.b))
    noise: set[str] = set()
    if args.noise:
        # Artifacts that differ between two builds by the same cargo (e.g. MSVC link.exe
        # output embeds timestamps and PDB GUIDs) can't be compared.
        n1, n2 = (json.loads(Path(m).read_text()) for m in args.noise)
        noise = {k for k in n1.keys() | n2.keys() if n1.get(k) != n2.get(k)}
    only_a, only_b = sorted(a.keys() - b.keys()), sorted(b.keys() - a.keys())
    differ = sorted(k for k in a.keys() & b.keys() if a[k] != b[k] and k not in noise)
    skipped = len(noise & a.keys() & b.keys())
    same = len(a.keys() & b.keys()) - len(differ) - skipped
    print(f"{same} identical, {len(differ)} differ, {len(only_a)} only in {Path(args.a).name}, "
          f"{len(only_b)} only in {Path(args.b).name}"
          + (f", {skipped} skipped (not reproducible even with the same cargo)" if args.noise else ""))
    for k in sorted(noise)[:20]:
        print(f"  not reproducible: {k}")
    for title, items in (("differ", differ), ("only in first", only_a), ("only in second", only_b)):
        for k in items[:50]:
            print(f"  {title}: {k}")
    sys.exit(1 if differ or only_a or only_b else 0)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "_exec":
        print(json.dumps(exec_step(json.loads(sys.argv[2]))))
        return
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    run = sub.add_parser("run", help="run scenarios")
    run.add_argument("-p", "--projects", default="ripgrep", help="comma-separated names from projects.toml")
    run.add_argument("-s", "--scenarios", default="cold,warm", help=f"comma-separated, or all: {','.join(SCENARIOS)}")
    run.add_argument("--cargo", action="append", default=[], metavar="LABEL=PATH",
                     help="extra cargo binary to compare against the toolchain's (repeatable)")
    run.add_argument("--variant-env", action="append", default=[], metavar="LABEL:KEY=VALUE",
                     help="environment variable for one variant, e.g. fork-stock:CARGO_FORK_MODE=stock")
    run.add_argument("--toolchain-bin", help="directory with rustc/rustdoc/cargo-clippy (default: rustup's)")
    run.add_argument("--through-proxy", action="store_true",
                     help="leave RUSTC/RUSTDOC unset and put rustup's proxies first on PATH, so cargo "
                          "pays (or, with the fork's fast-rustc, skips) the proxy cost on every rustc call")
    run.add_argument("--root", type=Path, default=DEFAULT_ROOT, help=f"work and results directory ({DEFAULT_ROOT})")
    run.add_argument("--run-id", help="name for the results file (default: a timestamp)")
    run.add_argument("--repeat", type=int, default=1)
    run.add_argument("--no-stock", action="store_true",
                     help="don't run the toolchain's own cargo (compare --cargo variants only)")
    run.add_argument("--worktrees", type=int, default=4, help="worktree count for the worktree scenarios")
    run.add_argument("--jobs", type=int, help="CARGO_BUILD_JOBS (default: cargo's)")
    run.add_argument("--keep", action="store_true", help="keep checkouts and targets after each scenario")
    run.add_argument("--min-free-gb", type=float, default=8.0, help="stop before a step when free space is lower")
    run.set_defaults(func=cmd_run)
    rep = sub.add_parser("report", help="summarize results files (medians across repeats)")
    rep.add_argument("results", nargs="+")
    rep.add_argument("--markdown", action="store_true", help="print a Markdown table")
    rep.set_defaults(func=cmd_report)
    ident = sub.add_parser("identity", help="compare two artifact manifests from the identity scenario")
    ident.add_argument("a")
    ident.add_argument("b")
    ident.add_argument("--noise", nargs=2, metavar="MANIFEST",
                       help="two manifests from the same cargo; artifacts differing between them are skipped")
    ident.set_defaults(func=cmd_identity)
    args = ap.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
