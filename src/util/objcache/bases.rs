//! Directories that differ between checkouts, and replacing them with placeholders.
//!
//! Cargo tells the shim which directories are specific to this build
//! ([`ENV_BASES`](super::ENV_BASES)): the build directory, the package and
//! workspace roots, `CARGO_HOME`. The cache key, the dependency list, the
//! dependency file and compiler messages are stored with these directories
//! replaced by a placeholder naming the role, so that the same compile in
//! another checkout finds the entry. Whether the *object* may be shared is
//! decided separately: an entry whose object contains a directory is pinned
//! to that directory's exact value.

/// Marks the start and end of a placeholder for a directory as Cargo gave it.
const GIVEN: char = '\u{1}';
/// Marks the start and end of a placeholder for a directory with symlinks resolved.
const CANON: char = '\u{2}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    pub role: String,
    pub given: String,
    /// The directory with symlinks resolved, if that differs from `given`.
    pub canon: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bases {
    /// Longest first, so that a directory inside another is replaced first.
    list: Vec<Base>,
}

/// Whether paths compare without regard to ASCII case.
pub const IGNORE_CASE: bool = cfg!(any(windows, target_os = "macos"));

impl Bases {
    /// Encodes `(role, directory)` pairs for [`ENV_BASES`](super::ENV_BASES),
    /// as a `PATH`-style list of `role=directory`. Directories that aren't
    /// absolute UTF-8 paths with at least two components, or that can't be
    /// put in such a list, are left out.
    pub fn encode<'a>(dirs: impl IntoIterator<Item = (&'a str, &'a std::path::Path)>) -> String {
        let mut entries = Vec::new();
        for (role, dir) in dirs {
            let Some(s) = dir.to_str() else { continue };
            let entry = format!("{role}={}", s.trim_end_matches(['/', '\\']));
            if !dir.is_absolute()
                || dir.components().count() < 3
                || s.contains([GIVEN, CANON])
                || std::env::join_paths([&entry]).is_err()
            {
                continue;
            }
            entries.push(entry);
        }
        std::env::join_paths(entries)
            .ok()
            .and_then(|s| s.into_string().ok())
            .unwrap_or_default()
    }

    /// Decodes [`Bases::encode`]'s format, resolving symlinks in each directory.
    pub fn decode(s: &str) -> Bases {
        let mut list = Vec::new();
        for entry in std::env::split_paths(s) {
            let Some((role, given)) = entry.to_str().and_then(|e| e.split_once('=')) else {
                continue;
            };
            if role.is_empty() || given.is_empty() || list.iter().any(|b: &Base| b.role == role) {
                continue;
            }
            let canon = std::fs::canonicalize(given)
                .ok()
                .and_then(|p| p.to_str().map(strip_verbatim))
                .filter(|c| c != given);
            list.push(Base {
                role: role.to_string(),
                given: given.to_string(),
                canon,
            });
        }
        list.sort_by(|a, b| b.given.len().cmp(&a.given.len()));
        Bases { list }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Base> {
        self.list.iter()
    }

    pub fn get(&self, role: &str) -> Option<&Base> {
        self.list.iter().find(|b| b.role == role)
    }

    /// Replaces each directory with its placeholder.
    pub fn normalize(&self, s: &str) -> String {
        self.normalize_with(s, |p| p.to_string())
    }

    /// Like [`Bases::normalize`], for text in which paths appear as
    /// `escape(path)` (dependency files).
    pub fn normalize_with(&self, s: &str, escape: impl Fn(&str) -> String) -> String {
        let mut s = s.to_string();
        // Every variant, longest first.
        let mut variants: Vec<(String, String)> = Vec::new();
        for b in &self.list {
            variants.push((escape(&b.given), format!("{GIVEN}{}{GIVEN}", b.role)));
            if let Some(c) = &b.canon {
                variants.push((escape(c), format!("{CANON}{}{CANON}", b.role)));
            }
        }
        variants.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
        for (from, to) in &variants {
            s = replace_dir(&s, from, to);
            if cfg!(windows) {
                // The other separator.
                let alt = if from.contains('\\') {
                    from.replace('\\', "/")
                } else {
                    from.replace('/', "\\")
                };
                if &alt != from {
                    s = replace_dir(&s, &alt, to);
                }
            }
        }
        s
    }

    /// Replaces placeholders with this build's directories, or returns `None`
    /// if a placeholder names a role this build doesn't have.
    pub fn expand(&self, s: &str) -> Option<String> {
        self.expand_with(s, |p| p.to_string())
    }

    /// Like [`Bases::expand`], writing paths as `escape(path)`.
    pub fn expand_with(&self, s: &str, escape: impl Fn(&str) -> String) -> Option<String> {
        if !s.contains([GIVEN, CANON]) {
            return Some(s.to_string());
        }
        let mut out = String::with_capacity(s.len() + 64);
        let mut rest = s;
        while let Some(start) = rest.find([GIVEN, CANON]) {
            let mark = rest[start..].chars().next().unwrap();
            out.push_str(&rest[..start]);
            let after = &rest[start + mark.len_utf8()..];
            let end = after.find(mark)?;
            let base = self.get(&after[..end])?;
            let dir = match mark {
                GIVEN => &base.given,
                _ => base.canon.as_ref().unwrap_or(&base.given),
            };
            out.push_str(&escape(dir));
            rest = &after[end + mark.len_utf8()..];
        }
        out.push_str(rest);
        Some(out)
    }

    /// The spellings of a directory to look for in an object file.
    pub fn spellings(base: &Base) -> Vec<String> {
        let mut out = vec![base.given.clone()];
        out.extend(base.canon.clone());
        if cfg!(windows) {
            let alt: Vec<String> = out
                .iter()
                .flat_map(|s| [s.replace('\\', "/"), s.replace('/', "\\")])
                .collect();
            out.extend(alt);
        }
        out.sort();
        out.dedup();
        out
    }
}

