#!/usr/bin/env python3
"""Compares cargo binaries where people wait for them. Finishes in about a minute per cargo.

    python -I fork/bench/bench.py official=path/to/cargo fork=path/to/other/cargo

`CARGO_BENCH_PROJECT=large` uses a project with many more dependencies, which takes longer.

Every cargo gets its own CARGO_HOME, checkouts of `project/`, and the same rustc. A `git worktree`
is a checkout like any other to cargo. "Other project" has another name and fewer dependencies. Only the
steps are timed, not the downloads. Uses only the standard library.
"""

import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = Path(os.environ.get("CARGO_BENCH_ROOT", HERE.parents[1] / "target" / "fork-bench"))
PROJECT = os.environ.get("CARGO_BENCH_PROJECT", "project")
# (name, checkout, arguments); order matters, as later steps build on earlier ones.
STEPS = [
    ("cold build", "a", ["build"]),
    ("no-op build", "a", ["build"]),
    ("check after build", "a", ["check"]),
    ("2nd checkout: build", "b", ["build"]),
    ("2nd checkout: check", "b", ["check"]),
    ("clean, then build", "a", ["build"]),
    ("edit, then build", "a", ["build"]),
    ("other project: build", "other", ["build"]),
    # Commands separated by "+" are started at the same time.
    ("build+check+test", "c", ["build", "+", "check", "+", "test"]),
]


class Accounting:
    """CPU seconds and written bytes of every process started after `start()`."""

    def start(self): ...

    def finish(self) -> tuple:
        return 0, 0


class UnixAccounting(Accounting):
    @staticmethod
    def written() -> int:
        if sys.platform == "darwin":
            out = subprocess.run(["ioreg", "-c", "IOBlockStorageDriver", "-r", "-w0", "-d1"],
                                 text=True, capture_output=True).stdout
            return sum(map(int, re.findall(r'"Bytes \(Write\)"=(\d+)', out)))
        return int(re.search(r"^write_bytes: (\d+)", Path("/proc/self/io").read_text(), re.M).group(1))

    def start(self):
        self.before = self.written()

    def finish(self):
        import resource
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        return usage.ru_utime + usage.ru_stime, self.written() - self.before


class WindowsAccounting(Accounting):
    """Put this process in a job object; every process it starts joins the job."""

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

        query = self.k32.QueryInformationJobObject
        query.argtypes = [wt.HANDLE, ct.c_int, ct.c_void_p, wt.DWORD, ct.c_void_p]
        acct = BasicAndIo()
        query(self.job, 8, ct.byref(acct), ct.sizeof(acct), None)  # JobObjectBasicAndIoAccountingInformation
        return (acct.Basic.TotalUserTime + acct.Basic.TotalKernelTime) / 1e7, acct.Io.WriteBytes


def accounting() -> Accounting:
    if sys.platform.startswith("linux") or sys.platform == "darwin":
        return UnixAccounting()
    if sys.platform == "win32":
        return WindowsAccounting()
    return Accounting()


def step():
    """Runs in a process of its own, so that it can account for everything it starts."""
    acct = accounting()
    acct.start()
    start = time.perf_counter()
    cargo, *args = sys.argv[2:]
    commands = [command.split("\0") for command in "\0".join(args).split("\0+\0")]
    running = [subprocess.Popen([cargo, *command, "--offline"]) for command in commands]
    code = max(abs(process.wait()) for process in running)
    wall = time.perf_counter() - start
    cpu, written = acct.finish()
    print(f"BENCH {wall} {cpu} {written}")
    sys.exit(code)


def measure(cargo: str, args: list, cwd: Path, env: dict) -> tuple:
    """Runs cargo, and returns wall and CPU seconds, and written megabytes."""
    out = subprocess.run([sys.executable, "-I", __file__, "--step", cargo, *args], cwd=cwd, env=env,
                         text=True, capture_output=True, encoding="utf-8", errors="replace")
    found = re.search(r"BENCH (\S+) (\S+) (\S+)", out.stdout)
    if out.returncode or not found:
        raise RuntimeError(out.stderr[-3000:])
    wall, cpu, written = map(float, found.groups())
    return wall, cpu, written / 1e6


def rustc() -> str:
    """The real compiler, so that rustup isn't part of what is measured."""
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    return str(Path(sysroot) / "bin" / ("rustc.exe" if os.name == "nt" else "rustc"))


def clean_env(**extra: str) -> dict:
    """The environment without settings for cargo and rustc."""
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("CARGO", "RUST")) or k == "RUSTUP_HOME"}
    return env | extra


def make_other_project(root: Path):
    manifest = root / "Cargo.toml"
    text = manifest.read_text().replace("bench-project", "other-project")
    manifest.write_text(text.replace('thiserror = "2"\n', ""))
    (root / "src" / "main.rs").write_text("""use serde::Serialize;

#[derive(Serialize)]
struct Point(i32, i32);

fn main() -> anyhow::Result<()> {
    println!("{}", serde_json::to_string(&Point(1, 2))?);
    Ok(())
}
""")


def bench(name: str, cargo: str, compiler: str) -> dict:
    root = ROOT / name
    if root.exists():
        shutil.rmtree(root)
    for checkout in ["a", "b", "c", "other"]:
        shutil.copytree(HERE / PROJECT, root / checkout, ignore=shutil.ignore_patterns("target"))
    make_other_project(root / "other")
    env = clean_env(CARGO_HOME=str(root / "home"), RUSTC=compiler)
    subprocess.run([cargo, "fetch", "--locked", "-q"], cwd=root / "a", env=env, check=True)

    results = {}
    for title, checkout, args in STEPS:
        cwd = root / checkout
        if title.startswith("clean"):
            shutil.rmtree(cwd / "target")
        if title.startswith("edit"):
            main = cwd / "src" / "main.rs"
            main.write_text(main.read_text() + "\n// edited\n")
        try:
            wall, cpu, written = measure(cargo, args, cwd, env)
        except RuntimeError as error:
            sys.exit(f"{name}: `{title}` failed:\n{error}")
        results[title] = (wall, cpu)
        print(f"{name:<10}{title:<22}{wall:>8.2f}{cpu:>8.1f}{written:>12.0f}", flush=True)
    exe = root / "b" / "target" / "debug" / ("bench-project.exe" if os.name == "nt" else "bench-project")
    output = subprocess.check_output([exe], text=True)
    results["output"] = (exe.stat().st_size, output)
    return results


def main():
    compiler = rustc()
    cargos = [arg.partition("=")[::2] for arg in sys.argv[1:]]
    if not cargos:
        sys.exit(__doc__)
    print(f"{'cargo':<10}{'step':<22}{'wall s':>8}{'CPU s':>8}{'written MB':>12}", flush=True)
    all_results = {name: bench(name, str(Path(path).resolve()), compiler) for name, path in cargos}
    (base, base_results), *others = all_results.items()
    for name, results in others:
        print(f"\n{name} compared to {base} (wall, CPU):")
        for title, _, _ in STEPS:
            ratios = [old / max(new, 0.001) for old, new in zip(base_results[title], results[title])]
            print(f"  {title:<22}{ratios[0]:>6.1f}x{ratios[1]:>6.1f}x")
    for name, results in all_results.items():
        size, output = results["output"]
        print(f"program built by {name}: {size} bytes, printed {output.strip()!r}")


if __name__ == "__main__":
    step() if sys.argv[1:2] == ["--step"] else main()
