#!/usr/bin/env python3
"""Compares how long cargo takes when there is nothing to do. Run bench.py first.

    python -I fork/bench/noop.py official=path/to/cargo fork=path/to/other/cargo

Runs every cargo in turn, so that other load on the machine affects all of them. Prints the median and the fastest run.
"""

import os
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench import ROOT, clean_env, rustc

RUNS = 20


def main():
    compiler = rustc()
    # Any home with the crates in it does; all use the same one.
    home = next(ROOT.glob("*/home"))
    cases = []
    for arg in sys.argv[1:]:
        name, _, path = arg.partition("=")
        env = clean_env(CARGO_HOME=str(home), RUSTC=compiler,
                        CARGO_TARGET_DIR=str(ROOT / "noop" / name))
        cases.append((name, os.path.abspath(path), env, home.parent / "a", {}))
    for command in (["-V"], ["build", "--offline"]):
        for name, cargo, env, cwd, times in cases:
            subprocess.run([cargo, *command], cwd=cwd, env=env, check=True, capture_output=True)
        for _ in range(RUNS):
            for name, cargo, env, cwd, times in cases:
                start = time.perf_counter()
                subprocess.run([cargo, *command], cwd=cwd, env=env, check=True, capture_output=True)
                times.setdefault(command[0], []).append((time.perf_counter() - start) * 1000)
        for name, _, _, _, times in cases:
            runs = times[command[0]]
            print(f"{command[0]:<8}{name:<12}median {statistics.median(runs):>6.0f} ms  "
                  f"fastest {min(runs):>6.0f} ms", flush=True)


main()
