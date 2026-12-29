//! Build platforms for Odin source. A platform set is one `i64`: the low 32
//! bits mark operating systems, the high 32 bits mark architectures. A file or
//! definition is built for a platform when both halves intersect, and `ALL`
//! (every bit) means "no restriction".
//!
//! Sets come from three places: a `_linux` / `_windows_amd64` file-name suffix,
//! `#+build` lines at the top of a file, and `when ODIN_OS == .X` blocks. They
//! are combined by intersection. Union and complement are exact for a single
//! half and approximate across halves, which is enough to tell
//! `event_linux.odin` from `event_windows.odin`.

pub const ALL: i64 = -1;

const OS: &[&str] =
    &["windows", "linux", "darwin", "freebsd", "openbsd", "netbsd", "haiku", "wasi", "js", "orca", "essence", "freestanding"];
/// The first `ODIN_ARCH` names are Odin's; the rest are only used for C
/// (`arch/<name>/` directories and `CONFIG_<NAME>` / `__<name>__` conditions).
const ARCH: &[&str] = &[
    "amd64", "i386", "arm32", "arm64", "wasm32", "wasm64p32", "riscv64", "ppc", "mips", "s390", "loongarch", "sparc",
    "alpha", "m68k", "sh", "xtensa", "arc", "csky", "hexagon", "nios2", "openrisc", "parisc", "microblaze", "um",
];
const ODIN_ARCH: usize = 7;

pub fn mk(os: u32, arch: u32) -> i64 {
    (((arch as u64) << 32) | os as u64) as i64
}

fn halves(p: i64) -> (u32, u32) {
    let u = p as u64;
    (u as u32, (u >> 32) as u32)
}

/// Is there a platform in both sets?
pub fn intersects(a: i64, b: i64) -> bool {
    let (ao, aa) = halves(a & b);
    ao != 0 && aa != 0
}

/// The complement of a set. Exact when the set restricts one half only;
/// otherwise unrestricted, which is the safe answer.
pub fn not(p: i64) -> i64 {
    let (o, a) = halves(p);
    if a == u32::MAX {
        mk(!o & ((1u32 << OS.len()) - 1), u32::MAX)
    } else if o == u32::MAX {
        mk(u32::MAX, !a & ((1u32 << ARCH.len()) - 1))
    } else {
        ALL
    }
}

/// A platform name (case-insensitive) as a set: an OS, an architecture, or
/// `os/arch`.
pub fn named(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase();
    if let Some((o, a)) = s.split_once('/') {
        return Some(named(o)? & named(a)?);
    }
    if let Some(i) = OS.iter().position(|n| *n == s) {
        return Some(mk(1 << i, u32::MAX));
    }
    // Common spellings of the same thing.
    let s = match s.as_str() {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "arm32",
        "riscv" => "riscv64",
        "powerpc" | "ppc64" => "ppc",
        "x86" => return Some(named("amd64")? | named("i386")?),
        _ => s.as_str(),
    };
    ARCH.iter().position(|n| *n == s).map(|j| mk(u32::MAX, 1 << j))
}

/// The platform set of a file from its path: Odin file-name suffixes, and for
/// C the `arch/<name>/` directory (Linux kernel layout, also `tools/arch/`).
pub fn from_path(lang: crate::lang::Lang, rel: &str) -> i64 {
    match lang {
        crate::lang::Lang::Odin => from_file_name(rel),
        crate::lang::Lang::C => from_arch_dir(rel),
        _ => ALL,
    }
}

fn from_arch_dir(rel: &str) -> i64 {
    let parts: Vec<&str> = rel.split('/').collect();
    for w in parts.windows(2) {
        if w[0] == "arch" {
            return named(w[1]).filter(|p| *p != ALL).unwrap_or(ALL);
        }
    }
    ALL
}

fn macro_platform(m: &str) -> Option<i64> {
    let os = |n: &str| named(n);
    Some(match m {
        "_WIN32" | "_WIN64" | "WIN32" | "__WIN32__" | "__CYGWIN__" | "__MINGW32__" => os("windows")?,
        "__linux__" | "__linux" | "__gnu_linux__" => os("linux")?,
        "__APPLE__" | "__MACH__" => os("darwin")?,
        "__FreeBSD__" => os("freebsd")?,
        "__OpenBSD__" => os("openbsd")?,
        "__NetBSD__" => os("netbsd")?,
        "__EMSCRIPTEN__" => os("js")?,
        "__unix__" | "__unix" => {
            ["linux", "darwin", "freebsd", "openbsd", "netbsd", "haiku"].iter().try_fold(mk(0, u32::MAX), |a, n| Some(a | os(n)?))?
        }
        "__x86_64__" | "__amd64__" | "__x86_64" | "_M_X64" | "_M_AMD64" | "CONFIG_X86_64" => named("amd64")?,
        "__i386__" | "_M_IX86" | "CONFIG_X86_32" => named("i386")?,
        "CONFIG_X86" => named("x86")?,
        "__aarch64__" | "_M_ARM64" | "CONFIG_ARM64" => named("arm64")?,
        "__arm__" | "_M_ARM" | "CONFIG_ARM" => named("arm32")?,
        "__riscv" | "CONFIG_RISCV" => named("riscv64")?,
        "__powerpc__" | "__ppc__" | "__PPC64__" | "CONFIG_PPC" | "CONFIG_PPC64" | "CONFIG_PPC32" => named("ppc")?,
        "__mips__" | "CONFIG_MIPS" => named("mips")?,
        "__s390x__" | "__s390__" | "CONFIG_S390" => named("s390")?,
        "CONFIG_LOONGARCH" => named("loongarch")?,
        "CONFIG_SPARC" => named("sparc")?,
        "CONFIG_M68K" => named("m68k")?,
        "CONFIG_XTENSA" => named("xtensa")?,
        _ => return None,
    })
}

