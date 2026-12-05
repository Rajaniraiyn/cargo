//! Finding other checkouts of the same repository: the other git worktrees.
//!
//! This reads `.git` files directly instead of running `git worktree list`,
//! so it costs a few `stat`s and small reads, and works without `git` on PATH.
//!
//! - In the main worktree `.git` is the repository directory (the common dir).
//! - In a linked worktree `.git` is a file `gitdir: <common>/worktrees/<name>`,
//!   and that directory's `commondir` file points back at the common dir.
//! - `<common>/worktrees/<name>/gitdir` holds the path of each linked
//!   worktree's `.git` file.

use std::fs;
use std::path::{Path, PathBuf};

use cargo_util::paths;

/// At most this many worktrees are looked at.
const MAX_WORKTREES: usize = 64;

/// The git checkout that contains a directory.
#[derive(Debug)]
pub struct Checkout {
    /// The top of this checkout.
    pub root: PathBuf,
    /// The tops of the other worktrees of the same repository that exist.
    pub others: Vec<PathBuf>,
}

/// Finds the checkout containing `dir`, and its sibling worktrees.
///
/// Returns `None` when `dir` is not in a git checkout or anything can't be read.
pub fn find(dir: &Path) -> Option<Checkout> {
    // `ancestors` stops at `__CARGO_TEST_ROOT` when Cargo's own tests run, so
    // a test project never finds the Cargo checkout it sits in.
    let (root, common) = paths::ancestors(dir, None).find_map(|dir| {
        let dot_git = dir.join(".git");
        let md = fs::symlink_metadata(&dot_git).ok()?;
        let common = if md.is_dir() {
            dot_git
        } else if md.is_file() {
            let gitdir = read_gitdir_file(&dot_git)?;
            common_dir(&gitdir)
        } else {
            return None;
        };
        Some((dir.to_path_buf(), common))
    })?;

    let mut all = Vec::new();
    // The main worktree, unless the repository is bare.
    if common.file_name().is_some_and(|n| n == ".git") {
        if let Some(main) = common.parent() {
            if fs::symlink_metadata(main.join(".git")).is_ok_and(|md| md.is_dir()) {
                all.push(main.to_path_buf());
            }
        }
    }
    // The linked worktrees.
    if let Ok(entries) = fs::read_dir(common.join("worktrees")) {
        for entry in entries.flatten().take(MAX_WORKTREES) {
            let Ok(text) = fs::read_to_string(entry.path().join("gitdir")) else {
                continue;
            };
            let dot_git = PathBuf::from(text.trim_end_matches(['\n', '\r']));
            // A worktree that was deleted without `git worktree remove`.
            if !dot_git.is_absolute() || !dot_git.is_file() {
                continue;
            }
            if let Some(top) = dot_git.parent() {
                all.push(top.to_path_buf());
            }
        }
    }

    let this = canonical(&root);
    let mut seen = vec![this.clone()];
    let mut others = Vec::new();
    for top in all {
        let real = canonical(&top);
        if seen.contains(&real) {
            continue;
        }
        seen.push(real);
        others.push(top);
    }
    Some(Checkout { root, others })
}

/// Reads a `.git` file (`gitdir: <path>`), resolving a relative path.
fn read_gitdir_file(dot_git: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dot_git).ok()?;
    let path = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    let path = Path::new(path);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        dot_git.parent()?.join(path)
    })
}

/// The common dir of a worktree's git dir (`<common>/worktrees/<name>`).
fn common_dir(gitdir: &Path) -> PathBuf {
    match fs::read_to_string(gitdir.join("commondir")) {
        Ok(text) => {
            let rel = Path::new(text.trim_end_matches(['\n', '\r']));
            paths::normalize_path(&gitdir.join(rel))
        }
        Err(_) => gitdir.to_path_buf(),
    }
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
