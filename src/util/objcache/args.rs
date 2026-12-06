//! Which compiler invocations the cache handles, and what they read and write.
//!
//! The rule is an allow-list of shapes: one source file compiled with `-c`
//! (`/c`) to one object. Anything else, or anything with an option whose
//! effect the cache can't see (extra output files, profile data, plugins,
//! response files, precompiled headers, LTO, ...), is passed straight to the
//! compiler.

use std::ffi::OsString;
use std::path::Path;

/// The argument syntax a compiler takes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Family {
    /// gcc and clang, including cross compilers (`aarch64-linux-gnu-gcc`).
    Gnu,
    /// MSVC `cl.exe`.
    Msvc,
}

/// The compiler names the cache puts shims in front of, given a file name
/// (with `.exe` on Windows).
///
/// gcc-style: `cc`, `c++`, `gcc`, `g++`, `clang`, `clang++`, optionally
/// with a target prefix ending in `-` (`aarch64-linux-gnu-gcc`, `musl-gcc`)
/// and a version suffix (`gcc-14`, `clang-18.1`). MSVC: `cl.exe`.
/// clang-cl is not shimmed (its `/clang:` options are not parsed).
pub fn family_for(file_name: &str) -> Option<Family> {
    let lower = file_name.to_ascii_lowercase();
    let stem = match lower.strip_suffix(".exe") {
        Some(stem) => stem,
        None if cfg!(windows) => return None,
        None => lower.as_str(),
    };
    if stem == "cl" {
        return cfg!(windows).then_some(Family::Msvc);
    }
    // Strip a version suffix: `-14`, `-18.1`.
    let mut base = stem;
    if let Some((head, tail)) = stem.rsplit_once('-') {
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit() || c == '.') {
            base = head;
        }
    }
    let tool = match base.rsplit_once('-') {
        Some((prefix, tool)) if !prefix.is_empty() => tool,
        _ => base,
    };
    matches!(tool, "cc" | "c++" | "gcc" | "g++" | "clang" | "clang++").then_some(Family::Gnu)
}

/// A compiler invocation the cache can handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub family: Family,
    /// Every argument, in order.
    pub args: Vec<String>,
    /// The source file, as written (relative to the working directory or absolute).
    pub source: String,
    /// The object file, as written or as the compiler would derive it.
    pub output: String,
    /// The index in `args` of the `-o`/`/Fo` value, if it was given.
    pub output_arg: Option<usize>,
    /// The source is assembly, so `.incbin`/`.include` could read files the
    /// dependency file doesn't list.
    pub assembly: bool,
    /// The dependency file the caller asked for (gcc `-MD -MF <file>`).
    pub depfile: Option<String>,
    /// The index in `args` of the `-MF` value.
    pub depfile_arg: Option<usize>,
}

/// The result of looking at a command line.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    Cacheable(Invocation),
    /// Run the compiler as is; the reason is for the log.
    PassThrough(&'static str),
}

use Parsed::PassThrough;

pub fn parse(family: Family, args: &[OsString]) -> Parsed {
    let mut utf8 = Vec::with_capacity(args.len());
    for arg in args {
        match arg.to_str() {
            Some(s) => utf8.push(s.to_string()),
            None => return PassThrough("non-UTF-8 argument"),
        }
    }
    match family {
        Family::Gnu => parse_gnu(utf8),
        Family::Msvc => parse_msvc(utf8),
    }
}

/// gcc/clang options that take the next argument as their value.
pub(super) const GNU_SEPARATE: &[&str] = &[
    "-I",
    "-isystem",
    "-iquote",
    "-idirafter",
    "-include",
    "-imacros",
    "-iprefix",
    "-iwithprefix",
    "-iwithprefixbefore",
    "-isysroot",
    "-iframework",
    "-imultilib",
    "-cxx-isystem",
    "-F",
    "-D",
    "-U",
    "-target",
    "-MT",
    "-MQ",
    "-Xlinker",
    "-mllvm",
    "-A",
    "--param",
    "-aux-info",
    "-dumpdir",
    "-dumpbase",
    "-dumpbase-ext",
    "--sysroot",
    "-T",
    "-u",
    "-z",
    "-L",
    "-e",
    "-resource-dir",
    "-ivfsoverlay",
];