/// `\\?\C:\x` → `C:\x`, as `std::fs::canonicalize` returns verbatim paths on Windows.
fn strip_verbatim(s: &str) -> String {
    s.strip_prefix(r"\\?\")
        .filter(|rest| !rest.starts_with("UNC"))
        .unwrap_or(s)
        .to_string()
}

/// Replaces `from` in `s` with `to` wherever it is followed by the end of the
/// string or something other than a file-name character, so `/a/target` doesn't
/// match in `/a/target2`.
fn replace_dir(s: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return s.to_string();
    }
    let hay = if IGNORE_CASE {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    };
    let needle = if IGNORE_CASE {
        from.to_ascii_lowercase()
    } else {
        from.to_string()
    };
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(pos) = hay[search..].find(&needle) {
        let at = search + pos;
        let end = at + needle.len();
        let boundary = hay[end..]
            .chars()
            .next()
            .map_or(true, |c| !(c.is_alphanumeric() || "_-.+~@".contains(c)));
        if boundary {
            out.push_str(&s[last..at]);
            out.push_str(to);
            last = end;
        }
        search = end;
    }
    out.push_str(&s[last..]);
    out
}

/// Escapes a path the way gcc and clang write it in a dependency file.
pub fn make_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            ' ' => out.push_str("\\ "),
            '#' => out.push_str("\\#"),
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn bases(pairs: &[(&str, &str)]) -> Bases {
        let mut list: Vec<Base> = pairs
            .iter()
            .map(|(r, p)| Base {
                role: r.to_string(),
                given: p.to_string(),
                canon: None,
            })
            .collect();
        list.sort_by(|a, b| b.given.len().cmp(&a.given.len()));
        Bases { list }
    }

    #[test]
    fn round_trip_between_checkouts() {
        let a = bases(&[("build", "/w/a/target"), ("workspace", "/w/a")]);
        let b = bases(&[("build", "/w/bb/target"), ("workspace", "/w/bb")]);
        let arg = "-I/w/a/target/debug/build/x/out/include";
        let n = a.normalize(arg);
        assert_eq!(n, b.normalize("-I/w/bb/target/debug/build/x/out/include"));
        assert_eq!(
            b.expand(&n).unwrap(),
            "-I/w/bb/target/debug/build/x/out/include"
        );
        assert_eq!(a.normalize("/w/a/src/x.c"), b.normalize("/w/bb/src/x.c"));
        // Not at a directory boundary.
        assert_eq!(a.normalize("/w/a2/x"), "/w/a2/x");
        assert_eq!(a.normalize("/w/ab"), "/w/ab");
        // Unknown role.
        assert_eq!(bases(&[]).expand(&n), None);
    }

    #[test]
    fn escaped_paths() {
        let a = bases(&[("build", "/w/my dir/target")]);
        let text = "x.o: /w/my\\ dir/target/out/h.h";
        let n = a.normalize_with(text, make_escape);
        assert!(!n.contains("my"));
        let b = bases(&[("build", "/w/other/target")]);
        assert_eq!(
            b.expand_with(&n, make_escape).unwrap(),
            "x.o: /w/other/target/out/h.h"
        );
    }

    #[test]
    fn encode_skips_unsuitable_dirs() {
        let s = Bases::encode([
            (
                "build",
                Path::new(if cfg!(windows) {
                    r"C:\w\a\target"
                } else {
                    "/w/a/target"
                }),
            ),
            ("short", Path::new(if cfg!(windows) { r"C:\" } else { "/" })),
            ("rel", Path::new("w/a")),
        ]);
        let d = Bases::decode(&s);
        assert_eq!(d.iter().count(), 1);
        assert_eq!(d.iter().next().unwrap().role, "build");
    }
}
