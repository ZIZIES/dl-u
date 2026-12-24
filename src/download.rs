//! one download = one thread running `run()`. the ui only ever sees the
//! atomics in `Progress`, and the final `Done`/error through a channel.

use crate::catalog::{Check, Item, Kind};
use crate::{net, resolve};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

const BUF: usize = 256 * 1024;

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    /// 0 = unknown
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    /// reading what's already on disk, not the network
    pub hashing: AtomicBool,
}

/// what to do when a text file is already there
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Create,
    Overwrite,
    Append,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Done {
    Verified,
    /// upstream publishes no sha256 we can check against
    Unverified,
    /// was on disk already and the hash matched
    AlreadyHad,
    Cancelled,
}

pub fn run(item: &Item, dir: &Path, mode: Mode, p: &Progress) -> Result<Done> {
    if !resolve::safe_name(&item.name) {
        bail!("refusing sketchy filename {:?}", item.name);
    }
    match item.kind {
        Kind::File => file(item, dir, p),
        Kind::Text | Kind::License => text(item, dir, mode, p),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// hash everything left in `f`. false = cancelled halfway
fn hash_into(f: &mut File, h: &mut Sha256, p: &Progress) -> Result<bool> {
    let mut buf = vec![0u8; BUF];
    loop {
        if p.cancel.load(Relaxed) {
            return Ok(false);
        }
        match f.read(&mut buf)? {
            0 => return Ok(true),
            n => {
                h.update(&buf[..n]);
                p.done.fetch_add(n as u64, Relaxed);
            }
        }
    }
}

fn file(item: &Item, dir: &Path, p: &Progress) -> Result<Done> {
    let dest = dir.join(&item.name);
    p.total.store(item.size.unwrap_or(0), Relaxed);

    let want = match &item.sum {
        Check::None => None,
        Check::Sha256(h) => Some(h.clone()),
        Check::Sidecar(url) => {
            let sums = resolve::parse_sums(&net::text(url).context("couldn't get the checksum")?);
            let hit = sums.into_iter().find(|(n, _)| *n == item.name);
            Some(hit.with_context(|| format!("{} isn't in {url}", item.name))?.1)
        }
    };

    if dest.exists() {
        let Some(want) = &want else { bail!("already exists, not touching it") };
        let mut f = File::open(&dest)?;
        p.total.store(f.metadata()?.len(), Relaxed);
        p.hashing.store(true, Relaxed);
        let mut h = Sha256::new();
        if !hash_into(&mut f, &mut h, p)? {
            return Ok(Done::Cancelled);
        }
        if hex(&h.finalize()) == *want {
            return Ok(Done::AlreadyHad);
        }
        bail!("already exists with a different sha256, not touching it");
    }

    let part = dir.join(format!("{}.part", item.name));
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&part)
        .with_context(|| format!("can't write {}", part.display()))?;
    if f.try_lock().is_err() {
        bail!("another dl-u is already on this file");
    }

    let res = fetch(item, &mut f, want.as_deref(), p);
    match res {
        Ok(Fetched::Complete) => {
            f.sync_all()?;
            if dest.exists() {
                bail!("{} showed up while downloading, left the .part", item.name);
            }
            fs::rename(&part, &dest)?;
            Ok(if want.is_some() { Done::Verified } else { Done::Unverified })
        }
        other => {
            // a leftover is only worth keeping if a hash can vouch for it later
            let keep = want.is_some()
                && !matches!(other, Ok(Fetched::BadHash))
                && f.metadata().is_ok_and(|m| m.len() > 0);
            if !keep {
                let _ = fs::remove_file(&part);
            }
            match other {
                Err(e) => Err(e),
                Ok(Fetched::BadHash) => bail!("sha256 MISMATCH, deleted it"),
                Ok(_) => Ok(Done::Cancelled),
            }
        }
    }
}

enum Fetched {
    Complete,
    Cancelled,
    BadHash,
}

fn fetch(item: &Item, f: &mut File, want: Option<&str>, p: &Progress) -> Result<Fetched> {
    let mut h = Sha256::new();
    let mut have = 0u64;
    if want.is_some() {
        // resume: sha256 is sequential, so re-hash what's on disk first
        have = f.metadata()?.len();
        p.total.store(have, Relaxed);
        p.hashing.store(have > 0, Relaxed);
        if !hash_into(f, &mut h, p)? {
            return Ok(Fetched::Cancelled);
        }
        p.hashing.store(false, Relaxed);
    } else {
        f.set_len(0)?;
    }

    let mut req = net::file_agent(want.is_some()).get(&item.url);
    if have > 0 {
        req = req.header("Range", format!("bytes={have}-"));
    }
    let res = req.call().with_context(|| format!("GET {}", item.url))?;
    let header = |k: &str| res.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let len: Option<u64> = header("content-length").and_then(|v| v.parse().ok());

    let body = match res.status().as_u16() {
        206 if header("content-range").is_some_and(|r| r.starts_with(&format!("bytes {have}-"))) => true,
        200 => {
            // server ignored the range (or there wasn't one), start clean
            f.set_len(0)?;
            f.seek(SeekFrom::Start(0))?;
            h = Sha256::new();
            have = 0;
            true
        }
        // asked for bytes past the end: the .part is already the whole file
        416 if have > 0 => false,
        s => bail!("server said {s}"),
    };

    if body {
        p.done.store(have, Relaxed);
        let total = len.map(|l| l + have);
        p.total.store(total.or(item.size).unwrap_or(0), Relaxed);
        let mut r = res.into_body().into_with_config().limit(u64::MAX).reader();
        let mut buf = vec![0u8; BUF];
        loop {
            if p.cancel.load(Relaxed) {
                return Ok(Fetched::Cancelled);
            }
            let n = r.read(&mut buf).context("connection died")?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).context("write failed")?;
            h.update(&buf[..n]);
            have += n as u64;
            p.done.store(have, Relaxed);
        }
        if let Some(t) = total.filter(|t| *t != have) {
            bail!("cut off at {have} of {t} bytes");
        }
    }

    match want {
        Some(w) if hex(&h.finalize()) != w => Ok(Fetched::BadHash),
        _ => Ok(Fetched::Complete),
    }
}

