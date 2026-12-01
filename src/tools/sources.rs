//! Where each tool is published, how its versions are listed and how a
//! download is verified. Only official release channels are used:
//!
//! | tool     | source                                   | verified by                         |
//! |----------|------------------------------------------|-------------------------------------|
//! | node     | nodejs.org/dist (musl: unofficial-builds.nodejs.org) | SHASUMS256.txt          |
//! | bun      | npm registry, `@oven/bun-<platform>`     | registry sha512 integrity           |
//! | pnpm     | npm registry, `pnpm`                     | registry integrity (+ packageManager hash) |
//! | yarn     | npm registry, `yarn` / `@yarnpkg/cli-dist` | registry integrity (+ packageManager hash) |
//! | uv       | github.com/astral-sh/uv releases         | per-asset `.sha256`                 |
//! | php      | dl.static-php.dev (static-php-cli builds) | none published: sha256 recorded    |
//! | composer | getcomposer.org/download                 | `composer.phar.sha256sum`           |
//! | go       | go.dev/dl                                | sha256 from go.dev's JSON index     |
//! | java     | api.adoptium.net (Eclipse Temurin)       | sha256 from the Adoptium API        |
//! | dotnet   | builds.dotnet.microsoft.com              | sha512 from releases.json           |
//! | rustup   | static.rust-lang.org/rustup              | `rustup-init.sha256`                |
//! | zig      | ziglang.org/download                     | sha256 from ziglang.org's index.json |

use super::pins::{parse_version, Req};
use super::Platform;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

#[derive(Clone, Debug)]
pub enum Digest {
    Sha256(String),
    Sha512(String),
    /// npm-style `sha512-<base64>`.
    Sri(String),
    /// Nothing published to check against.
    Unverified(&'static str),
}

#[derive(Clone, Debug)]
pub enum Kind {
    /// gzip'd tar; strip this many leading path components.
    TarGz(usize),
    /// xz'd tar (zig); strip this many leading path components.
    TarXz(usize),
    /// A single file saved under this name.
    File(&'static str),
}

#[derive(Clone, Debug)]
pub struct Artifact {
    pub version: String,
    pub url: String,
    pub digest: Digest,
    pub kind: Kind,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(30))
        .timeout_read(std::time::Duration::from_secs(120))
        .build()
}

fn get_text(url: &str) -> Result<String> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500 << attempt));
        }
        match agent().get(url).set("user-agent", concat!("lode/", env!("CARGO_PKG_VERSION"))).call() {
            Ok(r) => return r.into_string().with_context(|| format!("reading {url}")),
            Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => bail!("HTTP {code} for {url}"),
            Err(e) => last = e.to_string(),
        }
    }
    bail!("{url}: {last}")
}

fn get_json(url: &str) -> Result<Value> {
    serde_json::from_str(&get_text(url)?).with_context(|| format!("parsing {url}"))
}

/// "hash  file" lines -> hash of `file`.
fn sum_for(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let h = it.next()?;
        let f = it.next()?.trim_start_matches('*').trim_start_matches("./");
        (f == file).then(|| h.to_string())
    })
}

/// Highest release version matching `req`.
pub fn pick(versions: &[String], req: &Req) -> Option<String> {
    versions
        .iter()
        .filter(|v| parse_version(v).is_some() && req.matches(v))
        .max_by_key(|v| parse_version(v))
        .cloned()
}

fn npm_registry() -> String {
    std::env::var("LODE_NPM_REGISTRY").unwrap_or_else(|_| "https://registry.npmjs.org".into())
}

fn npm_versions(pkg: &str) -> Result<Vec<String>> {
    let doc = get_json(&format!("{}/{}", npm_registry(), pkg.replace('/', "%2f")))?;
    Ok(doc.get("versions").and_then(|v| v.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default())
}

fn npm_artifact(pkg: &str, version: &str) -> Result<Artifact> {
    let doc = get_json(&format!("{}/{}/{version}", npm_registry(), pkg.replace('/', "%2f")))
        .with_context(|| format!("{pkg}@{version} on the npm registry"))?;
    let url = doc.pointer("/dist/tarball").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("{pkg}@{version}: no tarball"))?;
    let digest = match doc.pointer("/dist/integrity").and_then(|v| v.as_str()) {
        Some(i) => Digest::Sri(i.to_string()),
        None => match doc.pointer("/dist/shasum").and_then(|v| v.as_str()) {
            Some(_) => Digest::Unverified("only a sha1 shasum is published"),
            None => Digest::Unverified("no integrity published"),
        },
    };
    Ok(Artifact { version: version.into(), url: url.into(), digest, kind: Kind::TarGz(1) })
}

