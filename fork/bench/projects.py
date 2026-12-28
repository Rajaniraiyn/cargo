#!/usr/bin/env python3
"""Compares cargo binaries on well-known projects, and writes projects.json for chart.py.

    python -I fork/bench/projects.py official=path/to/cargo fork=path/to/other/cargo [PROJECT...]

Needs git, about 20 GB of disk space, and some minutes per project. Nothing is taken from earlier
builds: each cargo starts with an empty CARGO_HOME for each project. Downloads aren't timed. Before
each build there is a pause so that the processor is equally cool for all of them.
"""

import json
import os
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench import HERE, ROOT, clean_env, measure, rustc

PROJECTS = {
    "ripgrep": ("https://github.com/BurntSushi/ripgrep", "16.0.0"),
    "bat": ("https://github.com/sharkdp/bat", "v0.27.0"),
    "starship": ("https://github.com/starship/starship", "v1.28.1"),
    "helix": ("https://github.com/helix-editor/helix", "25.07.1"),
    "nushell": ("https://github.com/nushell/nushell", "0.118.0"),
    "uv": ("https://github.com/astral-sh/uv", "0.14.0"),
}
# (name, checkout, command, seconds to wait before it)
STEPS = [
    ("first build", "first", "build", 30),
    ("no changes", "first", "build", 0),
    ("check after build", "first", "check", 15),
    ("second worktree", "second", "build", 30),
]


def remove(path: Path):
    def make_writable(function, name, _):
        os.chmod(name, stat.S_IWRITE)
        function(name)
    if path.exists():
        shutil.rmtree(path, onerror=make_writable)


def bench(project: str, cargos: list, compiler: str) -> dict:
    url, version = PROJECTS[project]
    root = ROOT / "projects" / project
    remove(root)
    checkout = root / "source"
    subprocess.run(["git", "-c", "advice.detachedHead=false", "-c", "core.longpaths=true", "clone", "-q",
                    "--depth", "1", "--branch", version, url, str(checkout)], check=True)
    results = {"version": version, "packages": (checkout / "Cargo.lock").read_text(encoding="utf-8").count("[[package]]")}
    for name, cargo in cargos:
        home = root / name
        env = clean_env(CARGO_HOME=str(home / "home"), RUSTC=compiler, HELIX_DISABLE_AUTO_GRAMMAR_BUILD="1")
        for worktree in ("first", "second"):
            subprocess.run(["git", "-c", "core.longpaths=true", "worktree", "add", "-q", "--detach", str(home / worktree)],
                           cwd=checkout, check=True)
        subprocess.run([cargo, "fetch", "--locked", "-q"], cwd=home / "first", env=env, check=True)
        results[name] = {}
        for step, worktree, command, pause in STEPS:
            if step == "no changes":
                measure(cargo, [command, "--locked"], home / worktree, env)
            time.sleep(pause)
            wall, cpu, written = measure(cargo, [command, "--locked"], home / worktree, env)
            results[name][step] = result = {"seconds": round(wall, 3), "cpu_seconds": round(cpu, 1), "written_mb": round(written)}
            print(f"{project:<10}{name:<10}{step:<20}{result['seconds']:>8.2f} s{result['written_mb']:>8} MB written", flush=True)
        remove(home)
    remove(root)
    return results


def main():
    cargos = [(arg.partition("=")[0], str(Path(arg.partition("=")[2]).resolve())) for arg in sys.argv[1:] if "=" in arg]
    if not cargos:
        sys.exit(__doc__)
    projects = [arg for arg in sys.argv[1:] if "=" not in arg] or list(PROJECTS)
    file = HERE / "projects.json"
    results = json.loads(file.read_text(encoding="utf-8")) if file.exists() else {}
    compiler = rustc()
    for project in projects:
        try:
            results[project] = bench(project, cargos, compiler)
        except (RuntimeError, subprocess.CalledProcessError) as error:
            print(f"{project} failed: {error}", flush=True)
            continue
        file.write_bytes((json.dumps(results, indent=2) + "\n").encode())


if __name__ == "__main__":
    main()
