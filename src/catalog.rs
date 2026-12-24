//! what dl-u knows about. an `Entry` is a row in the middle pane; its
//! `Source` says how to turn it into downloadable `Item`s (see `resolve.rs`).

use anyhow::Result;
use std::{fs, io::Write, path::PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    None,
    Sha256(String),
    /// url of a sums file, fetched when the download starts
    Sidecar(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// streamed to disk, resumable
    File,
    /// small text file written into the project dir
    Text,
    /// text + strip front matter + fill in year/name
    License,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub name: String,
    pub url: String,
    pub size: Option<u64>,
    pub sum: Check,
    pub kind: Kind,
}

#[derive(Clone, Debug)]
pub enum Source {
    /// nothing to look up, enter downloads it
    Direct(Item),
    /// `dir` + `sums` is a checksum file listing the images sitting next to it
    Sums { dir: &'static str, sums: &'static str },
    /// `index` lists version dirs; take the newest `keep`, then like `Sums`.
    /// `{v}` = version, `{n}` = version without dots
    Versioned { index: &'static str, sub: &'static str, sums: &'static str, keep: usize },
    Alpine,
    Gentoo { list: &'static str },
    Fedora,
    Nixos,
    Kernel,
    /// directory listing with `<stem>-<version>.tar.*` files
    Tarballs { index: &'static str, stem: &'static str, sidecar: bool },
    /// gcc: `<stem>-<version>/<stem>-<version>.tar.xz`
    TarballDirs { index: &'static str, stem: &'static str },
    Nasm,
    /// owner/repo
    Github(String),
    /// the "+ add repo" row
    Prompt,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub desc: String,
    pub src: Source,
}

/// extra rows fetched the first time a category is opened
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Loader {
    Spdx,
    Gitignore,
    Gitattributes,
}

pub struct Category {
    pub name: &'static str,
    pub entries: Vec<Entry>,
    pub loader: Option<Loader>,
}

fn e(name: &str, desc: &str, src: Source) -> Entry {
    Entry { name: name.into(), desc: desc.into(), src }
}

pub fn raw_text(name: &str, url: String, kind: Kind) -> Source {
    Source::Direct(Item { name: name.into(), url, size: None, sum: Check::None, kind })
}

pub fn gh_entry(repo: &str) -> Entry {
    e(repo, "latest release", Source::Github(repo.into()))
}

/// (choosealicense file, spdx id, one-liner)
pub const LICENSES: &[(&str, &str, &str)] = &[
    ("mit", "MIT", "do whatever, keep the notice"),
    ("apache-2.0", "Apache-2.0", "permissive + patent grant"),
    ("gpl-3.0", "GPL-3.0", "copyleft, anti-tivoization"),
    ("gpl-2.0", "GPL-2.0", "copyleft, what linux uses"),
    ("agpl-3.0", "AGPL-3.0", "gpl that also covers network use"),
    ("lgpl-3.0", "LGPL-3.0", "copyleft for libs, linking is ok"),
    ("mpl-2.0", "MPL-2.0", "per-file copyleft"),
    ("bsd-2-clause", "BSD-2-Clause", "mit but bsd"),
    ("bsd-3-clause", "BSD-3-Clause", "+ no using ur name for ads"),
    ("isc", "ISC", "mit with less words, openbsd likes it"),
    ("0bsd", "0BSD", "no attribution needed"),
    ("bsl-1.0", "BSL-1.0", "boost, no notice in binaries"),
    ("zlib", "Zlib", "permissive, mark ur changes"),
    ("unlicense", "Unlicense", "public domain"),
    ("cc0-1.0", "CC0-1.0", "public domain, for data/art"),
    ("cc-by-4.0", "CC-BY-4.0", "credit required, not for code"),
    ("wtfpl", "WTFPL", "what the fuck u want to"),
];

pub fn build() -> Vec<Category> {
    use Source::*;
    let isos = vec![
        e("void", "live base/xfce, glibc + musl", Sums {
            dir: "https://repo-default.voidlinux.org/live/current/",
            sums: "sha256sum.txt",
        }),
        e("arch", "monthly iso + bootstrap", Sums {
            dir: "https://geo.mirror.pkgbuild.com/iso/latest/",
            sums: "sha256sums.txt",
        }),
        e("gentoo minimal", "install cd", Gentoo { list: "latest-install-amd64-minimal.txt" }),
        e("gentoo stage3", "every stage3 flavor", Gentoo { list: "latest-stage3.txt" }),
        e("alpine", "standard, virt, rootfs, rpi", Alpine),
        e("debian", "stable netinst", Sums {
            dir: "https://cdimage.debian.org/debian-cd/current/amd64/iso-cd/",
            sums: "SHA256SUMS",
        }),
        e("ubuntu", "desktop + server, last 3", Versioned {
            index: "https://releases.ubuntu.com/", sub: "{v}/", sums: "SHA256SUMS", keep: 3,
        }),
        e("mint", "cinnamon, mate, xfce", Versioned {
            index: "https://mirrors.kernel.org/linuxmint/stable/", sub: "{v}/",
            sums: "sha256sum.txt", keep: 2,
        }),
        e("fedora", "workstation, server, spins", Fedora),
        e("nixos", "minimal + graphical", Nixos),
        e("kali", "installer, live, vm images", Sums {
            dir: "https://cdimage.kali.org/current/", sums: "SHA256SUMS",
        }),
        e("freebsd", "newest 2 releases", Versioned {
            index: "https://download.freebsd.org/releases/amd64/amd64/ISO-IMAGES/", sub: "{v}/",
            sums: "CHECKSUM.SHA256-FreeBSD-{v}-RELEASE-amd64", keep: 2,
        }),
        e("openbsd", "install iso/img", Versioned {
            index: "https://cdn.openbsd.org/pub/OpenBSD/", sub: "{v}/amd64/",
            sums: "SHA256", keep: 1,
        }),
    ];

    let mut source = vec![
        e("linux", "kernel, every live branch", Kernel),
        e("gcc", "gnu compilers", TarballDirs { index: "https://ftp.gnu.org/gnu/gcc/", stem: "gcc" }),
        e("busybox", "all of userland in 1 binary", Tarballs {
            index: "https://busybox.net/downloads/", stem: "busybox", sidecar: true,
        }),
        e("nasm", "the good assembler", Nasm),
    ];
    macro_rules! gnu {
        ($($n:literal $d:literal),* $(,)?) => { $(source.push(e($n, $d, Tarballs {
            index: concat!("https://ftp.gnu.org/gnu/", $n, "/"), stem: $n, sidecar: false,
        }));)* };
    }
    gnu! {
        "binutils" "as, ld, objdump", "glibc" "the libc", "gdb" "debugger",
        "gmp" "gcc dep", "mpfr" "gcc dep", "mpc" "gcc dep",
        "bash" "shell", "coreutils" "ls, cp, etc", "make" "make",
        "findutils" "find, xargs", "diffutils" "diff, cmp", "grep" "grep",
        "sed" "sed", "gawk" "awk", "tar" "tar", "gzip" "gzip", "patch" "patch",
        "m4" "macros", "bison" "parser gen", "autoconf" "sorry",
        "automake" "sorry again", "ncurses" "terminal lib", "readline" "line editing",
        "grub" "bootloader",
    }
    for (n, d, r) in [
        ("zlib", "compression", "madler/zlib"),
        ("xz", "compression, now backdoor free", "tukaani-project/xz"),
        ("zstd", "compression", "facebook/zstd"),
        ("openssl", "crypto/tls", "openssl/openssl"),
    ] {
        source.push(e(n, d, Github(r.into())));
    }

    let mut github = vec![e("+ add repo", "owner/repo or a url", Prompt)];
    github.extend(saved_repos().iter().map(|r| gh_entry(r)));

    let licenses = LICENSES
        .iter()
        .map(|(file, id, d)| {
            let url = format!(
                "https://raw.githubusercontent.com/github/choosealicense.com/gh-pages/_licenses/{file}.txt"
            );
            e(id, d, raw_text("LICENSE", url, Kind::License))
        })
        .collect();

    let linux = |f: &str| {
        raw_text(f, format!("https://raw.githubusercontent.com/torvalds/linux/master/{f}"), Kind::Text)
    };
    let templates = vec![
        e(".clang-format (linux)", "kernel c style", linux(".clang-format")),
        e(".editorconfig (linux)", "tabs, 8 wide", linux(".editorconfig")),
    ];

    vec![
        Category { name: "isos", entries: isos, loader: None },
        Category { name: "source", entries: source, loader: None },
        Category { name: "github", entries: github, loader: None },
        Category { name: "licenses", entries: licenses, loader: Some(Loader::Spdx) },
        Category { name: "gitignore", entries: vec![], loader: Some(Loader::Gitignore) },
        Category { name: "templates", entries: templates, loader: Some(Loader::Gitattributes) },
    ]
}

/// accepts `owner/repo`, `github.com/owner/repo/...`, full urls
pub fn parse_repo(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.strip_prefix("www.").unwrap_or(s);
    let mut it = s.strip_prefix("github.com/").unwrap_or(s).split(['/', '?', '#']);
    let owner = it.next()?;
    let repo = it.next()?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let ok = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    (ok(owner) && ok(repo)).then(|| format!("{owner}/{repo}"))
}

fn repos_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|h| h.join(".config")))?;
    Some(base.join("dl-u/repos"))
}

fn saved_repos() -> Vec<String> {
    let text = repos_file().and_then(|p| fs::read_to_string(p).ok()).unwrap_or_default();
    text.lines().filter_map(parse_repo).collect()
}

pub fn save_repo(repo: &str) -> Result<()> {
    let Some(path) = repos_file() else { return Ok(()) };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{repo}")?;
    Ok(())
}
