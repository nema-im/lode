//! Downloads: auth tokens from `.npmrc`, an optional mirror (e.g. a lode
//! proxy on the CI runner), retries.

use anyhow::{bail, Result};
use std::io::Read;
use std::path::Path;

#[derive(Default, Clone)]
pub struct Auth {
    /// (host+path prefix without scheme, token), longest prefix wins.
    tokens: Vec<(String, String)>,
    /// `LODE_MIRROR=https://runner:7878/npm/`: try here first for public registry URLs.
    mirror: Option<String>,
}

/// `KEY=value` pairs from .env.local / .env in the project and up to two
/// parents (where docker compose reads them), for `${VAR}` in .npmrc.
fn dotenv(project: &Path) -> std::collections::HashMap<String, String> {
    let mut m = std::collections::HashMap::new();
    let mut dir = Some(project);
    for _ in 0..3 {
        let Some(d) = dir else { break };
        for f in [".env.local", ".env"] {
            let Ok(s) = std::fs::read_to_string(d.join(f)) else { continue };
            for line in s.lines() {
                let l = line.trim().trim_start_matches("export ");
                if l.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = l.split_once('=') {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    m.entry(k.trim().to_string()).or_insert_with(|| v.to_string());
                }
            }
        }
        dir = d.parent();
    }
    m
}

fn expand_env(s: &str, extra: &std::collections::HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        match rest[i + 2..].find('}') {
            Some(j) => {
                let k = &rest[i + 2..i + 2 + j];
                out.push_str(&std::env::var(k).ok().filter(|v| !v.is_empty()).or_else(|| extra.get(k).cloned()).unwrap_or_default());
                rest = &rest[i + 3 + j..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

impl Auth {
    pub fn load(project: &Path) -> Auth {
        let mut a = Auth::default();
        let env = dotenv(project);
        let files = [crate::home::dirs_home().join(".npmrc"), project.join(".npmrc")];
        for f in files {
            let Ok(s) = std::fs::read_to_string(&f) else { continue };
            for line in s.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("//") {
                    if let Some((pre, val)) = rest.split_once(":_authToken=") {
                        a.tokens.push((pre.to_string(), expand_env(val.trim(), &env)));
                    }
                }
            }
        }
        a.tokens.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        a.mirror = std::env::var("LODE_MIRROR").ok().map(|m| if m.ends_with('/') { m } else { m + "/" });
        a
    }

    fn token_for(&self, url: &str) -> Option<&str> {
        let bare = url.split_once("://").map(|x| x.1).unwrap_or(url);
        if let Some((_, t)) = self.tokens.iter().find(|(p, _)| bare.starts_with(p.as_str())) {
            return Some(t);
        }
        // Like npm: a tarball on the same host as a configured registry gets
        // that registry's token (GitLab serves group-registry tarballs from
        // /projects/<id>/... paths).
        let host = bare.split('/').next().unwrap_or("");
        self.tokens.iter().find(|(p, _)| p.split('/').next() == Some(host)).map(|(_, t)| t.as_str())
    }
}

const NPMJS: &str = "https://registry.npmjs.org/";

fn get(agent: &ureq::Agent, auth: &Auth, url: &str) -> Result<Vec<u8>> {
    let mut last = None;
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400 * (1 << attempt)));
        }
        let mut req = agent.get(url).set("user-agent", concat!("lode/", env!("CARGO_PKG_VERSION")));
        if let Some(t) = auth.token_for(url) {
            req = req.set("authorization", &format!("Bearer {t}"));
        }
        match req.call() {
            Ok(r) => {
                let mut buf = Vec::new();
                r.into_reader().take(2 << 30).read_to_end(&mut buf)?;
                return Ok(buf);
            }
            Err(ureq::Error::Status(code, _)) if code == 404 || code == 401 || code == 403 => {
                bail!("HTTP {code} for {url}");
            }
            Err(e) => last = Some(e),
        }
    }
    bail!("download failed for {url}: {}", last.map(|e| e.to_string()).unwrap_or_default())
}

pub fn fetch(agent: &ureq::Agent, auth: &Auth, url: &str) -> Result<Vec<u8>> {
    if let (Some(m), Some(rest)) = (&auth.mirror, url.strip_prefix(NPMJS)) {
        if let Ok(b) = get(agent, auth, &format!("{m}{rest}")) {
            return Ok(b);
        }
    }
    get(agent, auth, url)
}
