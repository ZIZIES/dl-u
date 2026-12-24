//! Source -> Vec<Item>. everything here hits the network and runs on a
//! worker thread. the parsers are pure functions so they can be tested.

use crate::catalog::{Check, Entry, Item, Kind, LICENSES, Loader, Source, raw_text};
use crate::net;
use anyhow::{Result, bail};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn items(src: &Source) -> Result<Vec<Item>> {
    let mut v = match src {
        Source::Direct(i) => vec![i.clone()],
        Source::Prompt => vec![],
        Source::Sums { dir, sums } => from_sums(dir, sums)?,
        Source::Versioned { index, sub, sums, keep } => {
            let dirs = hrefs(&net::text(index)?);
            let mut vers: Vec<&str> = dirs
                .iter()
                .filter_map(|h| h.strip_suffix('/'))
                .filter(|v| version(v).is_some_and(|n| n.len() <= 2))
                .collect();
            newest_first(&mut vers);
            let (mut out, mut err) = (vec![], None);
            for v in vers.iter().take(*keep) {
                let fill = |s: &str| s.replace("{v}", v).replace("{n}", &v.replace('.', ""));
                // a release dir can exist before its files do, so one bad
                // version shouldn't hide the others
                match from_sums(&format!("{index}{}", fill(sub)), &fill(sums)) {
                    Ok(i) => out.extend(i),
                    Err(e) => err = Some(e),
                }
            }
            if let (true, Some(e)) = (out.is_empty(), err) {
                return Err(e);
            }
            out
        }
        Source::Alpine => {
            let mut out = vec![];
            for arch in ["x86_64", "aarch64"] {
                let dir = format!(
                    "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/{arch}/"
                );
                out.extend(alpine(&net::text(&format!("{dir}latest-releases.yaml"))?, &dir));
            }
            out
        }
        Source::Gentoo { list } => {
            let dir = "https://distfiles.gentoo.org/releases/amd64/autobuilds/";
            gentoo(&net::text(&format!("{dir}{list}"))?, dir)
        }
        Source::Fedora => fedora(&net::json("https://fedoraproject.org/releases.json")?),
        Source::Nixos => nixos()?,
        Source::Kernel => kernel(&net::json("https://www.kernel.org/releases.json")?),
        Source::Tarballs { index, stem, sidecar } => {
            tarballs(&hrefs(&net::text(index)?), index, stem, *sidecar)
        }
        Source::TarballDirs { index, stem } => {
            let links = hrefs(&net::text(index)?);
            let mut vers: Vec<&str> = links
                .iter()
                .filter_map(|h| h.strip_suffix('/')?.strip_prefix(stem)?.strip_prefix('-'))
                .filter(|v| version(v).is_some())
                .collect();
            newest_first(&mut vers);
            vers.iter()
                .take(8)
                .map(|v| {
                    let name = format!("{stem}-{v}.tar.xz");
                    let url = format!("{index}{stem}-{v}/{name}");
                    file(name, url, None, Check::None)
                })
                .collect()
        }
        Source::Nasm => {
            let index = "https://www.nasm.us/pub/nasm/releasebuilds/";
            let links = hrefs(&net::text(index)?);
            let mut vers: Vec<&str> = links
                .iter()
                .filter_map(|h| h.strip_suffix('/'))
                .filter(|v| version(v).is_some())
                .collect();
            newest_first(&mut vers);
            vers.iter()
                .take(5)
                .map(|v| {
                    let name = format!("nasm-{v}.tar.xz");
                    let url = format!("{index}{v}/{name}");
                    file(name, url, None, Check::None)
                })
                .collect()
        }
        Source::Github(repo) => github(repo)?,
    };
    // names come off the network and end up as paths, so filter them here
    v.retain(|i| safe_name(&i.name));
    if v.is_empty() {
        bail!("nothing found, upstream layout prolly changed");
    }
    // stable sort: upstream order survives inside each group
    v.sort_by_key(|i| std::cmp::Reverse(rank(&i.name)));
    Ok(v)
}