/// npm package that carries a JS tool, for a version.
pub fn js_package(tool: &str, version: &str) -> &'static str {
    match tool {
        "pnpm" => "pnpm",
        "yarn" if parse_version(version).map(|v| v.major >= 2).unwrap_or(true) => "@yarnpkg/cli-dist",
        _ => "yarn",
    }
}

fn bun_package(p: &Platform) -> String {
    let arch = if p.arch == "aarch64" { "aarch64" } else { "x64" };
    let os = if p.os == "macos" { "darwin" } else { "linux" };
    let musl = if p.os == "linux" && p.libc == "musl" { "-musl" } else { "" };
    format!("@oven/bun-{os}-{arch}{musl}")
}

fn node_base(p: &Platform) -> &'static str {
    if p.os == "linux" && p.libc == "musl" {
        "https://unofficial-builds.nodejs.org/download/release"
    } else {
        "https://nodejs.org/dist"
    }
}

fn node_file_key(p: &Platform) -> String {
    let arch = if p.arch == "aarch64" { "arm64" } else { "x64" };
    match (p.os.as_str(), p.libc.as_str()) {
        ("macos", _) => format!("osx-{arch}-tar"),
        (_, "musl") => format!("linux-{arch}-musl"),
        _ => format!("linux-{arch}"),
    }
}

fn node_tarball(p: &Platform, v: &str) -> String {
    let arch = if p.arch == "aarch64" { "arm64" } else { "x64" };
    let os = if p.os == "macos" { "darwin" } else { "linux" };
    let musl = if p.os == "linux" && p.libc == "musl" { "-musl" } else { "" };
    format!("node-v{v}-{os}-{arch}{musl}.tar.gz")
}

fn uv_triple(p: &Platform) -> String {
    match p.os.as_str() {
        "macos" => format!("{}-apple-darwin", p.arch),
        // The musl build is static and runs on glibc systems too.
        _ => format!("{}-unknown-linux-musl", p.arch),
    }
}

pub fn rust_triple(p: &Platform) -> String {
    match p.os.as_str() {
        "macos" => format!("{}-apple-darwin", p.arch),
        _ => format!("{}-unknown-linux-{}", p.arch, if p.libc == "musl" { "musl" } else { "gnu" }),
    }
}

fn dotnet_rid(p: &Platform) -> String {
    let arch = if p.arch == "aarch64" { "arm64" } else { "x64" };
    match (p.os.as_str(), p.libc.as_str()) {
        ("macos", _) => format!("osx-{arch}"),
        (_, "musl") => format!("linux-musl-{arch}"),
        _ => format!("linux-{arch}"),
    }
}

/// All release versions lode can install for `tool` on `p`.
pub fn versions(tool: &str, p: &Platform) -> Result<Vec<String>> {
    Ok(match tool {
        "node" => {
            let key = node_file_key(p);
            let idx = get_json(&format!("{}/index.json", node_base(p)))?;
            idx.as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|e| e.get("files").and_then(|f| f.as_array()).map(|f| f.iter().any(|x| x.as_str() == Some(&key))).unwrap_or(false))
                .filter_map(|e| e.get("version").and_then(|v| v.as_str()).map(|v| v.trim_start_matches('v').to_string()))
                .collect()
        }
        "bun" => npm_versions("bun")?,
        "pnpm" => npm_versions("pnpm")?,
        "yarn" => {
            let mut v = npm_versions("yarn")?;
            v.retain(|x| x.starts_with("1."));
            v.extend(npm_versions("@yarnpkg/cli-dist")?);
            v
        }
        "uv" => {
            let doc = get_json("https://pypi.org/pypi/uv/json")?;
            doc.get("releases").and_then(|r| r.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default()
        }
        "php" => {
            let suffix = format!("-cli-{}-{}.tar.gz", p.os, p.arch);
            let list = get_json("https://dl.static-php.dev/static-php-cli/common/?format=json")?;
            list.as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|e| e.get("name").and_then(|n| n.as_str()))
                .filter_map(|n| n.strip_prefix("php-").and_then(|r| r.strip_suffix(&suffix)).map(String::from))
                .collect()
        }
        "composer" => {
            let doc = get_json("https://getcomposer.org/versions")?;
            let mut v: Vec<String> = Vec::new();
            for (chan, list) in doc.as_object().cloned().unwrap_or_default() {
                if chan == "snapshot" || chan == "preview" {
                    continue;
                }
                for e in list.as_array().cloned().unwrap_or_default() {
                    if let Some(x) = e.get("version").and_then(|x| x.as_str()) {
                        v.push(x.to_string());
                    }
                }
            }
            v
        }
        "go" => go_index()?.into_iter().map(|(v, _)| v).collect(),
        "zig" => zig_index()?.into_iter().map(|(v, _)| v).collect(),
        _ => bail!("lode cannot list {tool} versions"),
    })
}