/// gcc/clang options (exact) that make an invocation uncacheable.
const GNU_PASS_EXACT: &[(&str, &str)] = &[
    ("-E", "preprocess only (-E)"),
    ("-S", "assembly output (-S)"),
    ("-M", "dependency output only (-M)"),
    ("-MM", "dependency output only (-MM)"),
    ("-MG", "-MG"),
    ("-MMD", "-MMD (system headers not listed)"),
    ("-v", "verbose (-v)"),
    ("-###", "-###"),
    ("-fsyntax-only", "-fsyntax-only"),
    ("-gsplit-dwarf", "split DWARF (extra .dwo output)"),
    ("--coverage", "coverage"),
    ("-ftest-coverage", "coverage"),
    ("-fprofile-arcs", "coverage"),
    ("-emit-llvm", "LLVM IR output"),
    ("-fstack-usage", "extra .su output"),
    ("-wrapper", "-wrapper"),
    ("-Xclang", "-Xclang"),
    ("-Xpreprocessor", "-Xpreprocessor"),
    ("-Xassembler", "-Xassembler"),
    ("--serialize-diagnostics", "serialized diagnostics"),
    ("-include-pch", "precompiled header"),
];

/// gcc/clang option prefixes that make an invocation uncacheable.
const GNU_PASS_PREFIX: &[(&str, &str)] = &[
    ("-save-temps", "-save-temps"),
    ("-fprofile", "profile data"),
    ("-fauto-profile", "profile data"),
    ("-fcs-profile", "profile data"),
    ("-flto", "LTO"),
    ("-fembed-bitcode", "embedded bitcode"),
    ("-fdump-", "-fdump-*"),
    ("-fcallgraph-info", "extra .ci output"),
    ("-ftime-trace", "time trace output"),
    ("-fsave-optimization-record", "optimization record output"),
    ("-fopt-info", "-fopt-info"),
    ("-fplugin", "compiler plugin"),
    ("-specs", "spec file"),
    ("-B", "-B (alternate compiler programs)"),
    ("-Wp,", "-Wp,"),
    ("-fmodules", "clang modules"),
    ("-fmodule-", "clang modules"),
    ("-fimplicit-module", "clang modules"),
    ("-fprebuilt-module", "clang modules"),
    ("-fcxx-modules", "clang modules"),
    ("-fpch-", "precompiled header"),
    ("-MJ", "compilation database output"),
    ("-fsanitize-ignorelist", "sanitizer list file"),
    ("-fsanitize-blacklist", "sanitizer list file"),
    ("--config", "clang config file"),
];

/// Source file extensions gcc/clang compile by default, and whether they are assembly.
fn gnu_source_kind(path: &str) -> Option<bool> {
    let ext = Path::new(path).extension()?.to_str()?;
    match ext {
        "c" | "cc" | "cp" | "cxx" | "cpp" | "CPP" | "c++" | "C" | "m" | "mm" | "M" | "i" | "ii"
        | "mi" | "mii" => Some(false),
        "S" | "sx" | "s" => Some(true),
        _ => None,
    }
}

/// `-x` languages, and whether they are assembly.
fn gnu_language_kind(lang: &str) -> Option<bool> {
    match lang {
        "c" | "c++" | "objective-c" | "objective-c++" | "cpp-output" | "c++-cpp-output" => {
            Some(false)
        }
        "assembler" | "assembler-with-cpp" => Some(true),
        _ => None,
    }
}

