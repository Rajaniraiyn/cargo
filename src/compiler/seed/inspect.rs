//! Deciding whether a unit built in another checkout can be used here.
//!
//! A unit is copied only if Cargo would judge the copy exactly as a unit built
//! here, and if what it contains would be the same. So it must not mention the
//! other checkout or its build directory anywhere, with two exceptions that
//! are rewritten while copying:
//!
//! - a build-script run's `run/root-output` (the old `OUT_DIR`), and the old
//!   `OUT_DIR` in `run/stdout` and `run/stderr`. Cargo relocates these itself
//!   when a build directory moves; here they are rewritten so the copy looks
//!   like it was built here.
//! - rustc's `.d` files next to a compiled unit. Cargo reads them once, right
//!   after rustc runs, so they are only rewritten for tidiness. Every source
//!   they list must be in `CARGO_HOME`, generated in the build directory, or,
//!   for workspace units, in the other workspace (rewritten to this one).
//!
//! A build script's `OUT_DIR` files are checked like everything else: a C
//! object compiled into it names its own path. Split paths in debuginfo are
//! caught by also looking for `<hash>/out`, the unit's own directory.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use memchr::memmem::Finder;

use super::Roots;
use crate::compiler::Unit;
use crate::util::materialize::FileKind;

/// Why a unit isn't seeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// The other checkout hasn't built it.
    Missing,
    /// It exists here already.
    Present,
    /// A dependency isn't seeded.
    Dependency,
    /// A build is writing it.
    Busy,
    /// It wasn't finished, or isn't understood.
    Incomplete,
    /// It contains a symbolic link.
    Link,
    /// It names a path of the other checkout.
    MentionsCheckout,
    /// rustc read a file outside `CARGO_HOME` (and the workspace).
    ReadsOutside,
    /// It includes generated code by a path that isn't remapped.
    IncludesGenerated,
}

impl Skip {
    pub fn describe(self) -> &'static str {
        match self {
            Skip::Missing => "not built in the other checkout",
            Skip::Present => "already built here",
            Skip::Dependency => "depends on a unit that is not seeded",
            Skip::Busy => "being built in the other checkout",
            Skip::Incomplete => "incomplete in the other checkout",
            Skip::Link => "contains a symbolic link",
            Skip::MentionsCheckout => "contains a path of the other checkout",
            Skip::ReadsOutside => "reads files outside CARGO_HOME and the workspace",
            Skip::IncludesGenerated => "includes generated code by its absolute path",
        }
    }
}

/// What to do with a file of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Treatment {
    Materialize(FileKind),
    /// `run/root-output`: write this build's `OUT_DIR`.
    RootOutput,
    /// `run/stdout`, `run/stderr`: replace the old `OUT_DIR`.
    ScriptOutput,
    /// rustc's `.d`: replace the old build root.
    DepInfo,
}

/// A unit that can be seeded: its files, relative to the unit's directory.
#[derive(Debug)]
pub struct Inspected {
    pub dirs: Vec<PathBuf>,
    pub files: Vec<(PathBuf, Treatment)>,
    /// A build script run's `OUT_DIR` in the other checkout.
    pub old_out_dir: Option<Vec<u8>>,
}

/// Byte strings that must not appear in a seeded unit.
pub struct Needles {
    finders: Vec<Finder<'static>>,
}

impl Needles {
    /// Looks for each of `paths`. A path that starts with another is redundant.
    pub fn new(paths: &[PathBuf]) -> Needles {
        let mut bytes: Vec<Vec<u8>> = Vec::new();
        for path in paths {
            let Some(s) = path.to_str() else { continue };
            bytes.extend(spellings_of(s).into_iter().map(String::into_bytes));
        }
        bytes.sort();
        bytes.dedup();
        let kept: Vec<Vec<u8>> = bytes
            .iter()
            .filter(|b| !b.is_empty())
            .filter(|b| {
                !bytes
                    .iter()
                    .any(|other| other.len() < b.len() && !other.is_empty() && b.starts_with(other))
            })
            .cloned()
            .collect();
        Needles {
            finders: kept
                .into_iter()
                .map(|b| Finder::new(&b).into_owned())
                .collect(),
        }
    }

    fn with(&self, extra: &[Vec<u8>]) -> Needles {
        let mut finders = self.finders.clone();
        finders.extend(extra.iter().map(|b| Finder::new(b).into_owned()));
        Needles { finders }
    }

    pub fn found_in(&self, data: &[u8]) -> bool {
        self.finders.iter().any(|f| f.find(data).is_some())
    }
}