pub fn list(l: Loader) -> Result<Vec<Entry>> {
    let mut v = match l {
        Loader::Spdx => {
            let base = "https://raw.githubusercontent.com/spdx/license-list-data/main";
            spdx(&net::json(&format!("{base}/json/licenses.json"))?, base)
        }
        Loader::Gitignore => tree("github/gitignore", ".gitignore")?,
        Loader::Gitattributes => tree("gitattributes/gitattributes", ".gitattributes")?,
    };
    if v.is_empty() {
        bail!("empty list, upstream layout prolly changed");
    }
    v.sort_by_key(|e| e.name.to_lowercase());
    Ok(v)
}

fn file(name: String, url: String, size: Option<u64>, sum: Check) -> Item {
    Item { name, url, size, sum, kind: Kind::File }
}

/// one path component, no control chars, not hidden, not `..`
pub fn safe_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 200
        && !n.contains(['/', '\\'])
        && !n.chars().any(char::is_control)
        && (!n.starts_with('.') || matches!(n, ".gitignore" | ".gitattributes" | ".clang-format" | ".editorconfig"))
}

/// "7.3.11" -> [7, 3, 11]. None for anything that isn't a plain version
pub fn version(s: &str) -> Option<Vec<u64>> {
    s.split('.').map(|p| p.parse().ok()).collect()
}

fn newest_first(v: &mut Vec<&str>) {
    v.sort_by_key(|s| std::cmp::Reverse(version(s)));
    v.dedup();
}

/// every href="..." in an autoindex page
pub fn hrefs(html: &str) -> Vec<String> {
    html.split("href=\"").skip(1).filter_map(|s| Some(s.split_once('"')?.0.to_string())).collect()
}

/// both formats: `<hash>  name` / `<hash> *name` and `SHA256 (name) = <hash>`
pub fn parse_sums(text: &str) -> Vec<(String, String)> {
    let hex = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            let (hash, name) = if let Some(r) = l.strip_prefix("SHA256 (") {
                let (n, h) = r.split_once(") = ")?;
                (h.trim(), n)
            } else {
                let (h, n) = l.split_once(char::is_whitespace)?;
                (h, n.trim_start().trim_start_matches('*').trim_start_matches("./"))
            };
            hex(hash).then(|| (name.to_string(), hash.to_lowercase()))
        })
        .collect()
}

fn from_sums(dir: &str, sums: &str) -> Result<Vec<Item>> {
    const IMG: &[&str] = &[".iso", ".img", ".iso.xz", ".img.xz", ".7z", ".tar.zst", ".tar.xz"];
    let mut v: Vec<Item> = parse_sums(&net::text(&format!("{dir}{sums}"))?)
        .into_iter()
        .filter(|(n, _)| IMG.iter().any(|x| n.ends_with(x)) && !n.contains("-beta"))
        .map(|(n, h)| {
            let url = format!("{dir}{n}");
            file(n, url, None, Check::Sha256(h))
        })
        .collect();
    // arch lists the same image twice, dated and undated. keep the dated one
    let all: Vec<Item> = v.clone();
    v.retain(|i| !all.iter().any(|o| o.sum == i.sum && o.name.len() > i.name.len()));
    Ok(v)
}

fn alpine(yaml: &str, dir: &str) -> Vec<Item> {
    yaml.split("\n-\n")
        .filter_map(|rec| {
            let get = |k: &str| {
                rec.lines().find_map(|l| Some(l.strip_prefix("  ")?.strip_prefix(k)?.trim().to_string()))
            };
            let name = get("file:")?;
            let url = format!("{dir}{name}");
            Some(file(name, url, get("size:")?.parse().ok(), Check::Sha256(get("sha256:")?)))
        })
        .collect()
}