fn parse_gnu(args: Vec<String>) -> Parsed {
    let mut compile = false;
    let mut output = None;
    let mut depfile = None;
    let mut md = false;
    let mut lang: Option<String> = None;
    let mut inputs: Vec<(usize, Option<String>)> = Vec::new();
    let mut arches = 0;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('@') {
            return PassThrough("response file");
        }
        if a == "-" {
            return PassThrough("input from stdin");
        }
        if !a.starts_with('-') {
            inputs.push((i, lang.clone()));
            i += 1;
            continue;
        }
        if let Some(&(_, why)) = GNU_PASS_EXACT.iter().find(|(o, _)| *o == a) {
            return PassThrough(why);
        }
        if let Some(&(_, why)) = GNU_PASS_PREFIX.iter().find(|(p, _)| a.starts_with(p)) {
            return PassThrough(why);
        }
        let value = |i: usize| args.get(i + 1).map(|_| i + 1);
        match a {
            "-c" => compile = true,
            "-o" => match value(i) {
                Some(v) => {
                    output = Some(v);
                    i += 1;
                }
                None => return PassThrough("-o without a value"),
            },
            "-x" => match args.get(i + 1) {
                Some(l) => {
                    lang = (l != "none").then(|| l.clone());
                    i += 1;
                }
                None => return PassThrough("-x without a value"),
            },
            "-MD" => md = true,
            "-MF" => match value(i) {
                Some(v) => {
                    depfile = Some(v);
                    i += 1;
                }
                None => return PassThrough("-MF without a value"),
            },
            "-arch" => {
                arches += 1;
                i += 1;
            }
            _ if a.starts_with("-o") => output = Some(i),
            _ if a.starts_with("-MF") => depfile = Some(i),
            _ if a.starts_with("-x") => {
                let l = &a[2..];
                lang = (l != "none").then(|| l.to_string());
            }
            _ if a.starts_with("-Wa,") => {
                // Assembler options that read files or write listings.
                let risky = a[4..].split(',').any(|p| {
                    p.starts_with("-a")
                        || p.starts_with("--MD")
                        || p == "-o"
                        || p.starts_with("-I")
                        || p.starts_with('@')
                });
                if risky {
                    return PassThrough("assembler option with extra files");
                }
            }
            _ if GNU_SEPARATE.contains(&a) => i += 1,
            _ => {}
        }
        i += 1;
    }
    if !compile {
        return PassThrough("not a compile (no -c)");
    }
    if arches > 1 {
        return PassThrough("several -arch");
    }
    let (source_idx, source_lang) = match inputs.as_slice() {
        [one] => one.clone(),
        [] => return PassThrough("no input file"),
        _ => return PassThrough("several input files"),
    };
    let source = args[source_idx].clone();
    let assembly = match source_lang {
        Some(l) => match gnu_language_kind(&l) {
            Some(asm) => asm,
            None => return PassThrough("unsupported -x language"),
        },
        None => match gnu_source_kind(&source) {
            Some(asm) => asm,
            None => return PassThrough("unknown source file type"),
        },
    };
    // The value of `-o`/`-MF`: either the next argument or the rest of this one.
    let attached = |idx: usize, flag: &str| -> (String, usize) {
        if args[idx].starts_with(flag) && args[idx] != flag {
            (args[idx][flag.len()..].to_string(), idx)
        } else {
            (args[idx].clone(), idx)
        }
    };
    let (output, output_arg) = match output {
        Some(idx) => {
            let (o, idx) = attached(idx, "-o");
            (o, Some(idx))
        }
        None => {
            // gcc writes `<stem>.o` in the working directory.
            let stem = match Path::new(&source).file_stem().and_then(|s| s.to_str()) {
                Some(stem) => stem,
                None => return PassThrough("no output name"),
            };
            (format!("{stem}.o"), None)
        }
    };
    if output == "-" || output.is_empty() {
        return PassThrough("object written to stdout");
    }
    let (depfile, depfile_arg) = match (md, depfile) {
        (true, Some(idx)) => {
            let (d, idx) = attached(idx, "-MF");
            (Some(d), Some(idx))
        }
        (true, None) => return PassThrough("-MD without -MF"),
        (false, Some(_)) => return PassThrough("-MF without -MD"),
        (false, None) => (None, None),
    };
    Parsed::Cacheable(Invocation {
        family: Family::Gnu,
        args,
        source,
        output,
        output_arg,
        assembly,
        depfile,
        depfile_arg,
    })
}