/// The platforms where "macro `m` is defined" holds, when it is a platform macro.
pub fn c_macro(m: &str) -> Option<i64> {
    macro_platform(m)
}

/// The platform this process runs on, as a single (os, arch) pair.
pub fn host() -> i64 {
    let os = named(std::env::consts::OS).unwrap_or(mk(1 << 1, u32::MAX));
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "i386",
        "arm" => "arm32",
        a => a,
    };
    os & named(arch).unwrap_or(mk(u32::MAX, 1))
}

/// Human-readable form of a restricted set: `linux,darwin` or `amd64`.
pub fn describe(p: i64) -> Option<String> {
    if p == ALL {
        return None;
    }
    let (o, a) = halves(p);
    let list = |names: &[&str], bits: u32| -> String {
        names.iter().enumerate().filter(|(i, _)| bits & (1 << i) != 0).map(|(_, n)| *n).collect::<Vec<_>>().join(",")
    };
    let os = if o == u32::MAX || o == (1u32 << OS.len()) - 1 { String::new() } else { list(OS, o) };
    let ar = if a == u32::MAX || a == (1u32 << ARCH.len()) - 1 { String::new() } else { list(ARCH, a) };
    match (os.is_empty(), ar.is_empty()) {
        (true, true) => None,
        (false, true) => Some(os),
        (true, false) => Some(ar),
        (false, false) => Some(format!("{os}/{ar}")),
    }
}

/// The set a file name restricts the file to: `x_linux.odin`,
/// `x_amd64.odin`, `x_windows_arm64.odin`.
pub fn from_file_name(rel: &str) -> i64 {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    let stem = file.strip_suffix(".odin").unwrap_or(file).to_lowercase();
    let toks: Vec<&str> = stem.split('_').collect();
    if toks.len() < 2 {
        return ALL;
    }
    let last = toks[toks.len() - 1];
    if !OS.contains(&last) && !ARCH[..ODIN_ARCH].contains(&last) {
        return ALL;
    }
    let prev = if toks.len() >= 3 { Some(toks[toks.len() - 2]) } else { None };
    match named(last) {
        Some(l) if ARCH[..ODIN_ARCH].contains(&last) => match prev.and_then(|p| OS.contains(&p).then(|| named(p)).flatten()) {
            Some(o) => o & l,
            None => l,
        },
        Some(l) => l,
        None => ALL,
    }
}

/// The combined set of the `#+build` lines at the top of a file. Commas mean
/// "or", spaces mean "and", `!` negates; several lines are all required.
pub fn from_build_tags(src: &[u8]) -> i64 {
    let mut set = ALL;
    for line in src.split(|&b| b == b'\n').take(40) {
        let l = String::from_utf8_lossy(line);
        let l = l.trim();
        if l.starts_with("package") {
            break;
        }
        let rest = match l.strip_prefix("#+build").or_else(|| l.strip_prefix("//+build")) {
            Some(r) if r.starts_with(char::is_whitespace) => r,
            _ => continue,
        };
        let mut any = 0i64;
        let mut known = false;
        for alt in rest.split(',') {
            let mut all = ALL;
            for tok in alt.split_whitespace() {
                let (neg, name) = match tok.strip_prefix('!') {
                    Some(n) => (true, n),
                    None => (false, tok),
                };
                if name == "ignore" {
                    all &= if neg { ALL } else { 0 };
                } else if let Some(m) = named(name) {
                    all &= if neg { not(m) } else { m };
                }
            }
            known |= all != ALL;
            any |= all;
        }
        if known {
            set &= any;
        }
    }
    set
}

/// A name used in a `when` condition: `.Linux` is the OS `linux`.
pub fn when_operand(var: &str, member: &str) -> Option<i64> {
    let m = named(member)?;
    match var {
        "ODIN_OS" if OS.contains(&member.to_lowercase().as_str()) => Some(m),
        "ODIN_ARCH" if ARCH.contains(&member.to_lowercase().as_str()) => Some(m),
        _ => None,
    }
}