/// ziglang.org/download/index.json: releases (no `master`), newest first.
fn zig_index() -> Result<Vec<(String, Value)>> {
    let idx = get_json("https://ziglang.org/download/index.json")?;
    Ok(idx
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| k != "master")
        .collect())
}

/// go.dev/dl: (version without "go", entry).
fn go_index() -> Result<Vec<(String, Value)>> {
    let idx = get_json("https://go.dev/dl/?mode=json&include=all")?;
    Ok(idx
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.get("stable").and_then(|s| s.as_bool()).unwrap_or(false))
        .filter_map(|e| Some((e.get("version")?.as_str()?.trim_start_matches("go").to_string(), e)))
        .collect())
}

/// Find the download for `version` (exact, as listed by `versions`).
pub fn artifact(tool: &str, version: &str, p: &Platform) -> Result<Artifact> {
    let v = version;
    Ok(match tool {
        "node" => {
            let base = format!("{}/v{v}", node_base(p));
            let file = node_tarball(p, v);
            let sums = get_text(&format!("{base}/SHASUMS256.txt"))?;
            let h = sum_for(&sums, &file).ok_or_else(|| anyhow!("node {v} has no build {file} (see {base}/)"))?;
            Artifact { version: v.into(), url: format!("{base}/{file}"), digest: Digest::Sha256(h), kind: Kind::TarGz(1) }
        }
        "bun" => npm_artifact(&bun_package(p), v)?,
        "pnpm" | "yarn" => npm_artifact(js_package(tool, v), v)?,
        "uv" => {
            let file = format!("uv-{}.tar.gz", uv_triple(p));
            let url = format!("https://github.com/astral-sh/uv/releases/download/{v}/{file}");
            let sum = get_text(&format!("{url}.sha256"))?;
            let h = sum.split_whitespace().next().ok_or_else(|| anyhow!("empty checksum for {url}"))?.to_string();
            Artifact { version: v.into(), url, digest: Digest::Sha256(h), kind: Kind::TarGz(1) }
        }
        "php" => Artifact {
            version: v.into(),
            url: format!("https://dl.static-php.dev/static-php-cli/common/php-{v}-cli-{}-{}.tar.gz", p.os, p.arch),
            digest: Digest::Unverified("static-php.dev publishes no checksums"),
            kind: Kind::TarGz(0),
        },
        "composer" => {
            let url = format!("https://getcomposer.org/download/{v}/composer.phar");
            let sum = get_text(&format!("{url}.sha256sum"))?;
            let h = sum.split_whitespace().next().ok_or_else(|| anyhow!("empty checksum for {url}"))?.to_string();
            Artifact { version: v.into(), url, digest: Digest::Sha256(h), kind: Kind::File("composer.phar") }
        }
        "go" => {
            let (os, arch) = (if p.os == "macos" { "darwin" } else { "linux" }, if p.arch == "aarch64" { "arm64" } else { "amd64" });
            let e = go_index()?.into_iter().find(|(x, _)| x == v).map(|x| x.1).ok_or_else(|| anyhow!("go {v} is not on go.dev/dl"))?;
            let f = e
                .get("files")
                .and_then(|f| f.as_array())
                .and_then(|fs| {
                    fs.iter().find(|f| {
                        f.get("os").and_then(|x| x.as_str()) == Some(os)
                            && f.get("arch").and_then(|x| x.as_str()) == Some(arch)
                            && f.get("kind").and_then(|x| x.as_str()) == Some("archive")
                    })
                })
                .ok_or_else(|| anyhow!("go {v} has no {os}-{arch} archive"))?;
            let name = f.get("filename").and_then(|x| x.as_str()).unwrap_or_default();
            let h = f.get("sha256").and_then(|x| x.as_str()).unwrap_or_default();
            Artifact { version: v.into(), url: format!("https://go.dev/dl/{name}"), digest: Digest::Sha256(h.into()), kind: Kind::TarGz(1) }
        }
        "zig" => {
            let os = if p.os == "macos" { "macos" } else { "linux" };
            let key = format!("{}-{os}", p.arch);
            let e = zig_index()?.into_iter().find(|(x, _)| x == v).map(|x| x.1).ok_or_else(|| anyhow!("zig {v} is not on ziglang.org/download"))?;
            let f = e.get(&key).ok_or_else(|| anyhow!("zig {v} has no build for {key}"))?;
            let url = f.get("tarball").and_then(|x| x.as_str()).unwrap_or_default();
            let h = f.get("shasum").and_then(|x| x.as_str()).unwrap_or_default();
            if url.is_empty() || h.is_empty() {
                bail!("ziglang.org lists no download for zig {v} on {key}");
            }
            Artifact { version: v.into(), url: url.into(), digest: Digest::Sha256(h.into()), kind: Kind::TarXz(1) }
        }
        _ => bail!("lode cannot download {tool}"),
    })
}