fn gentoo(text: &str, dir: &str) -> Vec<Item> {
    text.lines()
        .filter_map(|l| {
            let (path, size) = l.trim().split_once(' ')?;
            let (_, name) = path.split_once('/')?;
            if !name.ends_with(".iso") && !name.ends_with(".tar.xz") {
                return None;
            }
            let url = format!("{dir}{path}");
            let sum = Check::Sidecar(format!("{url}.sha256"));
            Some(file(name.into(), url, size.parse().ok(), sum))
        })
        .collect()
}

fn fedora(j: &Value) -> Vec<Item> {
    let rows = j.as_array().map(Vec::as_slice).unwrap_or_default();
    // betas are "45 Beta", which doesn't parse, so they drop out here
    let ver = |r: &Value| r["version"].as_str().and_then(|v| v.parse::<u64>().ok());
    let newest = rows.iter().filter_map(ver).max();
    rows.iter()
        .filter(|r| ver(r).is_some() && ver(r) == newest)
        .filter(|r| matches!(r["arch"].as_str(), Some("x86_64" | "aarch64")))
        .filter_map(|r| {
            let url = r["link"].as_str().filter(|u| u.ends_with(".iso"))?;
            let name = url.rsplit('/').next()?;
            let size = r["size"].as_str().and_then(|s| s.parse().ok());
            let sum = r["sha256"].as_str().filter(|s| s.len() == 64)?;
            Some(file(name.into(), url.into(), size, Check::Sha256(sum.to_lowercase())))
        })
        .collect()
}

/// releases are YY.05 and YY.11, and there's no "latest" alias, so walk back
fn nixos() -> Result<Vec<Item>> {
    let y = year() % 100;
    let chans = [format!("{y:02}.11"), format!("{y:02}.05"), format!("{:02}.11", y - 1)];
    let mut last = None;
    for c in &chans {
        let mut out = vec![];
        for flavor in ["minimal", "graphical"] {
            let url = format!(
                "https://channels.nixos.org/nixos-{c}/latest-nixos-{flavor}-x86_64-linux.iso"
            );
            match net::text(&format!("{url}.sha256")) {
                Ok(t) => out.extend(
                    parse_sums(&t).into_iter().map(|(n, h)| file(n, url.clone(), None, Check::Sha256(h))),
                ),
                Err(e) => last = Some(e),
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("no nixos channel found")))
}

fn kernel(j: &Value) -> Vec<Item> {
    let rows = j["releases"].as_array().map(Vec::as_slice).unwrap_or_default();
    rows.iter()
        .filter_map(|r| {
            let url = r["source"].as_str()?;
            let name = url.rsplit('/').next()?;
            // rc tarballs are generated by cgit and have no sums file
            let sum = match url.strip_suffix(name) {
                Some(d) if url.starts_with("https://cdn.kernel.org/") => {
                    Check::Sidecar(format!("{d}sha256sums.asc"))
                }
                _ => Check::None,
            };
            Some(file(name.into(), url.into(), None, sum))
        })
        .collect()
}

fn tarballs(links: &[String], index: &str, stem: &str, sidecar: bool) -> Vec<Item> {
    let mut found: Vec<(Vec<u64>, usize, &str)> = vec![];
    for h in links {
        let Some(rest) = h.strip_prefix(stem).and_then(|r| r.strip_prefix('-')) else { continue };
        for (pref, ext) in [".tar.xz", ".tar.bz2", ".tar.gz"].iter().enumerate() {
            if let Some(v) = rest.strip_suffix(ext).and_then(version) {
                found.push((v, pref, h));
            }
        }
    }
    // newest first, best compression first, one file per version
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    found.dedup_by(|a, b| a.0 == b.0);
    found
        .iter()
        .take(8)
        .map(|(_, _, h)| {
            let url = format!("{index}{h}");
            let sum = if sidecar { Check::Sidecar(format!("{url}.sha256")) } else { Check::None };
            file(h.to_string(), url, None, sum)
        })
        .collect()
}

fn github(repo: &str) -> Result<Vec<Item>> {
    let api = format!("https://api.github.com/repos/{repo}/releases");
    // /latest 404s when a repo only has prereleases
    let rel = match net::json(&format!("{api}/latest")) {
        Ok(r) => r,
        Err(first) => match net::json(&format!("{api}?per_page=1")) {
            Ok(Value::Array(mut a)) if !a.is_empty() => a.remove(0),
            Ok(_) => bail!("{repo} has no releases"),
            Err(_) => return Err(first),
        },
    };
    Ok(release(&rel, repo))
}

fn release(rel: &Value, repo: &str) -> Vec<Item> {
    let mut v: Vec<Item> = rel["assets"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|a| {
            let sum = match a["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")) {
                Some(h) => Check::Sha256(h.to_lowercase()),
                None => Check::None,
            };
            let url = a["browser_download_url"].as_str()?;
            Some(file(a["name"].as_str()?.into(), url.into(), a["size"].as_u64(), sum))
        })
        .collect();
    if let Some(tag) = rel["tag_name"].as_str() {
        let short = repo.rsplit('/').next().unwrap_or(repo);
        v.push(file(
            format!("{short}-{}-source.tar.gz", tag.replace('/', "-")),
            format!("https://github.com/{repo}/archive/refs/tags/{tag}.tar.gz"),
            None,
            Check::None,
        ));
    }
    v
}