/// The ways a path can appear in a file. On Windows: either separator, with
/// or without the `\\?\` verbatim prefix, and either case of drive letter.
fn spellings_of(s: &str) -> Vec<String> {
    let mut forms = vec![s.to_string()];
    if cfg!(windows) {
        let plain = s
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(str::to_string))
            .unwrap_or_else(|| s.to_string());
        let mut more = Vec::new();
        for base in [plain.replace('/', "\\"), plain.replace('\\', "/")] {
            let mut chars = base.chars();
            if let (Some(drive), Some(':')) = (chars.next(), chars.next())
                && drive.is_ascii_alphabetic()
            {
                let rest = &base[2..];
                more.push(format!("{}:{rest}", drive.to_ascii_uppercase()));
                more.push(format!("{}:{rest}", drive.to_ascii_lowercase()));
            }
            more.push(base);
        }
        forms.extend(more);
    }
    forms
}

/// Decides whether the unit in `dir` (another checkout's
/// `build/<pkg>/<hash>`) can be seeded. `Err` only for I/O errors.
pub fn inspect(
    dir: &Path,
    unit: &Unit,
    needles: &Needles,
    roots: &Roots<'_>,
    generated_remapped: bool,
) -> io::Result<Result<Inspected, Skip>> {
    let is_run = unit.mode.is_run_custom_build();
    let mut dirs = Vec::new();
    let mut found = Vec::new();
    if !walk(dir, Path::new(""), &mut dirs, &mut found)? {
        return Ok(Err(Skip::Link));
    }
    if !fingerprint_complete(&dir.join("fingerprint"))? {
        return Ok(Err(Skip::Incomplete));
    }

    let mut old_out_dir = None;
    let mut needles_here = None;
    if is_run {
        let Ok(old) = fs::read(dir.join("run/root-output")) else {
            return Ok(Err(Skip::Incomplete));
        };
        if old.is_empty() || !dir.join("run/stdout").is_file() {
            return Ok(Err(Skip::Incomplete));
        }
        // Debuginfo can split a path; the end, with the unit's hash, stays whole.
        let hash = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let tails = [format!("{hash}/out"), format!("{hash}\\out")]
            .map(String::into_bytes)
            .to_vec();
        needles_here = Some(needles.with(&tails));
        old_out_dir = Some(old);
    }
    let needles = needles_here.as_ref().unwrap_or(needles);

    let mut files = Vec::new();
    for rel in found {
        let path = dir.join(&rel);
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let in_run = rel.starts_with("run");
        let in_out = rel.starts_with("out");
        let treatment =
            if is_run && in_run && name == "root-output" && rel.components().count() == 2 {
                Treatment::RootOutput
            } else if is_run && in_run && (name == "stdout" || name == "stderr") {
                let data = fs::read(&path)?;
                let old = old_out_dir.as_deref().unwrap_or_default();
                let rest = super::replace_all(&data, old, b"");
                if needles.found_in(&rest) {
                    return Ok(Err(Skip::MentionsCheckout));
                }
                Treatment::ScriptOutput
            } else if !is_run && in_out && name.ends_with(".d") {
                let text = fs::read_to_string(&path)?;
                if !sources_pinned(&text, roots) {
                    return Ok(Err(Skip::ReadsOutside));
                }
                // Code included from `OUT_DIR` is named by its absolute path
                // unless the unit was remapped with the build dir inside the
                // workspace. The search for the path above can't see it in a
                // proc macro's or dylib's compressed metadata.
                if !generated_remapped && reads_generated(&text, roots) {
                    return Ok(Err(Skip::IncludesGenerated));
                }
                Treatment::DepInfo
            } else {
                let data = fs::read(&path)?;
                if needles.found_in(&data) {
                    return Ok(Err(Skip::MentionsCheckout));
                }
                let immutable =
                    !is_run && in_out && (name.ends_with(".rlib") || name.ends_with(".rmeta"));
                Treatment::Materialize(if immutable {
                    FileKind::Immutable
                } else {
                    FileKind::Mutable
                })
            };
        files.push((rel, treatment));
    }
    Ok(Ok(Inspected {
        dirs,
        files,
        old_out_dir,
    }))
}