/// `cl.exe` option prefixes (after `/` or `-`) that make an invocation uncacheable.
const MSVC_PASS_PREFIX: &[(&str, &str)] = &[
    ("Zi", "PDB debug info (/Zi)"),
    ("ZI", "PDB debug info (/ZI)"),
    ("Yc", "precompiled header"),
    ("Yu", "precompiled header"),
    ("Fp", "precompiled header"),
    ("GL", "whole-program optimization (/GL)"),
    ("link", "linking"),
    ("MP", "parallel compile (/MP)"),
    ("Fa", "assembly listing"),
    ("FA", "assembly listing"),
    ("Fm", "map file"),
    ("Fe", "linking"),
    ("FR", "browse info"),
    ("Fr", "browse info"),
    ("Fi", "preprocessed output"),
    ("doc", "XML documentation"),
    ("sourceDependencies", "source dependencies output"),
    ("showIncludes", "/showIncludes"),
    ("analyze", "code analysis output"),
    ("clr", "/clr"),
    ("experimental:module", "C++ modules"),
    ("ifc", "C++ modules"),
    ("headerUnit", "C++ modules"),
    ("interface", "C++ modules"),
    ("internalPartition", "C++ modules"),
    ("reference", "C++ modules"),
    ("exportHeader", "C++ modules"),
    ("translateInclude", "C++ modules"),
    ("Zs", "syntax check only"),
    ("B1", "alternate compiler passes"),
    ("B2", "alternate compiler passes"),
    ("Bx", "alternate compiler passes"),
    ("LD", "linking"),
    ("LN", "linking"),
    ("d1", "internal compiler option"),
    ("d2", "internal compiler option"),
];

/// `cl.exe` options (exact, after `/` or `-`) that may take their value as the next argument.
pub(super) const MSVC_SEPARATE: &[&str] = &["I", "D", "U", "FI", "AI", "FU", "external:I"];

/// `cl.exe` options (exact, after `/` or `-`) that make an invocation uncacheable.
const MSVC_PASS_EXACT: &[(&str, &str)] = &[
    ("E", "preprocess only"),
    ("EP", "preprocess only"),
    ("P", "preprocess to file"),
];

fn msvc_source(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("c" | "cc" | "cpp" | "cxx" | "c++"))
}

