//! Negative probes: files that would shadow a header if they appeared.
//!
//! The dependency file lists the headers a compile read, but not the places
//! the compiler looked first and found nothing. If a file appears in one of
//! those places later (`include/foo.h` before `$OUT_DIR/foo.h`, or `foo.h`
//! next to the source before `-I` dirs), the same compile would read it, yet
//! every recorded header is unchanged. The same goes for `__has_include`
//! of a file that doesn't exist yet. So on a miss the cache replays the
//! compiler's search for every `#include`, `#include_next`, `#import` and
//! `__has_include` in the files the compile read, records the paths it
//! tried before the file it found, and a hit requires that they still
//! don't exist.
//!
//! The compiler's search order:
//! - gcc/clang: for `#include "..."` the including file's directory, then
//!   `-iquote`; then (for both kinds) `-I`, `-isystem`, the compiler's own
//!   directories, `-idirafter`, then (macOS) framework directories.
//!   `#include_next` continues after the directory the current file was
//!   found in; for it every directory is probed. `-include` files are
//!   looked up in the working directory first.
//! - MSVC: for `#include "..."` the directories of the open includers,
//!   innermost first (every includer directory is probed); then `/I` and
//!   `/external:I`, then `INCLUDE` and `EXTERNAL_INCLUDE`.
//!
//! Directives are read from the text, whether or not they were active, so
//! inactive ones only add probes. A compile isn't stored when this model
//! can't explain it: an `#include` of a macro, a header the dependency file
//! lists but no directive leads to, or a search that finds a different file
//! than the compiler read.
//!
//! The compiler's own directories aren't probed: files appearing there
//! change the toolchain, which the compiler identity covers only partly.
//! That is the one accepted gap. A `stdio.h` dropped into a `-I` directory
//! is caught.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use cargo_util::collections::{HashMap, HashSet};

use super::args::{self, Family, Invocation};
use super::store::Cache;

/// Where a compile searches for headers.
#[derive(Debug, Default)]
pub struct SearchPath {
    /// `-iquote` directories, searched for `#include "..."` only.
    quote: Vec<PathBuf>,
    /// The `#include <...>` chain; `true` for the compiler's own directories.
    dirs: Vec<(PathBuf, bool)>,
    /// The compiler's own framework directories (macOS).
    frameworks: Vec<PathBuf>,
    /// Forced includes (`-include`, `-imacros`, `/FI`, gcc's implicit
    /// `<stdc-predef.h>`): `(quote, spelling)`. Quoted ones are looked up in
    /// the working directory first.
    forced: Vec<(bool, String)>,
    /// Command-line macro definitions, for includes of a macro.
    defines: Vec<(String, String)>,
    /// The macros the compiler defines itself, if known.
    predefined: Option<HashSet<String>>,
    msvc: bool,
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Quote,
    Angle,
    System,
    After,
}

/// gcc/clang options that add include directories, in the order checked.
const GNU_DIR_FLAGS: &[(&str, Kind)] = &[
    ("-iquote", Kind::Quote),
    ("-isystem", Kind::System),
    ("-cxx-isystem", Kind::System),
    ("-idirafter", Kind::After),
    ("--include-directory=", Kind::Angle),
    ("--include-directory", Kind::Angle),
    ("-I", Kind::Angle),
];

/// Include options whose effect isn't modelled; such compiles aren't stored.
const GNU_UNMODELLED: &[&str] = &[
    "-I-",
    "-iprefix",
    "-iwithprefix",
    "-iwithsysroot",
    "-imultilib",
    "-iframework",
    "-isystem-after",
    "-ivfsoverlay",
    "-F",
    "--embed-dir",
    "-index-header-map",
];

/// Options that can't change the compiler's own directories, left out of
/// the `-E -v` probe so that it is shared by more compiles.
fn irrelevant_to_dirs(a: &str) -> bool {
    ["-D", "-U", "-W", "-g", "-O", "-f", "-std=", "-pedantic"]
        .iter()
        .any(|p| a.starts_with(p))
        || matches!(a, "-w" | "-c" | "-MD" | "-MMD" | "-MP")
}