fn spdx(j: &Value, base: &str) -> Vec<Entry> {
    let rows = j["licenses"].as_array().map(Vec::as_slice).unwrap_or_default();
    rows.iter()
        .filter(|r| r["isDeprecatedLicenseId"] != true)
        .filter_map(|r| {
            let id = r["licenseId"].as_str().filter(|i| safe_name(i))?;
            if LICENSES.iter().any(|l| l.1.eq_ignore_ascii_case(id)) {
                return None;
            }
            Some(Entry {
                name: id.into(),
                desc: r["name"].as_str().unwrap_or_default().into(),
                src: raw_text("LICENSE", format!("{base}/text/{id}.txt"), Kind::License),
            })
        })
        .collect()
}

fn tree(repo: &str, ext: &str) -> Result<Vec<Entry>> {
    let j = net::json(&format!("https://api.github.com/repos/{repo}/git/trees/HEAD?recursive=1"))?;
    let rows = j["tree"].as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(rows
        .iter()
        .filter_map(|r| {
            let path = r["path"].as_str()?;
            let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
            let name = file.strip_suffix(ext).filter(|n| !n.is_empty())?;
            let url = format!("https://raw.githubusercontent.com/{repo}/HEAD/{}", encode(path));
            let desc = if dir.is_empty() { ext.to_string() } else { format!("{ext}, {dir}") };
            Some(Entry { name: name.into(), desc, src: raw_text(ext, url, Kind::Text) })
        })
        .collect())
}

