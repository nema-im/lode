//! npm projects: install `node_modules` from `package-lock.json` (v2/v3)
//! out of the shared store, without running npm's installer.
//!
//! The lockfile already lists the exact `node_modules` layout (every
//! `node_modules/...` path with its tarball URL and integrity), so lode only
//! has to fetch each tarball once, unpack it into the store and place the
//! files. Packages with install scripts are rebuilt by `npm rebuild`
//! afterwards, on a private copy, so the store stays pristine.

use crate::home::Home;
use crate::registry::Auth;
use crate::store::{self, Entry, LinkMode, PackageIndex};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::Value;
use sha2::Digest;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub const ECO: &str = "npm";
pub const STATE_FILE: &str = ".lode-state";

#[derive(Debug, Clone)]
pub struct LockEntry {
    /// Path relative to the project root, e.g. `node_modules/a/node_modules/b`.
    pub path: String,
    pub name: String,
    pub version: String,
    pub resolved: Option<String>,
    pub integrity: Option<String>,
    pub link: bool,
    pub dev: bool,
    pub optional: bool,
    pub has_install_script: bool,
    pub bin: BTreeMap<String, String>,
    pub os: Vec<String>,
    pub cpu: Vec<String>,
    pub libc: Vec<String>,
    pub in_bundle: bool,
    /// Names this package depends on (all kinds), for reachability.
    pub deps: Vec<String>,
}

impl LockEntry {
    /// Store key: name, version and a short hash of the integrity, so two
    /// tarballs that claim the same version but differ never collide.
    pub fn key(&self) -> String {
        let id = self.integrity.as_deref().or(self.resolved.as_deref()).unwrap_or("");
        let h = blake3::hash(id.as_bytes()).to_hex();
        format!("{}@{}-{}", self.name, self.version, &h[..16])
    }
}

pub struct Lockfile {
    pub entries: Vec<LockEntry>,
    pub root_deps: Vec<String>,
    pub raw_hash: String,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn dep_names(e: &Value, with_dev: bool) -> Vec<String> {
    let mut kinds = vec!["dependencies", "optionalDependencies", "peerDependencies"];
    if with_dev {
        kinds.push("devDependencies");
    }
    let mut out = Vec::new();
    for k in kinds {
        if let Some(m) = e.get(k).and_then(|x| x.as_object()) {
            out.extend(m.keys().cloned());
        }
    }
    out
}

fn bins(v: &Value, name: &str) -> BTreeMap<String, String> {
    match v {
        Value::Object(m) => m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect(),
        Value::String(s) => {
            let short = name.rsplit('/').next().unwrap_or(name).to_string();
            [(short, s.clone())].into_iter().collect()
        }
        _ => BTreeMap::new(),
    }
}

pub fn read_lockfile(root: &Path) -> Result<Lockfile> {
    let p = root.join("package-lock.json");
    let raw = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    let v: Value = serde_json::from_slice(&raw)?;
    let ver = v.get("lockfileVersion").and_then(|x| x.as_u64()).unwrap_or(1);
    let pkgs = v
        .get("packages")
        .and_then(|x| x.as_object())
        .ok_or_else(|| anyhow!("package-lock.json v{ver} has no \"packages\" map; run `npm install --lockfile-version 3` once"))?;
    let mut entries = Vec::new();
    let mut root_deps = Vec::new();
    for (path, e) in pkgs {
        if path.is_empty() {
            root_deps = dep_names(e, true);
            continue;
        }
        let name = match e.get("name").and_then(|x| x.as_str()) {
            Some(n) => n.to_string(),
            None => match path.rfind("node_modules/") {
                Some(i) => path[i + "node_modules/".len()..].to_string(),
                None => path.rsplit('/').next().unwrap_or(path).to_string(),
            },
        };
        let b = |k: &str| e.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
        let s = |k: &str| e.get(k).and_then(|x| x.as_str()).map(String::from);
        entries.push(LockEntry {
            path: path.clone(),
            bin: bins(e.get("bin").unwrap_or(&Value::Null), &name),
            name,
            version: s("version").unwrap_or_default(),
            resolved: s("resolved"),
            integrity: s("integrity"),
            link: b("link"),
            dev: b("dev"),
            optional: b("optional") || b("devOptional"),
            has_install_script: b("hasInstallScript"),
            os: strings(e.get("os").unwrap_or(&Value::Null)),
            cpu: strings(e.get("cpu").unwrap_or(&Value::Null)),
            libc: strings(e.get("libc").unwrap_or(&Value::Null)),
            in_bundle: b("inBundle"),
            // Workspace packages (not under node_modules) bring their dev deps.
            deps: dep_names(e, !path.contains("node_modules/")),
        });
    }
    Ok(Lockfile { entries, root_deps, raw_hash: blake3::hash(&raw).to_hex().to_string() })
}

fn this_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        o => o,
    }
}
fn this_cpu() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        a => a,
    }
}
/// The C library of the system lode runs on, not of the lode binary: the
/// release binary is static musl and also runs on Debian (glibc) images.
pub(crate) fn this_libc() -> &'static str {
    if cfg!(target_os = "linux") {
        let musl = std::fs::read_dir("/lib")
            .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("ld-musl-")))
            .unwrap_or(false);
        if musl {
            "musl"
        } else {
            "glibc"
        }
    } else {
        "glibc"
    }
}