impl SearchPath {
    pub fn new(
        cache: &Cache,
        real: &Path,
        compiler_id: &str,
        inv: &Invocation,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<SearchPath, String> {
        match inv.family {
            Family::Gnu => gnu(cache, real, compiler_id, inv, cwd, env),
            Family::Msvc => Ok(msvc(inv, cwd)?),
        }
    }
}

fn gnu(
    cache: &Cache,
    real: &Path,
    compiler_id: &str,
    inv: &Invocation,
    cwd: &Path,
    env: &[(String, String)],
) -> Result<SearchPath, String> {
    let mut explicit: Vec<(Kind, PathBuf)> = Vec::new();
    let mut probe_args = Vec::new();
    let mut lang = None;
    let mut forced = Vec::new();
    let mut defines = Vec::new();
    let args = &inv.args;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let skip = Some(i) == inv.output_arg
            || Some(i) == inv.depfile_arg
            || (!a.starts_with('-') && a == inv.source);
        if skip {
            i += 1;
            continue;
        }
        if GNU_UNMODELLED.iter().any(|f| {
            if *f == "-I-" {
                a == *f
            } else {
                a.starts_with(f)
            }
        }) {
            return Err(format!("include option {a} not modelled"));
        }
        if let Some(&(flag, kind)) = GNU_DIR_FLAGS.iter().find(|(f, _)| a.starts_with(f)) {
            let dir = if a == flag {
                i += 1;
                args.get(i)
                    .ok_or("include option without a value")?
                    .as_str()
            } else {
                &a[flag.len()..]
            };
            if dir.starts_with('=') || dir.starts_with("$SYSROOT") {
                return Err("sysroot-relative include directory".into());
            }
            explicit.push((kind, cwd.join(dir)));
            i += 1;
            continue;
        }
        match a {
            "-o" | "-MF" | "-MT" | "-MQ" => i += 1,
            "-include" | "-imacros" | "--include" | "--imacros" => {
                forced.extend(args.get(i + 1).map(|f| (true, f.clone())));
                i += 1;
            }
            "-x" => {
                lang = args.get(i + 1).cloned();
                i += 1;
            }
            _ if a.starts_with("--include=") || a.starts_with("--imacros=") => {
                forced.push((true, a["--include=".len()..].to_string()));
            }
            _ if a.starts_with("-include") || a.starts_with("-imacros") => {
                forced.push((true, a["-include".len()..].to_string()));
            }
            _ if a.starts_with("-x") => lang = Some(a[2..].to_string()),
            _ if a.starts_with("-o") || a.starts_with("-MF") => {}
            "-D" => {
                defines.extend(args.get(i + 1).map(|d| command_line_define(d)));
                i += 1;
            }
            _ if a.starts_with("-D") => defines.push(command_line_define(&a[2..])),
            _ if irrelevant_to_dirs(a) => {
                if matches!(a, "-D" | "-U") {
                    i += 1;
                }
            }
            _ => {
                probe_args.push(a.to_string());
                if args::GNU_SEPARATE.contains(&a) {
                    if let Some(v) = args.get(i + 1) {
                        probe_args.push(v.clone());
                    }
                    i += 1;
                }
            }
        }
        i += 1;
    }
    // gcc reads `<stdc-predef.h>` first unless told not to; if this
    // compiler doesn't, the search only adds probes.
    if !args
        .iter()
        .any(|a| a == "-nostdinc" || a == "-ffreestanding")
    {
        forced.insert(0, (false, "stdc-predef.h".to_string()));
    }
    let lang = match lang.as_deref() {
        Some("cpp-output") => "c".to_string(),
        Some("c++-cpp-output") => "c++".to_string(),
        Some(l) => l.to_string(),
        None => source_lang(&inv.source).to_string(),
    };
    let implicit = cache.implicit_dirs(real, compiler_id, &lang, &probe_args, cwd, env)?;

    let of = |kind: Kind| -> Vec<PathBuf> {
        explicit
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, d)| d.clone())
            .collect()
    };
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    dirs.extend(of(Kind::Angle).into_iter().map(|d| (d, false)));
    dirs.extend(of(Kind::System).into_iter().map(|d| (d, false)));
    dirs.extend(implicit.dirs.iter().map(|d| (cwd.join(d), true)));
    dirs.extend(of(Kind::After).into_iter().map(|d| (d, false)));
    Ok(SearchPath {
        quote: of(Kind::Quote),
        dirs,
        frameworks: implicit.frameworks.iter().map(|d| cwd.join(d)).collect(),
        forced,
        defines,
        predefined: Some(implicit.predefined.iter().cloned().collect()),
        msvc: false,
    })
}