fn parse_msvc(args: Vec<String>) -> Parsed {
    let mut compile = false;
    let mut output: Option<(String, usize)> = None;
    let mut inputs: Vec<(String, usize)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('@') {
            return PassThrough("response file");
        }
        let opt = a.strip_prefix('/').or_else(|| a.strip_prefix('-'));
        let Some(opt) = opt else {
            if !msvc_source(a) {
                return PassThrough("not a C/C++ source file");
            }
            inputs.push((a.to_string(), i));
            i += 1;
            continue;
        };
        if opt == "c" {
            compile = true;
        } else if MSVC_SEPARATE.contains(&opt) {
            i += 1;
        } else if let Some(rest) = opt.strip_prefix("Fo") {
            let rest = rest.strip_prefix(':').unwrap_or(rest);
            if rest.is_empty() {
                match args.get(i + 1) {
                    Some(v) => {
                        output = Some((v.clone(), i + 1));
                        i += 1;
                    }
                    None => return PassThrough("/Fo without a value"),
                }
            } else {
                output = Some((rest.to_string(), i));
            }
        } else if let Some(file) = opt.strip_prefix("Tc").or_else(|| opt.strip_prefix("Tp")) {
            if file.is_empty() {
                return PassThrough("/Tc or /Tp without a file");
            }
            inputs.push((file.to_string(), i));
        } else if let Some(&(_, why)) = MSVC_PASS_EXACT
            .iter()
            .find(|(o, _)| *o == opt)
            .or_else(|| MSVC_PASS_PREFIX.iter().find(|(p, _)| opt.starts_with(p)))
        {
            return PassThrough(why);
        }
        i += 1;
    }
    if !compile {
        return PassThrough("not a compile (no /c)");
    }
    let (source, _) = match inputs.as_slice() {
        [one] => one.clone(),
        [] => return PassThrough("no input file"),
        _ => return PassThrough("several input files"),
    };
    let stem = Path::new(&source)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("out")
        .to_string();
    let (output, output_arg) = match output {
        Some((o, _)) if o.ends_with('\\') || o.ends_with('/') => {
            return PassThrough("/Fo names a directory");
        }
        Some((o, idx)) => (o, Some(idx)),
        None => (format!("{stem}.obj"), None),
    };
    Parsed::Cacheable(Invocation {
        family: Family::Msvc,
        args,
        source,
        output,
        output_arg,
        assembly: false,
        depfile: None,
        depfile_arg: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gnu(args: &[&str]) -> Parsed {
        parse(
            Family::Gnu,
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
        )
    }

    fn msvc(args: &[&str]) -> Parsed {
        parse(
            Family::Msvc,
            &args.iter().map(OsString::from).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn names() {
        let gnu_names = [
            "cc",
            "c++",
            "gcc",
            "g++",
            "clang",
            "clang++",
            "gcc-14",
            "clang-18.1",
            "aarch64-linux-gnu-gcc",
            "x86_64-w64-mingw32-g++",
            "musl-gcc",
        ];
        for name in gnu_names {
            let name = if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            };
            assert_eq!(family_for(&name), Some(Family::Gnu), "{name}");
        }
        for name in [
            "cargo",
            "ccache",
            "sccache",
            "distcc",
            "gcc-ar",
            "clang-format",
            "c++filt",
            "icc",
            "nvcc",
            "clang-cl",
            "-gcc",
            "x86_64-linux-gnu-gcc-ar",
        ] {
            assert_eq!(family_for(name), None, "{name}");
            assert_eq!(family_for(&format!("{name}.exe")), None, "{name}");
        }
        assert_eq!(family_for("cl.exe"), cfg!(windows).then_some(Family::Msvc));
    }

    #[test]
    fn cc_rs_style_compile() {
        let Parsed::Cacheable(inv) = gnu(&[
            "-O0",
            "-ffunction-sections",
            "-g",
            "-I",
            "/out/include",
            "-Wall",
            "-DFOO=1",
            "-o",
            "/out/abc-x.o",
            "-c",
            "src/x.c",
        ]) else {
            panic!()
        };
        assert_eq!(inv.source, "src/x.c");
        assert_eq!(inv.output, "/out/abc-x.o");
        assert_eq!(inv.output_arg, Some(8));
        assert!(!inv.assembly);
        assert_eq!(inv.depfile, None);
    }

    #[test]
    fn cmake_style_compile_with_depfile() {
        let Parsed::Cacheable(inv) = gnu(&[
            "-DX",
            "-isystem",
            "/usr/x",
            "-MD",
            "-MT",
            "CMakeFiles/a.dir/a.c.o",
            "-MF",
            "CMakeFiles/a.dir/a.c.o.d",
            "-o",
            "CMakeFiles/a.dir/a.c.o",
            "-c",
            "/src/a.c",
        ]) else {
            panic!()
        };
        assert_eq!(inv.depfile.as_deref(), Some("CMakeFiles/a.dir/a.c.o.d"));
        assert_eq!(inv.depfile_arg, Some(7));
        assert_eq!(inv.output, "CMakeFiles/a.dir/a.c.o");

        let Parsed::Cacheable(inv) = gnu(&["-MD", "-MFdeps.d", "-oout.o", "-c", "a.S"]) else {
            panic!()
        };
        assert_eq!(inv.depfile.as_deref(), Some("deps.d"));
        assert_eq!(inv.output, "out.o");
        assert!(inv.assembly);
    }

    #[test]
    fn derived_output_and_languages() {
        let Parsed::Cacheable(inv) = gnu(&["-c", "dir/x.cpp"]) else {
            panic!()
        };
        assert_eq!(inv.output, "x.o");
        assert_eq!(inv.output_arg, None);
        let Parsed::Cacheable(inv) = gnu(&["-x", "assembler-with-cpp", "-c", "a.asm", "-o", "a.o"])
        else {
            panic!()
        };
        assert!(inv.assembly);
        assert!(matches!(
            gnu(&["-x", "c-header", "-c", "a.h", "-o", "a.gch"]),
            PassThrough(_)
        ));
    }

    #[test]
    fn pass_through() {
        let cases: &[&[&str]] = &[
            &["x.o", "y.o", "-o", "exe"],
            &["-c", "a.c", "b.c"],
            &["-E", "a.c"],
            &["-c", "a.c", "-o", "-"],
            &["@args.rsp"],
            &["-c", "a.c", "-fprofile-generate"],
            &["-c", "a.c", "-flto=thin"],
            &["-c", "a.c", "-save-temps=obj"],
            &["-c", "a.c", "-gsplit-dwarf"],
            &["-c", "a.c", "-MMD", "-MF", "a.d"],
            &["-c", "a.c", "-MD"],
            &["-c", "-"],
            &["-c", "a.c", "-Wa,-adhln=a.lst"],
            &["-c", "a.c", "-Xclang", "-foo"],
            &["-c", "a.c", "-arch", "x86_64", "-arch", "arm64"],
            &["-c", "a.unknown"],
            &["--version"],
            &["-dumpmachine"],
            &["-c", "a.c", "-o"],
        ];
        for args in cases {
            assert!(matches!(gnu(args), PassThrough(_)), "{args:?}");
        }
        // Option values are not inputs.
        assert!(matches!(
            gnu(&["-c", "a.c", "-include", "pre.h", "-I", "inc", "-D", "X"]),
            Parsed::Cacheable(_)
        ));
        assert!(matches!(
            gnu(&["-c", "a.c", "-Wa,--noexecstack"]),
            Parsed::Cacheable(_)
        ));
    }

    #[test]
    fn msvc_shapes() {
        let Parsed::Cacheable(inv) = msvc(&[
            "-nologo",
            "-MD",
            "-Z7",
            "-Brepro",
            "-EHsc",
            "-I",
            "inc",
            "-W4",
            "-Fo:out\\x.obj",
            "-c",
            "x.c",
        ]) else {
            panic!()
        };
        assert_eq!(inv.output, "out\\x.obj");
        assert_eq!(inv.source, "x.c");
        let Parsed::Cacheable(inv) = msvc(&["/c", "/Tpweird.inl", "/Fo", "w.obj"]) else {
            panic!()
        };
        assert_eq!(inv.source, "weird.inl");
        assert_eq!(inv.output, "w.obj");
        assert_eq!(inv.output_arg, Some(3));
        for args in [
            &["/c", "x.c", "/Zi"][..],
            &["/c", "x.c", "/Yuall.h"],
            &["/c", "x.c", "/GL"],
            &["x.c", "/link", "foo.lib"],
            &["/c", "x.c", "y.c"],
            &["/c", "x.c", "/Foout\\"],
            &["/c", "x.c", "/showIncludes"],
            &["/E", "x.c"],
            &["/c", "x.obj"],
        ] {
            assert!(matches!(msvc(args), PassThrough(_)), "{args:?}");
        }
    }
}