/// Eclipse Temurin: newest JDK of a feature release (`21`).
pub fn java(major: u64, p: &Platform) -> Result<Artifact> {
    let os = match (p.os.as_str(), p.libc.as_str()) {
        ("macos", _) => "mac",
        (_, "musl") => "alpine-linux",
        _ => "linux",
    };
    let arch = if p.arch == "aarch64" { "aarch64" } else { "x64" };
    let url = format!("https://api.adoptium.net/v3/assets/latest/{major}/hotspot?architecture={arch}&image_type=jdk&os={os}&vendor=eclipse");
    let doc = get_json(&url)?;
    let e = doc.as_array().and_then(|a| a.first()).ok_or_else(|| anyhow!("no Temurin JDK {major} for {os}-{arch}"))?;
    let pkg = e.pointer("/binary/package").ok_or_else(|| anyhow!("no package in Adoptium answer"))?;
    let link = pkg.get("link").and_then(|x| x.as_str()).unwrap_or_default();
    let sum = pkg.get("checksum").and_then(|x| x.as_str()).unwrap_or_default();
    let ver = e.pointer("/version/openjdk_version").and_then(|x| x.as_str()).unwrap_or("").to_string();
    // "21.0.13.1+2-LTS" -> "21.0.13.1+2"
    let ver = ver.split("-LTS").next().unwrap_or(&ver).to_string();
    if link.is_empty() || sum.is_empty() {
        bail!("Adoptium returned no download for JDK {major}");
    }
    Ok(Artifact { version: ver, url: link.into(), digest: Digest::Sha256(sum.into()), kind: Kind::TarGz(1) })
}