fn text(item: &Item, dir: &Path, mode: Mode, p: &Progress) -> Result<Done> {
    let mut body = net::text(&item.url)?;
    if item.kind == Kind::License {
        body = license(&body, resolve::year(), git_name().as_deref());
    }
    if p.cancel.load(Relaxed) {
        return Ok(Done::Cancelled);
    }
    let dest = dir.join(&item.name);
    match mode {
        Mode::Create => {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
                .with_context(|| format!("can't create {}", dest.display()))?;
            f.write_all(body.as_bytes())?;
        }
        Mode::Append => {
            let old = fs::read(&dest)?;
            let gap = if old.is_empty() || old.ends_with(b"\n") { "\n" } else { "\n\n" };
            let mut f = OpenOptions::new().append(true).open(&dest)?;
            f.write_all(format!("{gap}{body}").as_bytes())?;
        }
        Mode::Overwrite => {
            // write next to it, then swap, so a crash can't leave half a file
            let tmp = dir.join(format!("{}.dl-u.part", item.name));
            fs::write(&tmp, &body)?;
            fs::rename(&tmp, &dest)?;
        }
    }
    p.done.store(body.len() as u64, Relaxed);
    Ok(Done::Unverified)
}

/// drop choosealicense's yaml front matter, fill in the blanks it uses.
/// spdx texts use other placeholders and are left as they are
fn license(raw: &str, year: u64, name: Option<&str>) -> String {
    let body = raw
        .strip_prefix("---\n")
        .and_then(|r| r.split_once("\n---\n"))
        .map_or(raw, |(_, b)| b.trim_start_matches('\n'));
    let body = body.replace("[year]", &year.to_string());
    match name {
        Some(n) => body.replace("[fullname]", n),
        None => body,
    }
}