/// Lists the files and directories below `dir`. `false` if there is a
/// symbolic link or anything else that is not a file or directory.
fn walk(
    root: &Path,
    rel: &Path,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> io::Result<bool> {
    let mut entries: Vec<_> = fs::read_dir(root.join(rel))?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        // The per-unit lock belongs to the build directory it is in, and the
        // previous generation kept for undo (`content-freshness`) is only
        // useful there.
        if rel.as_os_str().is_empty()
            && (name == ".lock" || name == "fork-prev" || name == "fork-swap")
        {
            continue;
        }
        let rel = rel.join(&name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            dirs.push(rel.clone());
            if !walk(root, &rel, dirs, files)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            files.push(rel);
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Cargo empties a unit's fingerprint hash file before it builds the unit, so
/// an empty one means the unit wasn't finished.
fn fingerprint_complete(dir: &Path) -> io::Result<bool> {
    let mut hashes = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Ok(false);
        };
        if name.contains('.') || name.starts_with("dep-") || name.starts_with("output-") {
            continue;
        }
        if entry.metadata()?.len() == 0 {
            return Ok(false);
        }
        hashes += 1;
    }
    Ok(hashes > 0)
}

/// Whether every source in a rustc `.d` file is in `CARGO_HOME`, generated in
/// the other build directory or, for workspace units, in the other workspace.
/// rustc writes an empty rule for each source.
fn sources_pinned(text: &str, roots: &Roots<'_>) -> bool {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_suffix(':'))
        .all(|source| {
            let source = Path::new(&source.replace("\\ ", " ")).to_path_buf();
            // Workspace members are compiled with paths relative to the
            // workspace root, rustc's working directory.
            let source = match roots.rel_base {
                Some(base) if source.is_relative() => base.join(source),
                _ => source,
            };
            let source = normalize(&source);
            source.is_absolute()
                && roots
                    .pinned
                    .iter()
                    .chain(roots.generated)
                    .chain(roots.workspace)
                    .any(|root| source.starts_with(root))
        })
}

/// Whether a rustc `.d` file lists a source generated in the other build dir.
fn reads_generated(text: &str, roots: &Roots<'_>) -> bool {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_suffix(':'))
        .any(|source| {
            let source = normalize(Path::new(&source.replace("\\ ", " ")));
            roots.generated.iter().any(|root| source.starts_with(root))
        })
}

/// Resolves `..` lexically (`include!("../x")` leaves it in the path).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needles_drop_longer_paths() {
        let n = Needles::new(&[PathBuf::from("/a/wt0"), PathBuf::from("/a/wt0/target")]);
        // One spelling per separator on Windows; the longer path is dropped.
        assert_eq!(n.finders.len(), if cfg!(windows) { 2 } else { 1 });
        assert!(n.found_in(b"xx/a/wt0/src"));
        assert!(!n.found_in(b"/a/wt1/src"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings() {
        let n = Needles::new(&[PathBuf::from(r"\\?\D:\a\wt0")]);
        assert!(n.found_in(br"x D:\a\wt0\target"));
        assert!(n.found_in(b"x D:/a/wt0/target"));
        assert!(n.found_in(br"x d:\a\wt0\target"));
        let n = Needles::new(&[PathBuf::from("D:/a/wt1")]);
        assert!(n.found_in(br"D:\a\wt1\target"));
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Unix absolute paths")]
    fn dep_info_sources() {
        let home = [PathBuf::from("/h/registry/src")];
        let gen_ = [PathBuf::from("/wt0/target")];
        let ok = "/wt0/target/debug/build/a/1/out/liba.rlib: /h/registry/src/a/lib.rs\n\n\
                  /h/registry/src/a/lib.rs:\n/wt0/target/debug/build/a/2/out/gen.rs:\n\
                  # env-dep:OUT_DIR=/wt0/target\n";
        let roots = Roots {
            pinned: &home,
            generated: &gen_,
            workspace: &[],
            rel_base: None,
        };
        assert!(sources_pinned(ok, &roots));
        assert!(reads_generated(ok, &roots));
        assert!(!reads_generated(
            "x: y\n\n/h/registry/src/a/lib.rs:\n",
            &roots
        ));
        let bad = "x: y\n\n/h/registry/src/a/../../../../wt0/src/x.rs:\n";
        assert!(!sources_pinned(bad, &roots));
        // A relative source is only understood for workspace units.
        let rel = "x: y\n\nsrc/lib.rs:\n";
        assert!(!sources_pinned(rel, &roots));
        let ws = [PathBuf::from("/wt0")];
        let roots = Roots {
            workspace: &ws,
            rel_base: Some(Path::new("/wt0")),
            ..roots
        };
        assert!(sources_pinned(rel, &roots));
        assert!(!sources_pinned("x: y\n\n../elsewhere/lib.rs:\n", &roots));
    }
}