/// `NAME=value` or `NAME` (which defines it as `1`).
fn command_line_define(d: &str) -> (String, String) {
    match d.split_once('=') {
        Some((name, value)) => (name.to_string(), value.to_string()),
        None => (d.to_string(), "1".to_string()),
    }
}

/// The `-x` language gcc would pick for a source file.
fn source_lang(source: &str) -> &'static str {
    match Path::new(source).extension().and_then(|e| e.to_str()) {
        Some("cc" | "cp" | "cxx" | "cpp" | "CPP" | "c++" | "C" | "ii") => "c++",
        Some("m" | "mi") => "objective-c",
        Some("mm" | "M" | "mii") => "objective-c++",
        Some("S" | "sx") => "assembler-with-cpp",
        Some("s") => "assembler",
        _ => "c",
    }
}

// Runs in the compiler shim, which has no `GlobalContext`.
#[allow(clippy::disallowed_methods)]
fn msvc(inv: &Invocation, cwd: &Path) -> Result<SearchPath, &'static str> {
    let mut sp = SearchPath {
        msvc: true,
        ..SearchPath::default()
    };
    let mut no_env = false;
    let args = &inv.args;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let Some(opt) = a.strip_prefix('/').or_else(|| a.strip_prefix('-')) else {
            i += 1;
            continue;
        };
        let dir_flag = ["external:I", "I"].into_iter().find(|f| opt.starts_with(f));
        if let Some(flag) = dir_flag {
            let dir = if opt == flag {
                i += 1;
                args.get(i).ok_or("/I without a value")?.as_str()
            } else {
                &opt[flag.len()..]
            };
            sp.dirs.push((cwd.join(dir), false));
        } else if opt.starts_with("external:env:") {
            return Err("include option not modelled");
        } else if opt == "D" {
            sp.defines
                .extend(args.get(i + 1).map(|d| command_line_define(d)));
            i += 1;
        } else if let Some(d) = opt.strip_prefix('D') {
            sp.defines.push(command_line_define(d));
        } else if opt == "X" {
            no_env = true;
        } else if opt == "FI" {
            sp.forced.extend(args.get(i + 1).map(|f| (true, f.clone())));
            i += 1;
        } else if let Some(file) = opt.strip_prefix("FI") {
            sp.forced.push((true, file.to_string()));
        } else if args::MSVC_SEPARATE.contains(&opt) {
            i += 1;
        }
        i += 1;
    }
    if !no_env {
        for var in ["INCLUDE", "EXTERNAL_INCLUDE"] {
            if let Some(v) = std::env::var_os(var) {
                for d in std::env::split_paths(&v) {
                    if !d.as_os_str().is_empty() {
                        sp.dirs.push((cwd.join(d), true));
                    }
                }
            }
        }
    }
    Ok(sp)
}

/// An `#include`-like directive.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Directive {
    /// `"..."` rather than `<...>`.
    pub quote: bool,
    /// `#include_next` or `__has_include_next`.
    pub next: bool,
    pub spelling: String,
}

/// What a file's text says about includes (active or not, outside comments).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scanned {
    pub directives: Vec<Directive>,
    /// Includes of a macro.
    pub macros: Vec<MacroUse>,
    /// `#define NAME value` (object-like macros only).
    pub defines: Vec<(String, String)>,
}

/// An `#include` (or `__has_include`) of a macro.
#[derive(Debug, PartialEq, Eq)]
pub struct MacroUse {
    pub next: bool,
    pub name: String,
    /// `NAME(args)`: its value can't be worked out.
    pub function_like: bool,
    /// The `X` of every enclosing `#ifdef X` / `#if defined(X)` it is in the
    /// first branch of: if one is defined nowhere, the include is inactive.
    pub guards: Vec<String>,
    /// The line, for messages.
    pub context: String,
}