fn git_name() -> Option<String> {
    let out = std::process::Command::new("git").args(["config", "user.name"]).output().ok()?;
    let n = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !n.is_empty()).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    /// tiny http server. returns its base url and the Range headers it saw
    fn serve(data: Vec<u8>, ranges: bool, truncate: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut from = None;
                for line in BufReader::new(s.try_clone().unwrap()).lines() {
                    let line = line.unwrap().to_lowercase();
                    if let Some(r) = line.strip_prefix("range: bytes=") {
                        log.lock().unwrap().push(r.to_string());
                        from = r.trim_end_matches('-').parse::<usize>().ok();
                    }
                    if line.is_empty() {
                        break;
                    }
                }
                let n = data.len();
                let (head, body) = match from.filter(|_| ranges) {
                    Some(o) if o >= n => ("416 Range Not Satisfiable".to_string(), &data[..0]),
                    Some(o) => (format!("206 Partial Content\r\nContent-Range: bytes {o}-{}/{n}", n - 1), &data[o..]),
                    None => ("200 OK".to_string(), &data[..]),
                };
                let _ = write!(s, "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(if truncate { &body[..body.len() / 2] } else { body });
            }
        });
        (url, seen)
    }

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("dl-u-test-{}-{tag}", std::process::id()));
            fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn data() -> Vec<u8> {
        (0..700_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }
    fn item(url: String, sum: Check) -> Item {
        Item { name: "f.iso".into(), url, size: None, sum, kind: Kind::File }
    }
    fn good() -> Check {
        Check::Sha256(hex(&Sha256::digest(data())))
    }
    fn go(i: &Item, t: &Tmp) -> Result<Done> {
        run(i, &t.0, Mode::Create, &Progress::default())
    }

    #[test]
    fn fresh_then_already_had() {
        let t = Tmp::new("fresh");
        let i = item(serve(data(), true, false).0, good());
        assert_eq!(go(&i, &t).unwrap(), Done::Verified);
        assert_eq!(fs::read(t.0.join("f.iso")).unwrap(), data());
        assert!(!t.0.join("f.iso.part").exists());
        assert_eq!(go(&i, &t).unwrap(), Done::AlreadyHad);
    }

    #[test]
    fn resumes_from_part() {
        let t = Tmp::new("resume");
        fs::write(t.0.join("f.iso.part"), &data()[..300_000]).unwrap();
        let (url, seen) = serve(data(), true, false);
        assert_eq!(go(&item(url, good()), &t).unwrap(), Done::Verified);
        assert_eq!(*seen.lock().unwrap(), ["300000-"]);
        assert_eq!(fs::read(t.0.join("f.iso")).unwrap(), data());
    }

    #[test]
    fn restarts_when_server_ignores_range() {
        let t = Tmp::new("norange");
        fs::write(t.0.join("f.iso.part"), &data()[..300_000]).unwrap();
        assert_eq!(go(&item(serve(data(), false, false).0, good()), &t).unwrap(), Done::Verified);
        assert_eq!(fs::read(t.0.join("f.iso")).unwrap(), data());
    }

    #[test]
    fn full_part_just_gets_finished() {
        let t = Tmp::new("full");
        fs::write(t.0.join("f.iso.part"), data()).unwrap();
        assert_eq!(go(&item(serve(data(), true, false).0, good()), &t).unwrap(), Done::Verified);
    }

    #[test]
    fn bad_hash_leaves_nothing() {
        let t = Tmp::new("badhash");
        let e = go(&item(serve(data(), true, false).0, Check::Sha256("0".repeat(64))), &t).unwrap_err();
        assert!(e.to_string().contains("MISMATCH"), "{e:#}");
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn dropped_connection_keeps_part_only_with_hash() {
        let t = Tmp::new("cut");
        let url = serve(data(), true, true).0;
        assert!(go(&item(url.clone(), good()), &t).is_err());
        assert!(t.0.join("f.iso.part").metadata().unwrap().len() > 0);
        fs::remove_file(t.0.join("f.iso.part")).unwrap();
        assert!(go(&item(url, Check::None), &t).is_err());
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 0);
    }

    #[test]
    fn never_clobbers_a_different_file() {
        let t = Tmp::new("clobber");
        fs::write(t.0.join("f.iso"), "mine").unwrap();
        let url = serve(data(), true, false).0;
        assert!(go(&item(url.clone(), good()), &t).is_err());
        assert!(go(&item(url, Check::None), &t).is_err());
        assert_eq!(fs::read(t.0.join("f.iso")).unwrap(), b"mine");
    }

    #[test]
    fn text_modes() {
        let t = Tmp::new("text");
        let mut i = item(serve(b"new\n".to_vec(), false, false).0, Check::None);
        (i.name, i.kind) = (".gitignore".into(), Kind::Text);
        let p = t.0.join(".gitignore");
        fs::write(&p, "old").unwrap();
        let r = |m| run(&i, &t.0, m, &Progress::default());
        assert!(r(Mode::Create).is_err());
        assert_eq!(fs::read(&p).unwrap(), b"old");
        r(Mode::Append).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"old\n\nnew\n");
        r(Mode::Overwrite).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"new\n");
    }

    #[test]
    fn license_fill() {
        let raw = "---\ntitle: x\n---\n\nMIT\n\nCopyright (c) [year] [fullname]\n";
        assert_eq!(license(raw, 2026, Some("z")), "MIT\n\nCopyright (c) 2026 z\n");
        assert_eq!(license("plain", 2026, None), "plain");
    }
}
