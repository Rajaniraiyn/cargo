//! Finding other checkouts of the same repository: the other git worktrees,
//! and other checkouts of the same workspace recorded in `CARGO_HOME`.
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
        Some((dir.to_path_buf(), paths::normalize_path(&common)))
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
                // Git writes `/` on Windows too.
                all.push(paths::normalize_path(top));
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

/// At most this many checkouts are remembered per workspace identity.
const MAX_RECORDED: usize = 32;

/// A checkout of a workspace that built here, recorded in `CARGO_HOME`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Recorded {
    /// Its workspace root.
    pub ws: PathBuf,
    /// Its build directory root.
    pub build: PathBuf,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct RecordFile {
    v: u32,
    checkouts: Vec<Recorded>,
}

/// Separate clones and plain copies of a repository aren't linked the way git
/// worktrees are, so each workspace that starts with an empty build directory
/// records itself in `<dir>/<identity>.json` (`$CARGO_HOME/.fork/checkouts`).
/// The identity is a hash of the workspace's members (name, version and
/// manifest path relative to the root), so copies of one workspace share it.
/// Nothing depends on the identity being exact: a unit copied from an
/// unrelated workspace is judged by its fingerprint like any other, which
/// compares the content of every source it was built from.
pub struct Records {
    file: PathBuf,
}

impl Records {
    pub fn new(dir: &Path, identity: u64) -> Records {
        Records {
            file: dir.join(format!("{identity:016x}.json")),
        }
    }

    /// The recorded checkouts whose manifest still exists, most recent first.
    pub fn read(&self) -> Vec<Recorded> {
        let Ok(text) = fs::read_to_string(&self.file) else {
            return Vec::new();
        };
        let Ok(file) = serde_json::from_str::<RecordFile>(&text) else {
            return Vec::new();
        };
        file.checkouts
            .into_iter()
            .filter(|r| r.ws.is_absolute() && r.ws.join("Cargo.toml").is_file())
            .collect()
    }

    /// Records a checkout first, dropping ones that no longer exist. Two
    /// builds recording at once may lose one entry; it is only a hint.
    pub fn record(&self, ws: &Path, build: &Path) -> std::io::Result<()> {
        let mut checkouts = self.read();
        let new = Recorded {
            ws: ws.to_path_buf(),
            build: build.to_path_buf(),
        };
        if checkouts.first() == Some(&new) {
            return Ok(());
        }
        checkouts.retain(|r| r != &new);
        checkouts.insert(0, new);
        checkouts.truncate(MAX_RECORDED);
        let data = serde_json::to_vec(&RecordFile { v: 1, checkouts })
            .map_err(std::io::Error::other)?;
        let dir = self.file.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".{}.tmp", std::process::id()));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, &self.file).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(paths: &[PathBuf]) -> Vec<PathBuf> {
        let mut out: Vec<_> = paths.iter().map(|p| canonical(p)).collect();
        out.sort();
        out
    }

    #[test]
    fn finds_the_main_worktree_and_linked_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        fs::create_dir_all(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        fs::write(main.join("Cargo.toml"), "").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("Cargo.toml")).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("a", "a@b.c").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "x", &tree, &[])
            .unwrap();
        let wt1 = tmp.path().join("wt1");
        let wt2 = tmp.path().join("wt2");
        repo.worktree("wt1", &wt1, None).unwrap();
        repo.worktree("wt2", &wt2, None).unwrap();
        let dot_git = fs::read_to_string(wt1.join(".git")).unwrap();
        let gitdir = read_gitdir_file(&wt1.join(".git"));
        let commondir = gitdir
            .as_ref()
            .map(|g| fs::read_to_string(g.join("commondir")));

        let found = find(&wt1.join("sub")).expect("wt1 is a checkout");
        let debug = format!("{found:?} .git={dot_git:?} commondir={commondir:?}");
        assert_eq!(canonical(&found.root), canonical(&wt1), "{debug}");
        assert_eq!(
            sorted(&found.others),
            sorted(&[main.clone(), wt2.clone()]),
            "{debug}"
        );

        let found = find(&main).expect("main is a checkout");
        assert_eq!(sorted(&found.others), sorted(&[wt1, wt2]), "{found:?}");
    }

    #[test]
    fn records_checkouts_most_recent_first() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = |n: &str| {
            let d = tmp.path().join(n);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("Cargo.toml"), "").unwrap();
            d
        };
        let (a, b) = (ws("a"), ws("b"));
        let records = Records::new(&tmp.path().join("rec"), 7);
        assert!(records.read().is_empty());
        records.record(&a, &a.join("target")).unwrap();
        records.record(&b, &b.join("target")).unwrap();
        records.record(&a, &a.join("target")).unwrap();
        let got: Vec<_> = records.read().into_iter().map(|r| r.ws).collect();
        assert_eq!(got, vec![a.clone(), b.clone()]);
        fs::remove_dir_all(&b).unwrap();
        let got: Vec<_> = records.read().into_iter().map(|r| r.ws).collect();
        assert_eq!(got, vec![a]);
    }
}