/// percent-encode a path, leaving slashes ("C++" and names with spaces exist)
fn encode(p: &str) -> String {
    p.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// does this filename look like it's for the machine we're running on
pub fn for_this_box(name: &str) -> bool {
    let n = name.to_lowercase();
    let mine: &[&str] = match std::env::consts::ARCH {
        "x86_64" => &["x86_64", "amd64", "x64", "64bit"],
        "aarch64" => &["aarch64", "arm64"],
        _ => &[std::env::consts::ARCH],
    };
    mine.iter().any(|a| n.contains(a)) && !foreign(&n)
}

/// other operating systems. expects lowercase
fn foreign(n: &str) -> bool {
    const OS: &[&str] = &["windows", "win64", "win32", "darwin", "macos", "apple", ".exe", ".msi", ".dmg", "android"];
    OS.iter().any(|f| n.contains(f))
}

fn rank(name: &str) -> u8 {
    const JUNK: &[&str] = &[".sha256", ".sha512", ".sha256sum", ".sig", ".asc", ".pem", ".sbom", ".minisig", ".sigstore", ".json", ".txt"];
    let n = name.to_lowercase();
    if JUNK.iter().any(|j| n.ends_with(j)) {
        0
    } else if foreign(&n) {
        1
    } else if for_this_box(&n) {
        3
    } else {
        2
    }
}

/// gregorian year from the unix clock, utc
pub fn year() -> u64 {
    let mut days = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86400);
    let mut y = 1970;
    loop {
        let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let len = if leap { 366 } else { 365 };
        if days < len {
            return y;
        }
        days -= len;
        y += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const H: &str = "0f7439f500740f62dd18972cae448cec7d8a85032c7eb8f1bf946100d9a92161";

    #[test]
    fn sums_all_formats() {
        let t = format!(
            "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nSHA256 (a.iso) = {H}\n{H}  b.iso\n{H} *c.iso\nnothex  d.iso\n"
        );
        let names: Vec<_> = parse_sums(&t).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["a.iso", "b.iso", "c.iso"]);
    }

    #[test]
    fn versions_sort_numerically() {
        let mut v = vec!["7.3.9", "7.3.11", "7.4", "7.3.9"];
        newest_first(&mut v);
        assert_eq!(v, ["7.4", "7.3.11", "7.3.9"]);
        assert_eq!(version("2.00rc2"), None);
        assert_eq!(version(""), None);
    }

    #[test]
    fn tarballs_pick_one_per_version() {
        let l: Vec<String> = ["make-4.4.tar.gz", "make-4.4.tar.gz.sig", "make-4.10.tar.gz", "make-4.10.tar.xz", "make-ports-1.0.tar.xz"]
            .map(String::from).into();
        let v = tarballs(&l, "https://x/", "make", false);
        let names: Vec<_> = v.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["make-4.10.tar.xz", "make-4.4.tar.gz"]);
    }

    #[test]
    fn hostile_names_rejected() {
        for n in ["", "..", "../x", "a/b", ".bashrc", "a\x1b[2J", "a\\b"] {
            assert!(!safe_name(n), "{n:?}");
        }
        assert!(safe_name("void-live-x86_64-20250202-base.iso"));
        assert!(safe_name(".gitignore"));
    }

    #[test]
    fn fedora_skips_beta() {
        let row = |v: &str| json!({"version": v, "arch": "x86_64", "link": format!("https://x/f-{v}.iso"), "sha256": H, "size": "5"});
        let v = fedora(&json!([row("45 Beta"), row("44"), row("43")]));
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].name.as_str(), v[0].size), ("f-44.iso", Some(5)));
    }

    #[test]
    fn alpine_records() {
        let y = format!("---\n-\n  title: \"x\"\n  file: a.iso\n  size: 12\n  sha256: {H}\n-\n  title: \"broken\"\n  size: 1\n");
        let v = alpine(&y, "https://x/");
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].url.as_str(), v[0].size), ("https://x/a.iso", Some(12)));
    }

    #[test]
    fn github_digest_and_source() {
        let r = json!({"tag_name": "v1", "assets": [
            {"name": "a", "size": 3, "digest": format!("sha256:{H}"), "browser_download_url": "https://x/a"},
            {"name": "b", "size": 3, "digest": null, "browser_download_url": "https://x/b"}]});
        let v = release(&r, "o/r");
        assert_eq!(v[0].sum, Check::Sha256(H.into()));
        assert_eq!(v[1].sum, Check::None);
        assert_eq!(v[2].name, "r-v1-source.tar.gz");
    }

    #[test]
    fn encodes_paths() {
        assert_eq!(encode("Global/C++ x.gitignore"), "Global/C%2B%2B%20x.gitignore");
    }
}