/// Scans a file's text for include directives, `__has_include` tests and
/// macro definitions.
pub fn scan(text: &[u8]) -> Result<Scanned, String> {
    let text = &strip_comments(text);
    let mut out = Scanned::default();
    // Per open conditional: the macro it tests, if it's `#ifdef X` or
    // `#if defined(X)` and we're in its first branch.
    let mut guards: Vec<Option<String>> = Vec::new();
    for line in text.split(|&b| b == b'\n') {
        let line = trim_start(line);
        let Some(rest) = line.strip_prefix(b"#") else {
            continue;
        };
        let rest = trim_start(rest);
        let word = identifier(rest);
        let after = trim_start(&rest[word.len()..]);
        match word {
            b"ifdef" => guards.push(Some(
                String::from_utf8_lossy(identifier(after)).into_owned(),
            )),
            b"if" => {
                let defined = after.strip_prefix(b"defined").map(trim_start);
                let name = defined.and_then(|d| {
                    let (inner, close) = match d.strip_prefix(b"(") {
                        Some(i) => (trim_start(i), true),
                        None => (d, false),
                    };
                    let name = identifier(inner);
                    let tail = trim_start(&inner[name.len()..]);
                    let tail = if close {
                        tail.strip_prefix(b")")?
                    } else {
                        tail
                    };
                    (!name.is_empty() && trim_start(tail).iter().all(|c| c.is_ascii_whitespace()))
                        .then(|| String::from_utf8_lossy(name).into_owned())
                });
                guards.push(name);
            }
            b"ifndef" => guards.push(None),
            b"elif" | b"else" | b"elifdef" | b"elifndef" => {
                if let Some(top) = guards.last_mut() {
                    *top = None;
                }
            }
            b"endif" => {
                guards.pop();
            }
            _ => {}
        }
        let active_guards = || {
            guards
                .iter()
                .flatten()
                .filter(|g| !g.is_empty())
                .cloned()
                .collect()
        };
        if let Some(def) = rest.strip_prefix(b"define") {
            if def.first().is_some_and(|c| *c == b' ' || *c == b'\t') {
                let def = trim_start(def);
                let name = identifier(def);
                let after = &def[name.len()..];
                // `#define F(x)` is function-like; `#define X (y)` isn't.
                if !name.is_empty() && !after.starts_with(b"(") {
                    let value = String::from_utf8_lossy(trim_start(after))
                        .trim()
                        .to_string();
                    let name = String::from_utf8_lossy(name).into_owned();
                    out.defines.push((name, value));
                }
            }
            continue;
        }
        let (rest, next) = if let Some(r) = rest.strip_prefix(b"include_next") {
            (r, true)
        } else if let Some(r) = rest
            .strip_prefix(b"include")
            .or_else(|| rest.strip_prefix(b"import"))
        {
            (r, false)
        } else {
            continue;
        };
        if rest
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            continue; // `#includes`, `#important`: not a directive.
        }
        let rest = trim_start(rest);
        match named(rest, next) {
            Some(d) => out.directives.push(d?),
            None => out
                .macros
                .extend(macro_use(rest, next, line, active_guards())),
        }
    }
    let mut at = 0;
    while let Some(i) = memchr::memmem::find(&text[at..], b"__has_include") {
        let start = at + i;
        let mut rest = &text[start + b"__has_include".len()..];
        at = start + 1;
        let next = match rest.strip_prefix(b"_next") {
            Some(r) => {
                rest = r;
                true
            }
            None => false,
        };
        if rest
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            continue;
        }
        // `defined(__has_include)`, `#ifdef __has_include`: not a test.
        let Some(arg) = trim_start(rest).strip_prefix(b"(") else {
            continue;
        };
        let arg = trim_start(arg);
        match named(arg, next) {
            Some(d) => out.directives.push(d?),
            None => out.macros.extend(macro_use(arg, next, rest, Vec::new())),
        }
    }
    Ok(out)
}

/// The macro an include names, if `s` starts with one (anything else isn't
/// a valid include, which the compiler rejects if it's active).
fn macro_use(s: &[u8], next: bool, context: &[u8], guards: Vec<String>) -> Option<MacroUse> {
    let name = identifier(s);
    if name.is_empty() {
        return None;
    }
    Some(MacroUse {
        next,
        name: String::from_utf8_lossy(name).into_owned(),
        function_like: trim_start(&s[name.len()..]).starts_with(b"("),
        guards,
        context: show(context),
    })
}