/// .NET SDK: the newest SDK matching `req` (or exactly `exact`).
pub fn dotnet(req: &Req, p: &Platform) -> Result<Artifact> {
    let idx = get_json("https://builds.dotnet.microsoft.com/dotnet/release-metadata/releases-index.json")?;
    let rid = dotnet_rid(p);
    let mut best: Option<(semver::Version, String, Value)> = None;
    for ch in idx.get("releases-index").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
        let chan = ch.get("channel-version").and_then(|x| x.as_str()).unwrap_or("");
        let Some(cv) = parse_version(chan) else { continue };
        // Skip channels that cannot hold a match (probe each feature band).
        let could = matches!(req, Req::Any)
            || matches!(req, Req::Exact(e) if e.starts_with(&format!("{}.{}.", cv.major, cv.minor)))
            || (1..10).any(|b| [0, 1, 50, 99].iter().any(|k| req.matches(&format!("{}.{}.{}", cv.major, cv.minor, b * 100 + k))));
        if !could {
            continue;
        }
        if matches!(req, Req::Any) && ch.get("release-type").and_then(|x| x.as_str()) != Some("lts") {
            continue;
        }
        let Some(rel_url) = ch.get("releases.json").and_then(|x| x.as_str()) else { continue };
        let rel = get_json(rel_url)?;
        for r in rel.get("releases").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
            let mut sdks = r.get("sdks").and_then(|x| x.as_array()).cloned().unwrap_or_default();
            if let Some(s) = r.get("sdk") {
                sdks.push(s.clone());
            }
            for s in sdks {
                let Some(v) = s.get("version").and_then(|x| x.as_str()) else { continue };
                let Some(pv) = parse_version(v) else { continue };
                if !req.matches(v) || best.as_ref().map(|b| b.0 >= pv).unwrap_or(false) {
                    continue;
                }
                best = Some((pv, v.to_string(), s));
            }
        }
        if matches!(req, Req::Any) && best.is_some() {
            break; // newest LTS channel comes first
        }
    }
    let (_, v, s) = best.ok_or_else(|| anyhow!(".NET SDK {} not found in the release metadata", req.describe()))?;
    let name = format!("dotnet-sdk-{rid}.tar.gz");
    let f = s
        .get("files")
        .and_then(|x| x.as_array())
        .and_then(|fs| fs.iter().find(|f| f.get("name").and_then(|n| n.as_str()) == Some(&name)))
        .ok_or_else(|| anyhow!(".NET SDK {v} has no {name}"))?;
    let url = f.get("url").and_then(|x| x.as_str()).unwrap_or_default();
    let hash = f.get("hash").and_then(|x| x.as_str()).unwrap_or_default();
    Ok(Artifact { version: v, url: url.into(), digest: Digest::Sha512(hash.into()), kind: Kind::TarGz(0) })
}

pub fn rustup_init(p: &Platform) -> Result<Artifact> {
    let url = format!("https://static.rust-lang.org/rustup/dist/{}/rustup-init", rust_triple(p));
    let sum = get_text(&format!("{url}.sha256"))?;
    let h = sum.split_whitespace().next().ok_or_else(|| anyhow!("empty checksum for {url}"))?.to_string();
    Ok(Artifact { version: "latest".into(), url, digest: Digest::Sha256(h), kind: Kind::File("rustup-init") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_lines() {
        let s = "abc  node-v1-darwin-arm64.tar.gz\ndef *./rustup-init\n";
        assert_eq!(sum_for(s, "node-v1-darwin-arm64.tar.gz").as_deref(), Some("abc"));
        assert_eq!(sum_for(s, "rustup-init").as_deref(), Some("def"));
    }

    #[test]
    fn picking() {
        let v: Vec<String> = ["20.1.0", "22.3.0", "22.11.0", "23.0.0-rc.1", "21.0.0"].iter().map(|s| s.to_string()).collect();
        let r = super::super::pins::parse_npm_range("22").unwrap();
        assert_eq!(pick(&v, &r).as_deref(), Some("22.11.0"));
        assert_eq!(pick(&v, &Req::Any).as_deref(), Some("22.11.0"));
    }

    #[test]
    fn names() {
        let mac = Platform { os: "macos".into(), arch: "aarch64".into(), libc: "none".into() };
        let alp = Platform { os: "linux".into(), arch: "x86_64".into(), libc: "musl".into() };
        let deb = Platform { os: "linux".into(), arch: "aarch64".into(), libc: "gnu".into() };
        assert_eq!(bun_package(&mac), "@oven/bun-darwin-aarch64");
        assert_eq!(bun_package(&alp), "@oven/bun-linux-x64-musl");
        assert_eq!(node_tarball(&alp, "22.1.0"), "node-v22.1.0-linux-x64-musl.tar.gz");
        assert_eq!(node_tarball(&deb, "22.1.0"), "node-v22.1.0-linux-arm64.tar.gz");
        assert_eq!(uv_triple(&deb), "aarch64-unknown-linux-musl");
        assert_eq!(rust_triple(&deb), "aarch64-unknown-linux-gnu");
        assert_eq!(dotnet_rid(&alp), "linux-musl-x64");
        assert_eq!(js_package("yarn", "1.22.22"), "yarn");
        assert_eq!(js_package("yarn", "4.5.0"), "@yarnpkg/cli-dist");
    }
}