/// npm's `os`/`cpu`/`libc` rule: a list of allowed values, `!x` excludes.
fn allowed(list: &[String], me: &str) -> bool {
    if list.is_empty() {
        return true;
    }
    let neg: Vec<&str> = list.iter().filter_map(|s| s.strip_prefix('!')).collect();
    if neg.contains(&me) {
        return false;
    }
    let pos: Vec<&String> = list.iter().filter(|s| !s.starts_with('!')).collect();
    pos.is_empty() || pos.iter().any(|s| s.as_str() == me)
}

/// A target system for native packages, e.g. `darwin-arm64` or
/// `linux-arm64-musl` (Alpine containers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub cpu: String,
    pub libc: String,
}

impl Platform {
    pub fn host() -> Platform {
        Platform { os: this_os().into(), cpu: this_cpu().into(), libc: this_libc().into() }
    }
    pub fn parse(s: &str) -> Option<Platform> {
        if s == "host" {
            return Some(Platform::host());
        }
        let p: Vec<&str> = s.split('-').collect();
        let cpu = |c: &str| match c {
            "aarch64" => "arm64".to_string(),
            "amd64" | "x86_64" => "x64".to_string(),
            c => c.to_string(),
        };
        match p.as_slice() {
            [os, c] => Some(Platform { os: os.to_string(), cpu: cpu(c), libc: "glibc".into() }),
            [os, c, l] => Some(Platform { os: os.to_string(), cpu: cpu(c), libc: if *l == "gnu" { "glibc".into() } else { l.to_string() } }),
            _ => None,
        }
    }
    pub fn name(&self) -> String {
        if self.os == "linux" {
            format!("{}-{}-{}", self.os, self.cpu, if self.libc == "glibc" { "gnu" } else { &self.libc })
        } else {
            format!("{}-{}", self.os, self.cpu)
        }
    }
    pub fn is_host(&self) -> bool {
        *self == Platform::host() || (self.os == this_os() && self.cpu == this_cpu() && self.os != "linux")
    }
    fn accepts(&self, e: &LockEntry) -> bool {
        allowed(&e.os, &self.os) && allowed(&e.cpu, &self.cpu) && (self.os != "linux" || allowed(&e.libc, &self.libc))
    }
}

/// Installed for any of the target platforms.
pub fn platform_ok_for(e: &LockEntry, plats: &[Platform]) -> bool {
    plats.iter().any(|p| p.accepts(e))
}


/// Node's lookup: from package dir `from`, find `name` in the nearest
/// enclosing node_modules.
fn resolve<'a>(by_path: &HashMap<&str, &'a LockEntry>, from: &str, name: &str) -> Option<&'a LockEntry> {
    let mut base = from.to_string();
    loop {
        let cand = if base.is_empty() { format!("node_modules/{name}") } else { format!("{base}/node_modules/{name}") };
        if let Some(e) = by_path.get(cand.as_str()) {
            return Some(e);
        }
        if base.is_empty() {
            return None;
        }
        // Step out of the innermost node_modules/<pkg> (or a workspace dir).
        base = match base.rfind("/node_modules/") {
            Some(i) => base[..i].to_string(),
            None => match base.strip_prefix("node_modules/") {
                Some(_) => String::new(),
                None => String::new(),
            },
        };
    }
}

