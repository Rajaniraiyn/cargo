#!/usr/bin/env python3
"""Rebases the patches of this fork onto the latest upstream Cargo.

    python -I fork/sync.py

`main` is upstream's `master` plus one commit per feature. To change a feature, amend its commit:
`git commit --fixup=<commit>` followed by `git rebase -i --autosquash upstream/master`.

Nothing is pushed. `git reset --hard ORIG_HEAD` returns to the state before. git remembers how
conflicts were resolved (rerere), so the same conflict isn't solved twice.
"""

import subprocess
import sys

URL = "https://github.com/rust-lang/cargo.git"


def git(*args: str):
    subprocess.run(["git", *args], check=True)


if __name__ == "__main__":
    try:
        if subprocess.run(["git", "remote", "get-url", "upstream"], capture_output=True).returncode:
            git("remote", "add", "upstream", URL)
        git("fetch", "upstream", "master")
        git("-c", "rerere.enabled=true", "rebase", "upstream/master")
    except subprocess.CalledProcessError as e:
        sys.exit(e.returncode)
    print("Rebased. Run the tests, then push with `git push --force-with-lease`.")