fn identifier(s: &[u8]) -> &[u8] {
    if !s
        .first()
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
    {
        return &s[..0];
    }
    let n = s
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
        .count();
    &s[..n]
}

/// `"x.h"` or `<x.h>` at the start of `s`; `None` if it's something else.
fn named(s: &[u8], next: bool) -> Option<Result<Directive, String>> {
    let (quote, close) = match s.first()? {
        b'"' => (true, b'"'),
        b'<' => (false, b'>'),
        _ => return None,
    };
    let end = s[1..].iter().position(|&c| c == close || c == b'\n')?;
    if s[1 + end] != close {
        return None;
    }
    Some(
        std::str::from_utf8(&s[1..1 + end])
            .map(|n| Directive {
                quote,
                next,
                spelling: n.to_string(),
            })
            .map_err(|_| "non-UTF-8 header name".to_string()),
    )
}

/// `text` with comments blanked out (newlines kept), skipping string and
/// character literals.
fn strip_comments(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let c = text[i];
        match c {
            b'/' if text.get(i + 1) == Some(&b'/') => {
                while i < text.len() && text[i] != b'\n' {
                    // A backslash-newline continues a line comment.
                    if text[i] == b'\\' && text.get(i + 1) == Some(&b'\n') {
                        out.push(b'\n');
                        i += 2;
                        continue;
                    }
                    out.push(b' ');
                    i += 1;
                }
            }
            b'/' if text.get(i + 1) == Some(&b'*') => {
                out.extend_from_slice(b"  ");
                i += 2;
                while i < text.len() && !(text[i] == b'*' && text.get(i + 1) == Some(&b'/')) {
                    out.push(if text[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
                if i < text.len() {
                    out.extend_from_slice(b"  ");
                    i += 2;
                }
            }
            b'"' | b'\'' => {
                // A literal ends at its closing quote on the same line. A
                // `'` without one nearby is a digit separator (`1'000`).
                let mut j = i + 1;
                let mut end = None;
                while j < text.len() && text[j] != b'\n' {
                    if text[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if text[j] == c {
                        end = Some(j);
                        break;
                    }
                    if c == b'\'' && j - i > 12 {
                        break;
                    }
                    j += 1;
                }
                match end {
                    Some(j) => {
                        out.extend_from_slice(&text[i..=j]);
                        i = j + 1;
                    }
                    None => {
                        out.push(c);
                        i += 1;
                    }
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn trim_start(s: &[u8]) -> &[u8] {
    let n = s
        .iter()
        .take_while(|c| matches!(c, b' ' | b'\t' | b'\r'))
        .count();
    &s[n..]
}

fn show(s: &[u8]) -> String {
    let line = s.split(|&b| b == b'\n').next().unwrap_or(b"");
    String::from_utf8_lossy(&line[..line.len().min(80)]).into_owned()
}

/// A place the compiler looks for a header.
#[derive(Clone, Debug)]
enum Place {
    /// A directory, and whether it's one of the compiler's own.
    Dir(PathBuf, bool),
    /// A framework directory: `Name/x.h` is `Name.framework/Headers/x.h`.
    Framework(PathBuf),
}

impl Place {
    fn file(&self, spelling: &str) -> Option<PathBuf> {
        match self {
            Place::Dir(d, _) => Some(d.join(spelling)),
            Place::Framework(d) => {
                let (name, rest) = spelling.split_once('/')?;
                Some(
                    d.join(format!("{name}.framework"))
                        .join("Headers")
                        .join(rest),
                )
            }
        }
    }
}

/// The paths the compiler tried and found nothing at, before each header
/// it read, for the compile of `source` that read `deps` (as the compiler
/// listed them, relative to `cwd` or absolute). `read` gives a file's
/// text. Errors if the compile can't be explained, or a file the
/// compiler would find appeared during the compile.
pub fn negatives(
    sp: &SearchPath,
    cwd: &Path,
    source: &str,
    deps: &[String],
    start: SystemTime,
    mut read: impl FnMut(&Path) -> Result<Vec<u8>, String>,
) -> Result<Vec<PathBuf>, String> {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let source = cwd.join(source);
    let files: Vec<PathBuf> = std::iter::once(source.clone())
        .chain(deps.iter().map(|d| cwd.join(d)))
        .collect();
    let read_set: HashSet<PathBuf> = files.iter().map(|f| canon(f)).collect();
    let mut includer_dirs: Vec<PathBuf> = Vec::new();
    for f in &files {
        if let Some(d) = f.parent() {
            if !includer_dirs.iter().any(|x| x == d) {
                includer_dirs.push(d.to_path_buf());
            }
        }
    }

    // What to look for, and from where: (includer directory, directive).
    let mut todo: Vec<(PathBuf, Directive)> = Vec::new();
    for (quote, f) in &sp.forced {
        let d = Directive {
            quote: *quote,
            next: false,
            spelling: f.clone(),
        };
        todo.push((cwd.to_path_buf(), d));
    }
    let mut seen_files = HashSet::default();
    let mut macros: Vec<(PathBuf, MacroUse)> = Vec::new();
    let mut defines: HashMap<String, Vec<String>> = HashMap::default();
    for (name, value) in &sp.defines {
        defines.entry(name.clone()).or_default().push(value.clone());
    }
    for f in &files {
        if !seen_files.insert(canon(f)) {
            continue;
        }
        let dir = f.parent().unwrap_or(cwd).to_path_buf();
        let scanned = scan(&read(f)?)?;
        for d in scanned.directives {
            todo.push((dir.clone(), d));
        }
        for m in scanned.macros {
            macros.push((dir.clone(), m));
        }
        for (name, value) in scanned.defines {
            defines.entry(name).or_default().push(value);
        }
    }
    // An include of a macro can name any file the macro is defined as
    // anywhere in the compile. A macro defined nowhere can't have been used
    // (the compiler rejects the include), so it adds nothing.
    for (dir, m) in macros {
        // Inside `#ifdef X` with `X` defined nowhere (not even by the
        // compiler): inactive.
        let defined = |g: &String| {
            defines.contains_key(g) || sp.predefined.as_ref().map_or(true, |p| p.contains(g))
        };
        if !m.guards.iter().all(defined) {
            continue;
        }
        if m.function_like {
            return Err(format!("include of a function-like macro: {}", m.context));
        }
        let (next, name) = (m.next, m.name);
        let mut pending = vec![(name.clone(), 0)];
        while let Some((m, depth)) = pending.pop() {
            for value in defines.get(&m).into_iter().flatten() {
                let v = value.as_bytes();
                match named(v, next) {
                    Some(d) => todo.push((dir.clone(), d?)),
                    None if v.is_empty() => {}
                    // `#define CONFIG OTHER_MACRO`.
                    None if depth < 8 && !v.is_empty() && identifier(v).len() == v.len() => {
                        pending.push((value.clone(), depth + 1));
                    }
                    _ => return Err(format!("include of macro {name}, defined as `{value}`")),
                }
            }
        }
    }

    let mut explained: HashSet<PathBuf> = HashSet::default();
    explained.insert(canon(&source));
    let mut missing: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut done: HashSet<(Option<PathBuf>, Directive)> = HashSet::default();
    let mut is_file: HashMap<PathBuf, bool> = HashMap::default();
    for (dir, d) in todo {
        if Path::new(&d.spelling).is_absolute() {
            explained.insert(canon(Path::new(&d.spelling)));
            continue;
        }
        let from = (d.quote || sp.msvc).then(|| dir.clone());
        if !done.insert((from, d.clone())) {
            continue;
        }
        let mut places: Vec<Place> = Vec::new();
        if d.quote {
            places.push(Place::Dir(dir.clone(), false));
            if sp.msvc {
                places.extend(includer_dirs.iter().map(|i| Place::Dir(i.clone(), false)));
            }
            places.extend(sp.quote.iter().map(|q| Place::Dir(q.clone(), false)));
        }
        places.extend(sp.dirs.iter().map(|(p, i)| Place::Dir(p.clone(), *i)));
        places.extend(sp.frameworks.iter().map(|f| Place::Framework(f.clone())));

        let mut found: Option<PathBuf> = None;
        for place in &places {
            let Some(path) = place.file(&d.spelling) else {
                continue;
            };
            let exists = *is_file
                .entry(path.clone())
                .or_insert_with(|| fs::metadata(&path).is_ok_and(|m| m.is_file()));
            if !exists {
                if let Place::Dir(dir, false) = place {
                    if found.is_none() || d.next {
                        missing.push((dir.clone(), PathBuf::from(&d.spelling)));
                    }
                }
                continue;
            }
            if let Ok(md) = fs::symlink_metadata(&path) {
                if changed_since(&md, start) {
                    return Err(format!("{} appeared during the compile", path.display()));
                }
            }
            let c = canon(&path);
            let was_read = read_set.contains(&c);
            match &found {
                None => {
                    if was_read {
                        explained.insert(c.clone());
                    }
                    found = Some(c);
                    // `#include_next` starts somewhere after the includer's
                    // directory, so every place is probed for it.
                    if !d.next && was_read {
                        break;
                    }
                }
                Some(first) if !d.next => {
                    // The first match wasn't read (an inactive directive?).
                    // If a later one was, the model is wrong.
                    if was_read {
                        return Err(format!(
                            "looking for {} finds {}, but the compiler read {}",
                            d.spelling,
                            first.display(),
                            c.display()
                        ));
                    }
                }
                Some(_) => {
                    if was_read {
                        explained.insert(c);
                    }
                }
            }
        }
    }
    for f in &files {
        if !explained.contains(&canon(f)) {
            return Err(format!(
                "can't tell how {} was found",
                f.strip_prefix(cwd).unwrap_or(f).display()
            ));
        }
    }
    Ok(shortest(missing))
}

/// The paths to probe for `missing` `(dir, spelling)` pairs: a missing
/// prefix shared by several (`include/bits` for all of `bits/*.h`) is one
/// probe instead of many; a single path is probed itself, so unrelated files
/// appearing nearby don't cause misses.
fn shortest(missing: Vec<(PathBuf, PathBuf)>) -> Vec<PathBuf> {
    let mut exists: HashMap<PathBuf, bool> = HashMap::default();
    let mut present = |p: &Path| -> bool {
        *exists
            .entry(p.to_path_buf())
            .or_insert_with(|| fs::symlink_metadata(p).is_ok())
    };
    let mut out = BTreeSet::new();
    let mut groups: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for (dir, rel) in missing {
        let full = dir.join(&rel);
        let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !plain {
            out.insert(full);
            continue;
        }
        // A missing search directory isn't collapsed: build scripts create
        // directories, and an unrelated file in a new one is no shadow.
        if !present(&dir) {
            out.insert(full);
            continue;
        }
        let mut p = dir;
        for c in rel.components() {
            p.push(c);
            if !present(&p) {
                break;
            }
        }
        groups.entry(p).or_default().insert(full);
    }
    for (prefix, paths) in groups {
        if paths.len() == 1 {
            out.extend(paths);
        } else {
            out.insert(prefix);
        }
    }
    // A recorded prefix makes longer ones redundant. Paths sort by
    // component, so the ones under a prefix follow it directly.
    let mut kept: Vec<PathBuf> = Vec::with_capacity(out.len());
    for p in out {
        if !kept.last().is_some_and(|k| p.starts_with(k)) {
            kept.push(p);
        }
    }
    kept
}

/// Whether a file was modified, or (on unix) created or moved, at or after `start`.
fn changed_since(md: &fs::Metadata, start: SystemTime) -> bool {
    if md.modified().map_or(true, |m| m >= start) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime = SystemTime::UNIX_EPOCH
            + std::time::Duration::new(md.ctime().max(0) as u64, md.ctime_nsec() as u32);
        if ctime >= start {
            return true;
        }
    }
    false
}

/// Whether none of `negatives` exist.
pub fn all_absent<'a>(negatives: impl IntoIterator<Item = &'a Path>) -> bool {
    negatives
        .into_iter()
        .all(|p| fs::symlink_metadata(p).is_err())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(quote: bool, next: bool, s: &str) -> Directive {
        Directive {
            quote,
            next,
            spelling: s.into(),
        }
    }

    #[test]
    fn finds_directives() {
        let text = b"#include \"a.h\"\n  #  include <b/c.h> // x\n#include_next <d.h>\n\
                     #import \"e.h\"\n#includes x\n#if __has_include(<f.h>) && defined(__has_include)\n\
                     #ifdef __has_include\n__has_include_next(\"g.h\")\n";
        assert_eq!(
            directives(text).unwrap(),
            [
                d(true, false, "a.h"),
                d(false, false, "b/c.h"),
                d(false, true, "d.h"),
                d(true, false, "e.h"),
                d(false, false, "f.h"),
                d(true, true, "g.h"),
            ]
        );
        // Macros: recorded with the definitions; function-like ones refused.
        let s = scan(b"#define CFG \"cfg.h\"\n#define F(x) <x>\n#include CFG\n").unwrap();
        assert_eq!(s.macros.len(), 1);
        assert_eq!(s.macros[0].name, "CFG");
        assert_eq!(s.defines, [("CFG".to_string(), "\"cfg.h\"".to_string())]);
        let s = scan(b"#ifdef CUSTOM\n#include F(CUSTOM)\n#endif\n#if defined(A)\n#else\n#include G\n#endif\n")
            .unwrap();
        assert!(s.macros[0].function_like);
        assert_eq!(s.macros[0].guards, ["CUSTOM"]);
        assert!(s.macros[1].guards.is_empty());
        // Comments and literals.
        let text = b"/* #include FOO\n * #include \"no.h\" */ #include \"yes.h\"\n\
                     // #include <no2.h>\n#include's protect themselves\nchar *s = \"/*\";\n\
                     int n = 1'000;\n#include <yes2.h> /* x */\n";
        assert_eq!(
            directives(text).unwrap(),
            [d(true, false, "yes.h"), d(false, false, "yes2.h")]
        );
    }

    fn directives(text: &[u8]) -> Result<Vec<Directive>, String> {
        scan(text).map(|s| s.directives)
    }

    #[test]
    fn probes_earlier_places() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        for dir in ["src", "first", "inc/sub", "sys/bits"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let files = [
            (
                "src/x.c",
                "#include \"sub/h.h\"\n#include <stdio.h>\n#if __has_include(<opt.h>)\n#endif\n#define CFG <cfg.h>\n#if 0\n#include CFG\n#include NOWHERE\n#endif\n#ifdef CUSTOM\n#include F(CUSTOM)\n#endif\n",
            ),
            ("inc/sub/h.h", "#include \"near.h\"\n"),
            ("inc/sub/near.h", ""),
            ("sys/stdio.h", "#include <bits/t.h>\n#include <bits/u.h>\n"),
            ("sys/bits/t.h", ""),
            ("sys/bits/u.h", ""),
        ];
        for (f, text) in files {
            fs::write(root.join(f), text).unwrap();
        }
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        let sp = SearchPath {
            dirs: vec![
                (root.join("first"), false),
                (root.join("inc"), false),
                (root.join("sys"), true),
            ],
            predefined: Some(HashSet::default()),
            ..SearchPath::default()
        };
        let deps: Vec<String> = files[1..].iter().map(|(f, _)| f.to_string()).collect();
        let read = |p: &Path| Ok(fs::read(p).unwrap());
        let neg = negatives(&sp, root, "src/x.c", &deps, later, read).unwrap();
        let rel: Vec<_> = neg
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            rel,
            [
                // `<bits/*.h>` before `sys`: one probe for the directory.
                "first/bits",
                "first/cfg.h",
                "first/opt.h",
                "first/stdio.h",
                "first/sub/h.h",
                "inc/bits",
                "inc/cfg.h",
                "inc/opt.h",
                "inc/stdio.h",
                // `"sub/h.h"` looks next to the source first.
                "src/sub/h.h",
            ],
            "{rel:?}"
        );

        // A listed header no directive leads to isn't stored.
        fs::write(root.join("inc/stray.h"), "").unwrap();
        let mut deps = deps;
        deps.push("inc/stray.h".into());
        assert!(negatives(&sp, root, "src/x.c", &deps, later, read).is_err());
    }
}