/// Paths reachable from the root through packages that are installed on
/// this platform. npm drops optional packages only needed by skipped ones.
fn reachable(lock: &Lockfile, omit_dev: bool, plats: &[Platform]) -> HashSet<String> {
    let by_path: HashMap<&str, &LockEntry> = lock.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack: Vec<(String, String)> = lock.root_deps.iter().map(|n| (String::new(), n.clone())).collect();
    // Workspaces are roots too.
    for e in &lock.entries {
        if !e.path.contains("node_modules/") {
            seen.insert(e.path.clone());
            stack.extend(e.deps.iter().map(|n| (e.path.clone(), n.clone())));
        }
    }
    while let Some((from, name)) = stack.pop() {
        let Some(mut e) = resolve(&by_path, &from, &name) else { continue };
        if e.link {
            if let Some(t) = e.resolved.as_deref().and_then(|t| by_path.get(t)) {
                seen.insert(e.path.clone());
                e = t;
            }
        }
        if (omit_dev && e.dev) || !platform_ok_for(e, plats) || !seen.insert(e.path.clone()) {
            continue;
        }
        stack.extend(e.deps.iter().map(|n| (e.path.clone(), n.clone())));
    }
    seen
}

/// Check a tarball against an SRI string (`sha512-<base64>`, possibly several).
fn verify(data: &[u8], sri: &str) -> Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut checked = false;
    for part in sri.split_whitespace() {
        let (algo, want) = match part.split_once('-') {
            Some(x) => x,
            None => continue,
        };
        let got = match algo {
            "sha512" => b64.encode(sha2::Sha512::digest(data)),
            "sha256" => b64.encode(sha2::Sha256::digest(data)),
            "sha1" => b64.encode(sha1::Sha1::digest(data)),
            _ => continue,
        };
        checked = true;
        if got == want {
            return Ok(());
        }
    }
    if checked {
        bail!("integrity mismatch");
    }
    Ok(())
}

/// npm's own cache (`~/.npm/_cacache`) is content-addressed by integrity
/// too: reuse it, so migrating an existing machine downloads almost nothing.
fn npm_cache_get(sri: &str) -> Option<Vec<u8>> {
    let root = std::env::var_os("npm_config_cache")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::home::dirs_home().join(".npm"))
        .join("_cacache/content-v2");
    let b64 = base64::engine::general_purpose::STANDARD;
    for part in sri.split_whitespace() {
        let (algo, want) = part.split_once('-')?;
        let raw = b64.decode(want).ok()?;
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let p = root.join(algo).join(&hex[..2]).join(&hex[2..4]).join(&hex[4..]);
        if let Ok(d) = std::fs::read(&p) {
            return Some(d);
        }
    }
    None
}

