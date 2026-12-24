//! thin layer over ureq. metadata requests are small and bounded, file
//! downloads get their own agent (see `download.rs`).

use anyhow::{Context, Result, bail};
use std::{sync::OnceLock, time::Duration};
use ureq::Agent;

const UA: &str = concat!("dl-u/", env!("CARGO_PKG_VERSION"));
const META_LIMIT: u64 = 16 * 1024 * 1024;

/// https only: checksums come through here, so they can't be allowed to
/// arrive over something a middlebox can edit. (tests talk to 127.0.0.1.)
fn meta() -> &'static Agent {
    static A: OnceLock<Agent> = OnceLock::new();
    A.get_or_init(|| {
        Agent::config_builder()
            .user_agent(UA)
            .https_only(!cfg!(test))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(45)))
            .build()
            .into()
    })
}

/// no global timeout (isos take a while), but a stalled socket still dies.
/// plain http redirects are ok only when we have a checksum to catch tampering.
pub fn file_agent(have_checksum: bool) -> Agent {
    Agent::config_builder()
        .user_agent(UA)
        .https_only(!have_checksum && !cfg!(test))
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .into()
}

pub fn text(url: &str) -> Result<String> {
    let mut req = meta().get(url);
    // 60 api calls/hour without a token, 5000 with one
    if url.starts_with("https://api.github.com/")
        && let Some(tok) = ["GITHUB_TOKEN", "GH_TOKEN"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
    {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    match req.call() {
        Ok(mut r) => r
            .body_mut()
            .with_config()
            .limit(META_LIMIT)
            .lossy_utf8(true)
            .read_to_string()
            .with_context(|| format!("reading {url}")),
        Err(ureq::Error::StatusCode(403 | 429)) if url.contains("api.github.com") => {
            bail!("github api rate limit, set GITHUB_TOKEN or wait a bit")
        }
        Err(e) => Err(e).with_context(|| format!("GET {url}")),
    }
}

pub fn json(url: &str) -> Result<serde_json::Value> {
    serde_json::from_str(&text(url)?).with_context(|| format!("bad json from {url}"))
}

/// does the url actually serve something (used by --check)
pub fn head(url: &str) -> Result<()> {
    let r = file_agent(true).head(url).call().with_context(|| format!("HEAD {url}"))?;
    if !r.status().is_success() {
        bail!("{} for {url}", r.status());
    }
    Ok(())
}