fn safe_rel(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(x) => out.push(x),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// Unpack an npm tarball into the store; returns its file list.
pub fn ingest_tarball(home: &Home, key: &str, data: &[u8]) -> Result<PackageIndex> {
    let gz = flate2::read::GzDecoder::new(data);
    let mut ar = tar::Archive::new(gz);
    let mut files: Vec<Entry> = Vec::new();
    let mut seen = HashSet::new();
    for ent in ar.entries()? {
        let mut ent = ent?;
        let path = ent.path()?.to_path_buf();
        // Strip the top directory ("package/" for almost every tarball).
        let rel: PathBuf = path.components().skip(1).collect();
        let rel = match safe_rel(&rel) {
            Some(r) if !r.as_os_str().is_empty() => r,
            _ => continue,
        };
        let rel_s = rel.to_string_lossy().replace('\\', "/");
        let kind = ent.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !seen.insert(rel_s.clone()) {
            // Duplicate entries: the last one wins, as with npm.
            files.retain(|f| f.path != rel_s);
        }
        if kind.is_symlink() {
            let target = ent.link_name()?.map(|t| t.to_string_lossy().to_string()).unwrap_or_default();
            files.push(Entry { path: rel_s, hash: String::new(), exec: false, symlink: Some(target), size: 0 });
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let mode = ent.header().mode().unwrap_or(0o644);
        let mut buf = Vec::with_capacity(ent.size() as usize);
        ent.read_to_end(&mut buf)?;
        let exec = mode & 0o111 != 0;
        let hash = store::put(home, &buf, exec)?;
        files.push(Entry { path: rel_s, hash, exec, symlink: None, size: buf.len() as u64 });
    }
    Ok(PackageIndex { key: key.to_string(), files })
}

pub struct InstallReport {
    pub platforms: Vec<String>,
    pub deferred: Vec<String>,
    pub packages: usize,
    pub fetched: usize,
    pub fetched_bytes: u64,
    pub skipped_platform: usize,
    pub rebuilt: Vec<String>,
    pub refs: Vec<(String, u64)>,
}

pub struct InstallOpts {
    pub omit_dev: bool,
    pub ignore_scripts: bool,
    pub jobs: usize,
    pub quiet: bool,
    /// Target systems for native packages; empty = what the project was
    /// installed for before, else where it runs (see `detect_platforms`).
    pub platforms: Vec<Platform>,
    /// Base image of the container that runs the project, for install
    /// scripts that must run on its platform.
    pub container_image: Option<String>,
}

/// Install scripts that only check or report and are redundant under lode:
/// lode already places the right per-platform binary package
/// (`@esbuild/linux-arm64`, `@swc/core-linux-arm64-gnu`, ...).
fn script_redundant(e: &LockEntry) -> bool {
    let major = |v: &str| v.split('.').next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
    let minor = |v: &str| v.split('.').nth(1).and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
    match e.name.as_str() {
        "esbuild" | "@swc/core" | "@parcel/watcher" | "unrs-resolver" | "@tailwindcss/oxide" | "lightningcss" => true,
        "@biomejs/biome" | "@rolldown/binding" | "oxc-resolver" => true,
        // Donation banners.
        "core-js" | "core-js-pure" | "es5-ext" | "swiper" => true,
        // sharp >= 0.33 ships @img/sharp-<platform> packages; older versions download libvips.
        "sharp" => major(&e.version) > 0 || minor(&e.version) >= 33,
        _ => false,
    }
}

/// Run install scripts for a container platform in a throwaway container of
/// the project's base image, so they fetch or compile for Linux, not for
/// this Mac. Returns false if Docker is not available.
fn rebuild_in_container(root: &Path, image: &str, plat: &Platform, names: &[String], quiet: bool) -> Result<bool> {
    let docker = std::process::Command::new("docker").args(["info", "--format", "{{.ServerVersion}}"]).output();
    if !docker.map(|o| o.status.success()).unwrap_or(false) {
        return Ok(false);
    }
    #[cfg(unix)]
    let user = {
        let (u, g) = unsafe { (libc::getuid(), libc::getgid()) };
        format!("{u}:{g}")
    };
    #[cfg(not(unix))]
    let user = "1000:1000".to_string();
    let arch = if plat.cpu == "x64" { "amd64" } else { "arm64" };
    if !quiet {
        eprintln!("  running install scripts in {image} ({}): {}", plat.name(), names.join(", "));
    }
    let st = std::process::Command::new("docker")
        .args(["run", "--rm", "--platform", &format!("linux/{arch}"), "--user", &user])
        .args(["-e", "HOME=/tmp", "-e", "npm_config_cache=/tmp/.npm", "-e", "npm_config_update_notifier=false"])
        .arg("-v")
        .arg(format!("{}:/app", root.display()))
        .args(["-w", "/app", image, "npm", "rebuild"])
        .args(names)
        .stdout(if quiet { std::process::Stdio::null() } else { std::process::Stdio::inherit() })
        .status()
        .context("running docker")?;
    if !st.success() {
        bail!("`npm rebuild {}` in {image} failed", names.join(" "));
    }
    Ok(true)
}

pub const PLATFORM_FILE: &str = ".lode-platforms";
pub const REBUILD_FILE: &str = ".lode-rebuild";
pub const LOCK_SHA_FILE: &str = ".lock-sha";

/// Platforms the current node_modules was installed for.
pub fn stored_platforms(root: &Path) -> Vec<Platform> {
    std::fs::read_to_string(root.join("node_modules").join(PLATFORM_FILE))
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(Platform::parse)
        .collect()
}

/// Platforms the native packages already in node_modules were installed
/// for (a darwin binary there means the project also runs on this Mac).
/// Keeps a first `lode install` from dropping what is in use.
pub fn existing_platforms(root: &Path) -> Vec<Platform> {
    let Ok(lock) = read_lockfile(root) else { return vec![] };
    let mut out: Vec<Platform> = Vec::new();
    for e in &lock.entries {
        if e.os.is_empty() || e.cpu.is_empty() || !root.join(&e.path).join("package.json").exists() {
            continue;
        }
        let os = e.os.iter().find(|o| !o.starts_with('!'));
        let cpu = e.cpu.iter().find(|c| !c.starts_with('!'));
        if let (Some(os), Some(cpu)) = (os, cpu) {
            let libc = e.libc.iter().find(|l| !l.starts_with('!')).cloned().unwrap_or_else(|| "glibc".into());
            let p = Platform { os: os.clone(), cpu: cpu.clone(), libc };
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Where does this project run? `lode.toml` (`[npm] platforms = [...]`)
/// wins; else a docker-compose service that bind-mounts the directory
/// means its container's platform; else this machine.
pub fn detect_platforms(root: &Path) -> (Vec<Platform>, String) {
    if let Ok(s) = std::fs::read_to_string(root.join("lode.toml")) {
        if let Ok(t) = s.parse::<toml::Table>() {
            if let Some(a) = t.get("npm").and_then(|n| n.get("platforms")).and_then(|x| x.as_array()) {
                let v: Vec<Platform> = a.iter().filter_map(|x| x.as_str()).filter_map(Platform::parse).collect();
                if !v.is_empty() {
                    return (v, "lode.toml".into());
                }
            }
        }
    }
    if let Some((p, why)) = crate::compose::container_platform(root) {
        return (vec![p], why);
    }
    (vec![Platform::host()], "this machine".into())
}

/// Directories this lockfile owns (removed before a fresh install).
fn module_roots(lock: &Lockfile) -> Vec<String> {
    let mut roots: HashSet<String> = HashSet::new();
    roots.insert("node_modules".into());
    for e in &lock.entries {
        if !e.path.starts_with("node_modules/") {
            if let Some(i) = e.path.find("/node_modules/") {
                roots.insert(format!("{}/node_modules", &e.path[..i]));
            }
        }
    }
    let mut v: Vec<String> = roots.into_iter().collect();
    v.sort();
    v
}

pub fn artifact_dirs(root: &Path) -> Vec<PathBuf> {
    match read_lockfile(root) {
        Ok(l) => module_roots(&l).into_iter().map(|r| root.join(r)).filter(|p| p.exists()).collect(),
        Err(_) => [root.join("node_modules")].into_iter().filter(|p| p.exists()).collect(),
    }
}

pub fn is_current(root: &Path) -> bool {
    let lock = match std::fs::read(root.join("package-lock.json")) {
        Ok(b) => b,
        Err(_) => return false,
    };
    let want = blake3::hash(&lock).to_hex().to_string();
    std::fs::read_to_string(root.join("node_modules").join(STATE_FILE)).map(|s| s.trim() == want).unwrap_or(false)
}

/// npm range -> Cargo `VersionReq`, for the common forms. `None` = not checkable here
/// (tags, urls, aliases, `||`), so the caller skips it instead of guessing.
fn npm_req(spec: &str) -> Option<semver::VersionReq> {
    let s = spec.trim();
    if s.is_empty() || s.contains("||") || s.contains(':') || s.contains('/') || s.contains(" - ") {
        return None;
    }
    if s == "*" || s == "latest" || s == "x" {
        return semver::VersionReq::parse("*").ok();
    }
    let parts: Vec<String> = s
        .split_whitespace()
        .map(|p| {
            let p = p.replace(".x", ".*").replace(".X", ".*");
            // npm: a bare version is exact; Cargo would read it as ^.
            if p.chars().next().map_or(false, |c| c.is_ascii_digit()) { format!("={p}") } else { p }
        })
        .collect();
    semver::VersionReq::parse(&parts.join(", ")).ok()
}

/// Like `npm ci`: refuse a lockfile that no longer satisfies package.json.
/// npm install would quietly re-resolve; installing the stale lock instead
/// silently ships an older version than package.json asks for.
fn check_in_sync(root: &Path, lock: &Lockfile) -> Result<()> {
    let Ok(raw) = std::fs::read(root.join("package.json")) else { return Ok(()) };
    let pkg: Value = serde_json::from_slice(&raw)?;
    let have: BTreeMap<&str, &str> = lock
        .entries
        .iter()
        .filter_map(|e| e.path.strip_prefix("node_modules/").filter(|n| !n.contains("node_modules/")).map(|n| (n, e.version.as_str())))
        .collect();
    let mut bad = Vec::new();
    for kind in ["dependencies", "devDependencies", "optionalDependencies"] {
        let Some(m) = pkg.get(kind).and_then(|x| x.as_object()) else { continue };
        for (name, spec) in m {
            let Some(spec) = spec.as_str() else { continue };
            let Some(req) = npm_req(spec) else { continue };
            match have.get(name.as_str()) {
                None if kind == "optionalDependencies" => {}
                None => bad.push(format!("{name} {spec}: not in package-lock.json")),
                Some(v) => {
                    if let Ok(v) = semver::Version::parse(v) {
                        if !req.matches(&v) && v.pre.is_empty() {
                            bad.push(format!("{name} {spec}: lockfile has {v}"));
                        }
                    }
                }
            }
        }
    }
    if bad.is_empty() || std::env::var_os("LODE_ALLOW_STALE_LOCK").is_some() {
        return Ok(());
    }
    Err(anyhow!(
        "package-lock.json is out of sync with package.json:\n  {}\nRun `npm install --package-lock-only` and commit the lockfile (or set LODE_ALLOW_STALE_LOCK=1).",
        bad.join("\n  ")
    ))
}

pub fn install(home: &Home, auth: &Auth, root: &Path, o: &InstallOpts) -> Result<InstallReport> {
    let lock = read_lockfile(root)?;
    check_in_sync(root, &lock)?;
    let plats: Vec<Platform> = if o.platforms.is_empty() { vec![Platform::host()] } else { o.platforms.clone() };
    let reach = reachable(&lock, o.omit_dev, &plats);
    let mut want: Vec<&LockEntry> = Vec::new();
    let mut skipped_platform = 0;
    for e in &lock.entries {
        if o.omit_dev && e.dev {
            continue;
        }
        // Optional packages nobody installed on this platform needs.
        if e.optional && !reach.contains(&e.path) {
            if std::env::var_os("LODE_DEBUG").is_some() {
                eprintln!("  pruned optional {}", e.path);
            }
            if !platform_ok_for(e, &plats) {
                skipped_platform += 1;
            }
            continue;
        }
        if e.link {
            want.push(e);
            continue;
        }
        if !e.path.contains("node_modules/") {
            // Workspace package source folder: lives in the repo, nothing to fetch.
            continue;
        }
        if e.in_bundle {
            continue; // shipped inside its parent's tarball
        }
        if !platform_ok_for(e, &plats) {
            skipped_platform += 1;
            continue;
        }
        want.push(e);
    }

    // 1. Fetch what the store does not have yet (in parallel).
    let mut todo: Vec<&LockEntry> = Vec::new();
    let mut seen = HashSet::new();
    for e in &want {
        if e.link {
            continue;
        }
        let k = e.key();
        if seen.insert(k.clone()) && store::load_index(home, ECO, &k).is_none() {
            todo.push(e);
        }
    }
    let fetched = todo.len();
    let queue = Mutex::new(todo);
    let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let bytes = std::sync::atomic::AtomicU64::new(0);
    let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(300)).build();
    std::thread::scope(|s| {
        for _ in 0..o.jobs.max(1) {
            s.spawn(|| loop {
                let e = match queue.lock().unwrap().pop() {
                    Some(e) => e,
                    None => break,
                };
                let r = (|| -> Result<()> {
                    let url = e.resolved.as_deref().ok_or_else(|| anyhow!("no \"resolved\" URL"))?;
                    let data = if let Some(rel) = url.strip_prefix("file:").filter(|f| f.ends_with(".tgz") || f.ends_with(".tar.gz")) {
                        // Local tarball (`npm install ./vendor/x.tgz`). Only with an integrity:
                        // the store key would otherwise be just the path, shared by every project.
                        if e.integrity.is_none() {
                            bail!("local tarball {url} has no integrity in package-lock.json; run `npm install` once to record it");
                        }
                        std::fs::read(root.join(rel)).with_context(|| format!("reading {}", root.join(rel).display()))?
                    } else if !url.starts_with("http") {
                        bail!("unsupported source {url} (git and folder deps are not handled yet)");
                    } else {
                        match e.integrity.as_deref().and_then(npm_cache_get) {
                            Some(d) => d,
                            None => crate::registry::fetch(&agent, auth, url)?,
                        }
                    };
                    if let Some(sri) = &e.integrity {
                        verify(&data, sri)?;
                    }
                    bytes.fetch_add(data.len() as u64, std::sync::atomic::Ordering::Relaxed);
                    let idx = ingest_tarball(home, &e.key(), &data)?;
                    store::save_index(home, ECO, &idx)?;
                    Ok(())
                })();
                if let Err(err) = r {
                    errors.lock().unwrap().push(format!("{}@{}: {err:#}", e.name, e.version));
                }
            });
        }
    });
    let errors = errors.into_inner().unwrap();
    if !errors.is_empty() {
        for e in errors.iter().take(20) {
            eprintln!("  error: {e}");
        }
        bail!("{} package(s) could not be fetched", errors.len());
    }

    // 2. Lay out node_modules exactly as the lockfile says. Old trees are
    // moved aside and deleted in the background while the new one is built.
    let mut trash: Vec<PathBuf> = Vec::new();
    for r in module_roots(&lock) {
        let p = root.join(&r);
        if p.symlink_metadata().is_ok() {
            let t = root.join(format!(".lode-trash-{}-{}", std::process::id(), trash.len()));
            std::fs::rename(&p, &t).with_context(|| format!("moving {} aside", p.display()))?;
            trash.push(t);
        }
    }
    let cleaner = std::thread::spawn(move || {
        for t in trash {
            let _ = store::remove_tree_fast(&t);
        }
    });
    let mode = LinkMode::default_for_platform();
    let by_path: HashMap<&str, &LockEntry> = lock.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut refs: Vec<(String, u64)> = Vec::new();
    // Parents before children: group by nesting depth, parallel within a depth.
    let mut by_depth: BTreeMap<usize, Vec<&LockEntry>> = BTreeMap::new();
    for e in &want {
        by_depth.entry(e.path.matches("node_modules/").count()).or_default().push(e);
    }
    let dir_clone = cfg!(target_os = "macos") && mode == LinkMode::Clone;
    for (_, level) in by_depth {
        let q = Mutex::new(level.clone());
        let errs: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let got: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| loop {
                    let Some(e) = q.lock().unwrap().pop() else { break };
                    let r = (|| -> Result<()> {
                        let dst = root.join(&e.path);
                        let parent = dst.parent().unwrap();
                        std::fs::create_dir_all(parent)?;
                        if e.link {
                            let target = e.resolved.as_deref().unwrap_or("");
                            store::symlink(&relative(&root.join(target), parent), &dst)?;
                            return Ok(());
                        }
                        let idx = store::load_index(home, ECO, &e.key())
                            .ok_or_else(|| anyhow!("{} missing from store", e.key()))?;
                        let mut done = false;
                        if dir_clone && !dst.exists() {
                            let tree = store::ensure_tree(home, ECO, &idx)?;
                            done = store::clone_dir(&tree, &dst).is_ok();
                        }
                        if !done {
                            // A package that runs install scripts may rewrite its own
                            // files: never hand it a hard link into the store.
                            let m = if e.has_install_script && mode == LinkMode::Hardlink { LinkMode::Copy } else { mode };
                            store::materialize(home, &idx, &dst, m)?;
                        }
                        got.lock().unwrap().push((e.key(), idx.bytes()));
                        Ok(())
                    })();
                    if let Err(err) = r {
                        errs.lock().unwrap().push(format!("{}: {err:#}", e.path));
                    }
                });
            }
        });
        let errs = errs.into_inner().unwrap();
        if let Some(e) = errs.first() {
            bail!("placing packages failed ({} errors), first: {e}", errs.len());
        }
        refs.extend(got.into_inner().unwrap());
    }

    // 3. Bin links, as npm makes them: <nearest node_modules>/.bin/<name>.
    for e in &want {
        let bin = if e.link {
            e.resolved.as_deref().and_then(|t| by_path.get(t)).map(|t| t.bin.clone()).unwrap_or_default()
        } else {
            e.bin.clone()
        };
        if bin.is_empty() {
            continue;
        }
        let i = e.path.rfind("node_modules/").unwrap_or(0);
        let nm = &e.path[..i + "node_modules".len()];
        let pkg_rel = &e.path[i + "node_modules/".len()..];
        let bin_dir = root.join(nm).join(".bin");
        std::fs::create_dir_all(&bin_dir)?;
        for (name, target) in &bin {
            let target = target.trim_start_matches("./");
            let link = bin_dir.join(name.rsplit('/').next().unwrap_or(name));
            let _ = std::fs::remove_file(&link);
            store::symlink(&format!("../{pkg_rel}/{target}"), &link)?;
            make_executable(&root.join(&e.path).join(target), mode)?;
        }
    }

    // 4. Install scripts (native addons, downloaded binaries, ...). Those
    // for this machine run now; those for a container platform are listed
    // in node_modules/.lode-rebuild for the container to run once on start.
    let host = Platform::host();
    let host_target = plats.iter().any(|p| p.is_host());
    let foreign: Vec<&Platform> = plats.iter().filter(|p| !p.is_host()).collect();
    let mut rebuilt: Vec<String> = Vec::new();
    let mut later: Vec<String> = Vec::new();
    if !o.ignore_scripts {
        let scripted: Vec<&&LockEntry> =
            want.iter().filter(|e| e.has_install_script && !e.link && !script_redundant(e)).collect();
        let mut names: Vec<String> =
            scripted.iter().filter(|e| host_target && host.accepts(e)).map(|e| e.name.clone()).collect();
        later = scripted.iter().filter(|e| foreign.iter().any(|p| p.accepts(e))).map(|e| e.name.clone()).collect();
        names.sort();
        names.dedup();
        later.sort();
        later.dedup();
        if !names.is_empty() {
            if !o.quiet {
                eprintln!("  running install scripts: {}", names.join(", "));
            }
            // npm and the scripts need node: the project's pinned one, provisioned if missing.
            let node = crate::tools::get(home, root, "node")?;
            let st = node
                .sibling(npm_cmd())
                .arg("rebuild")
                .args(&names)
                .current_dir(root)
                .stdout(if o.quiet { std::process::Stdio::null() } else { std::process::Stdio::inherit() })
                .status()
                .context("running `npm rebuild`")?;
            if !st.success() {
                bail!("`npm rebuild {}` failed", names.join(" "));
            }
            rebuilt = names;
        }
        // Foreign platform: run them where they belong (a container of the
        // project's image), then nothing is left over.
        if !later.is_empty() {
            if let (Some(image), Some(plat)) = (o.container_image.as_deref(), foreign.first()) {
                if rebuild_in_container(root, image, plat, &later, o.quiet)? {
                    rebuilt.extend(later.drain(..));
                }
            }
        }
    }

    let nm = root.join("node_modules");
    std::fs::create_dir_all(&nm)?;
    std::fs::write(nm.join(STATE_FILE), &lock.raw_hash)?;
    std::fs::write(nm.join(PLATFORM_FILE), plats.iter().map(|p| p.name()).collect::<Vec<_>>().join(" ") + "\n")?;
    if later.is_empty() {
        let _ = std::fs::remove_file(nm.join(REBUILD_FILE));
    } else {
        std::fs::write(nm.join(REBUILD_FILE), later.join(" ") + "\n")?;
    }
    // Same format as `sha256sum package-lock.json`, so a container can
    // check with `sha256sum -c node_modules/.lock-sha` whether this tree
    // matches the lockfile (and skip `npm ci`).
    let lock_bytes = std::fs::read(root.join("package-lock.json"))?;
    let sha: String = sha2::Sha256::digest(&lock_bytes).iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(nm.join(LOCK_SHA_FILE), format!("{sha}  package-lock.json\n"))?;
    let _ = cleaner.join();
    refs.sort();
    refs.dedup();
    Ok(InstallReport {
        platforms: plats.iter().map(|p| p.name()).collect(),
        deferred: later,
        packages: want.iter().filter(|e| !e.link).count(),
        fetched,
        fetched_bytes: bytes.into_inner(),
        skipped_platform,
        rebuilt,
        refs,
    })
}

fn npm_cmd() -> &'static str {
    if cfg!(windows) {
        "npm.cmd"
    } else {
        "npm"
    }
}

/// Bins must be executable. A hard link shares the store's inode, so give
/// the project its own copy before changing the mode.
fn make_executable(p: &Path, mode: LinkMode) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let md = match std::fs::metadata(p) {
            Ok(m) => m,
            Err(_) => return Ok(()), // dangling bin entry; npm ignores these too
        };
        if md.permissions().mode() & 0o111 != 0 {
            return Ok(());
        }
        if mode == LinkMode::Hardlink {
            let data = std::fs::read(p)?;
            std::fs::remove_file(p)?;
            std::fs::write(p, data)?;
        }
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755))?;
    }
    let _ = (p, mode);
    Ok(())
}

/// `to` relative to directory `from` (both absolute or both relative to the same root).
fn relative(to: &Path, from: &Path) -> String {
    let t: Vec<Component> = to.components().collect();
    let f: Vec<Component> = from.components().collect();
    let common = t.iter().zip(f.iter()).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..f.len() {
        out.push("..");
    }
    for c in &t[common..] {
        out.push(c.as_os_str());
    }
    out.to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_rules() {
        assert!(allowed(&[], "darwin"));
        assert!(allowed(&["darwin".into()], "darwin"));
        assert!(!allowed(&["linux".into()], "darwin"));
        assert!(!allowed(&["!darwin".into()], "darwin"));
        assert!(allowed(&["!win32".into()], "darwin"));
    }
    #[test]
    fn relative_paths() {
        assert_eq!(relative(Path::new("/r/packages/a"), Path::new("/r/node_modules")), "../packages/a");
        assert_eq!(relative(Path::new("/r/packages/a"), Path::new("/r/node_modules/@s")), "../../packages/a");
    }
    #[test]
    fn sri() {
        let d = b"hello";
        let b64 = base64::engine::general_purpose::STANDARD;
        let s = format!("sha512-{}", b64.encode(sha2::Sha512::digest(d)));
        assert!(verify(d, &s).is_ok());
        assert!(verify(b"x", &s).is_err());
    }
}
