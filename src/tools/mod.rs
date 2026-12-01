//! Toolchains: lode brings the tool a project needs (bun, node, uv, pnpm,
//! yarn, php, composer, go, java, dotnet, rustup) in the version the project
//! pins, the way it brings packages.
//!
//! Every place in lode that runs an external tool asks `get` for it. The
//! resolver reads the project's pin (`pins`), uses an installed system tool
//! when it matches, else a version already in the store, else downloads one
//! from its official release channel (`sources`), verifies it and keeps it
//! under `$LODE_HOME/tools/<name>/<version>-<platform>/`, shared by all
//! projects. The ledger records which project used which tool version and
//! when, so `lode gc` can drop versions nobody needs and `lode status` /
//! `lode tools` can show them.
//!
//! `LODE_TOOLS=auto` (default) | `lode` (always lode's own) | `system` (never
//! download). `LODE_<TOOL>_VERSION` (e.g. `LODE_NODE_VERSION=22`) overrides
//! the project's pin.

pub mod pins;
pub mod sources;

use crate::db::Db;
use crate::home::{dirs_home, now, Home};
use anyhow::{anyhow, bail, Context, Result};
use pins::{parse_version, Pin, Req};
use sha2::Digest as _;
use sources::{Artifact, Digest, Kind};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// lode's default per tool when the project pins nothing ("latest stable known to lode").
pub const DEFAULTS: &[(&str, &str)] = &[
    ("node", "26.13.1"),
    ("bun", "1.4.5"),
    ("pnpm", "10.34.9"),
    ("yarn", "4.19.0"),
    ("yarn-classic", "1.22.22"),
    ("uv", "0.13.10"),
    ("php", "8.5.8"),
    ("composer", "2.11.3"),
    ("go", "1.27.4"),
    ("java", "25"),
    ("rust", "stable"),
    ("zig", "0.17.1"),
];

pub fn default_version(tool: &str) -> Option<&'static str> {
    DEFAULTS.iter().find(|(t, _)| *t == tool).map(|x| x.1)
}

/// Tools lode knows, with where to get them by hand.
pub const KNOWN: &[(&str, &str)] = &[
    ("node", "https://nodejs.org"),
    ("bun", "https://bun.sh"),
    ("pnpm", "https://pnpm.io/installation"),
    ("yarn", "https://yarnpkg.com/getting-started/install"),
    ("uv", "https://docs.astral.sh/uv/getting-started/installation/"),
    ("php", "https://www.php.net/downloads"),
    ("composer", "https://getcomposer.org/download/"),
    ("go", "https://go.dev/dl"),
    ("java", "https://adoptium.net"),
    ("dotnet", "https://dot.net"),
    ("cargo", "https://rustup.rs"),
    ("zig", "https://ziglang.org/download/"),
    ("pod", "`brew install cocoapods` or `gem install cocoapods`"),
];

fn hint(tool: &str) -> &'static str {
    KNOWN.iter().find(|(t, _)| *t == tool).map(|x| x.1).unwrap_or("")
}

// ---------------------------------------------------------------------------
// Platform

/// The machine tools are fetched for: `macos-aarch64`, `linux-x86_64-musl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    /// `gnu`, `musl`, or `none` (macOS).
    pub libc: String,
}

impl Platform {
    pub fn host() -> Platform {
        let os = if cfg!(target_os = "macos") { "macos" } else { std::env::consts::OS };
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut arch = std::env::consts::ARCH.to_string();
        // An x86_64 lode under Rosetta: fetch native arm64 tools.
        #[cfg(target_os = "macos")]
        if arch == "x86_64" && sysctl_int("sysctl.proc_translated") == Some(1) {
            arch = "aarch64".into();
        }
        let libc = if os == "linux" {
            if crate::npm::this_libc() == "musl" {
                "musl"
            } else {
                "gnu"
            }
        } else {
            "none"
        };
        Platform { os: os.into(), arch, libc: libc.into() }
    }
    pub fn name(&self) -> String {
        if self.os == "linux" {
            format!("{}-{}-{}", self.os, self.arch, self.libc)
        } else {
            format!("{}-{}", self.os, self.arch)
        }
    }
}

#[cfg(target_os = "macos")]
fn sysctl_int(name: &str) -> Option<i32> {
    let c = std::ffi::CString::new(name).ok()?;
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    let r = unsafe { libc::sysctlbyname(c.as_ptr(), &mut v as *mut i32 as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    (r == 0).then_some(v)
}

// ---------------------------------------------------------------------------
// A resolved tool

#[derive(Clone, Debug)]
pub struct Tool {
    pub name: String,
    pub version: String,
    pub exe: PathBuf,
    /// Arguments before the caller's (`node .yarn/releases/yarn-4.cjs`).
    pub pre_args: Vec<OsString>,
    /// Directories to put first on PATH (the tool's own and those of tools it needs).
    pub path: Vec<PathBuf>,
    pub env: Vec<(String, OsString)>,
    /// `system`, `lode` or `project`.
    pub origin: &'static str,
    /// Why this one: the pin it satisfies.
    pub why: String,
}

impl Tool {
    pub fn command(&self) -> Command {
        let mut c = Command::new(&self.exe);
        c.args(&self.pre_args);
        self.apply(&mut c);
        c
    }
    /// Another executable from the same directory (`npm` next to `node`).
    pub fn sibling(&self, name: &str) -> Command {
        let p = self.exe.with_file_name(name);
        let mut c = Command::new(if p.exists() { p } else { PathBuf::from(name) });
        self.apply(&mut c);
        c
    }
    /// PATH and environment for running this tool (and what it spawns).
    pub fn apply(&self, c: &mut Command) {
        let cur = c
            .get_envs()
            .find(|(k, _)| *k == "PATH")
            .and_then(|(_, v)| v.map(|v| v.to_os_string()))
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let mut dirs: Vec<PathBuf> = self.path.clone();
        for d in std::env::split_paths(&cur) {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        if let Ok(p) = std::env::join_paths(dirs) {
            c.env("PATH", p);
        }
        for (k, v) in &self.env {
            c.env(k, v);
        }
    }
    fn with_needs(mut self, other: &Tool) -> Tool {
        for d in &other.path {
            if !self.path.contains(d) {
                self.path.push(d.clone());
            }
        }
        self.env.extend(other.env.iter().cloned());
        self
    }
}

// ---------------------------------------------------------------------------
// Looking at the system

fn mode() -> String {
    std::env::var("LODE_TOOLS").unwrap_or_else(|_| "auto".into())
}

/// An executable on PATH or in the usual per-user install locations.
pub fn which(name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            let c = d.join(name);
            if c.is_file() && is_exec(&c) {
                return Some(c);
            }
        }
    }
    let h = dirs_home();
    let extra = [h.join(".bun/bin"), h.join(".cargo/bin"), h.join(".dotnet"), h.join("go/bin"), PathBuf::from("/usr/local/share/dotnet"), PathBuf::from("/usr/local/go/bin")];
    extra.into_iter().map(|d| d.join(name)).find(|c| c.is_file() && is_exec(c))
}

fn is_exec(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.exists()
    }
}

/// First `1.2.3`-like word of a `--version` output.
pub fn version_in(out: &str) -> Option<String> {
    for w in out.split(|c: char| c.is_whitespace() || c == '"' || c == ',' || c == '(') {
        let w = w.trim_start_matches("go").trim_start_matches('v');
        let core: String = w.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        if core.contains('.') && core.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            return Some(core.trim_end_matches('.').to_string());
        }
    }
    None
}

fn exe_name(tool: &str) -> &str {
    tool
}

/// The system's own tool and its version.
fn system(tool: &str) -> Option<(PathBuf, String)> {
    let exe = if tool == "java" {
        std::env::var_os("JAVA_HOME").map(|h| PathBuf::from(h).join("bin/java")).filter(|p| p.is_file()).or_else(|| which("java"))?
    } else {
        which(exe_name(tool))?
    };
    let arg = match tool {
        "java" => "-version",
        "zig" => "version",
        _ => "--version",
    };
    let out = Command::new(&exe).arg(arg).stdin(std::process::Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None; // e.g. macOS' /usr/bin/java stub without a JDK
    }
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let v = version_in(&text)?;
    Some((exe, v))
}

// ---------------------------------------------------------------------------
// The store's tools area

pub fn tools_root(home: &Home) -> PathBuf {
    home.root.join("tools")
}

fn tool_dir(home: &Home, tool: &str, version: &str, p: &Platform) -> PathBuf {
    tools_root(home).join(tool).join(format!("{version}-{}", p.name()))
}

const MARKER: &str = ".lode-tool.json";

/// Versions of `tool` in the store for this platform.
fn installed(home: &Home, tool: &str, p: &Platform) -> Vec<String> {
    let suffix = format!("-{}", p.name());
    let Ok(rd) = std::fs::read_dir(tools_root(home).join(tool)) else { return vec![] };
    rd.flatten()
        .filter(|e| e.path().join(MARKER).exists())
        .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(&suffix).map(String::from))
        .collect()
}

fn pin_for(root: &Path, tool: &str) -> Pin {
    let key = format!("LODE_{}_VERSION", tool.to_ascii_uppercase());
    if let Ok(v) = std::env::var(&key) {
        if let Some(r) = pins::parse_loose(&v, tool, pins::NODE_DEFAULT_MAJOR) {
            return Pin { req: r, source: format!("{key}={v}"), hash: None };
        }
    }
    let mut p = pins::pin(root, tool);
    if p.req.is_any() {
        // Lockfile formats tell which major wrote them.
        if tool == "pnpm" {
            if let Some(v) = pnpm_lock_major(root) {
                p = Pin { req: Req::Range(vec![semver::VersionReq::parse(&format!("^{v}")).unwrap()]), source: "pnpm-lock.yaml lockfileVersion".into(), hash: None };
            }
        }
    }
    p
}

fn pnpm_lock_major(root: &Path) -> Option<u64> {
    let s = std::fs::read_to_string(root.join("pnpm-lock.yaml")).ok()?;
    let l = s.lines().find_map(|l| l.strip_prefix("lockfileVersion:"))?;
    let v: f64 = l.trim().trim_matches(|c| c == '\'' || c == '"').parse().ok()?;
    Some(match v {
        v if v < 5.4 => 6,
        v if v < 6.0 => 7,
        v if v < 9.0 => 8,
        _ => 10,
    })
}

fn is_berry(root: &Path) -> bool {
    root.join(".yarnrc.yml").exists()
        || std::fs::read_to_string(root.join("yarn.lock")).map(|s| s.contains("__metadata:")).unwrap_or(false)
}

/// Pick the version to use from the store, or the one to download.
fn choose(home: &Home, tool: &str, pin: &Pin, p: &Platform, default: &str, can_fetch: bool) -> Result<(String, bool)> {
    let have = installed(home, tool, p);
    let has = |v: &str| have.iter().any(|h| Req::Exact(h.clone()).matches(v));
    match &pin.req {
        Req::Exact(v) => Ok((have.iter().find(|h| pin.req.matches(h)).cloned().unwrap_or_else(|| v.clone()), has(v))),
        Req::Any => {
            if has(default) {
                return Ok((default.into(), true));
            }
            if let Some(v) = sources::pick(&have, &Req::Any) {
                return Ok((v, true));
            }
            Ok((default.into(), false))
        }
        Req::Channel(c) => Ok((c.clone(), has(c))),
        Req::Range(_) => {
            if pin.req.matches(default) && has(default) {
                return Ok((default.into(), true));
            }
            if let Some(v) = sources::pick(&have, &pin.req) {
                return Ok((v, true));
            }
            if pin.req.matches(default) {
                return Ok((default.into(), false));
            }
            if !can_fetch {
                bail!("no {tool} matching {} in the store", pin.req.describe());
            }
            let all = sources::versions(tool, p)?;
            let v = sources::pick(&all, &pin.req)
                .ok_or_else(|| anyhow!("no {tool} release matches {} ({})", pin.req.describe(), pin.source))?;
            Ok((v, false))
        }
    }
}

/// Resolve a tool for the project in `root`, downloading it if needed.
pub fn get(home: &Home, root: &Path, tool: &str) -> Result<Tool> {
    resolve(home, root, tool, None, true)
}

/// Like `get`, but never downloads and records no use (None if not available).
pub fn find(home: &Home, root: &Path, tool: &str) -> Option<Tool> {
    QUIET_LEDGER.store(true, std::sync::atomic::Ordering::Relaxed);
    let t = resolve(home, root, tool, None, false).ok();
    QUIET_LEDGER.store(false, std::sync::atomic::Ordering::Relaxed);
    t
}

/// Set while `find` looks for a tool for lode's own housekeeping.
static QUIET_LEDGER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn resolve(home: &Home, root: &Path, tool: &str, pin: Option<Pin>, can_fetch: bool) -> Result<Tool> {
    let pin = pin.unwrap_or_else(|| pin_for(root, if tool == "cargo" { "rust" } else { tool }));
    let t = match tool {
        "cargo" => rust(home, root, &pin, can_fetch)?,
        "pod" => {
            let (exe, v) = system("pod").ok_or_else(|| {
                anyhow!("`pod` not found. CocoaPods is a Ruby gem and lode does not provision Ruby; install it with {}", hint("pod"))
            })?;
            Tool { name: "pod".into(), version: v, exe, pre_args: vec![], path: vec![], env: vec![], origin: "system", why: "system".into() }
        }
        "yarn" => {
            // A project-local release (`yarnPath` in .yarnrc.yml) needs only node.
            if let Some(rel) = yarn_path(root) {
                let node = resolve(home, root, "node", None, can_fetch)?;
                let mut t = Tool { name: "yarn".into(), version: "project".into(), pre_args: vec![rel.clone().into()], origin: "project", why: format!(".yarnrc.yml yarnPath {}", rel.display()), ..node.clone() };
                t.exe = node.exe.clone();
                return Ok(t);
            }
            let mut pin = pin;
            let default = if is_berry(root) { default_version("yarn").unwrap() } else { default_version("yarn-classic").unwrap() };
            if pin.req.is_any() && !is_berry(root) {
                pin = Pin { req: Req::Range(vec![semver::VersionReq::parse("^1").unwrap()]), source: "a Yarn 1 project (no .yarnrc.yml)".into(), hash: None };
            }
            let t = generic(home, root, "yarn", &pin, default, can_fetch)?;
            let node = resolve(home, root, "node", None, can_fetch)?;
            t.with_needs(&node)
        }
        "pnpm" => {
            let t = generic(home, root, "pnpm", &pin, default_version("pnpm").unwrap(), can_fetch)?;
            let node = resolve(home, root, "node", None, can_fetch)?;
            t.with_needs(&node)
        }
        "composer" => {
            let t = generic(home, root, "composer", &pin, default_version("composer").unwrap(), can_fetch)?;
            let php = resolve(home, root, "php", None, can_fetch)?;
            t.with_needs(&php)
        }
        "node" | "bun" | "uv" | "php" | "go" | "java" | "dotnet" | "zig" => {
            let def = default_version(tool).unwrap_or("");
            generic(home, root, tool, &pin, def, can_fetch)?
        }
        other => bail!("lode does not know the tool `{other}`"),
    };
    let mut t = t;
    if tool == "uv" {
        t.env.extend(uv_env(home, root));
    }
    Ok(t)
}

fn yarn_path(root: &Path) -> Option<PathBuf> {
    let s = std::fs::read_to_string(root.join(".yarnrc.yml")).ok()?;
    let v: serde_yaml::Value = serde_yaml::from_str(&s).ok()?;
    let p = root.join(v.get("yarnPath")?.as_str()?);
    p.is_file().then_some(p)
}

/// uv's settings under lode: one shared cache and Python install directory.
pub fn uv_env(home: &Home, root: &Path) -> Vec<(String, OsString)> {
    let mut v: Vec<(String, OsString)> = vec![("UV_CACHE_DIR".into(), home.uv_cache().into())];
    if std::env::var_os("UV_LINK_MODE").is_none() {
        v.push(("UV_LINK_MODE".into(), (if cfg!(target_os = "macos") { "clone" } else { "hardlink" }).into()));
    }
    if std::env::var_os("UV_PYTHON_INSTALL_DIR").is_none() {
        v.push(("UV_PYTHON_INSTALL_DIR".into(), tools_root(home).join("python").into()));
    }
    if std::env::var_os("UV_PYTHON").is_none() {
        if let Some(py) = pins::python_for_uv(root) {
            v.push(("UV_PYTHON".into(), py.into()));
        } else if !crate::other::venv_dir(root).exists() {
            // A new venv without a pin: the lowest Python the project allows,
            // not the newest uv knows (wheels in uv.lock may not exist for it yet).
            if let Some(py) = pins::python_floor(root) {
                v.push(("UV_PYTHON".into(), py.into()));
            }
        }
    }
    v
}

fn generic(home: &Home, root: &Path, tool: &str, pin: &Pin, default: &str, can_fetch: bool) -> Result<Tool> {
    let m = mode();
    let mut sys_note = String::new();
    if m != "lode" {
        if let Some((exe, v)) = system(tool) {
            let ok = match &pin.req {
                Req::Any => true,
                r => r.matches(&v),
            };
            if ok {
                let why = if pin.req.is_any() { "not pinned".to_string() } else { format!("matches {}", pin.source) };
                let mut t = Tool { name: tool.into(), version: v.clone(), path: exe.parent().map(|d| vec![d.to_path_buf()]).unwrap_or_default(), exe, pre_args: vec![], env: vec![], origin: "system", why };
                if tool == "java" {
                    if let Some(h) = t.exe.parent().and_then(|b| b.parent()) {
                        t.env.push(("JAVA_HOME".into(), h.into()));
                    }
                }
                record_use(home, root, tool, &v, "system", None);
                return Ok(t);
            }
            sys_note = format!(" (the installed {tool} {v} does not match)");
        }
        if m == "system" {
            bail!(
                "`{tool}` {} not found{sys_note}; install it ({}) or unset LODE_TOOLS=system so lode can provision it",
                if pin.req.is_any() { String::new() } else { format!("{} ({})", pin.req.describe(), pin.source) },
                hint(tool)
            );
        }
    }
    let p = Platform::host();
    let (version, have) = match tool {
        // Both resolve versions through their own APIs.
        "java" | "dotnet" => {
            let have = installed(home, tool, &p);
            match sources::pick(&have, &pin.req).filter(|_| !matches!(pin.req, Req::Any) || !have.is_empty()) {
                Some(v) => (v, true),
                None => {
                    if !can_fetch {
                        bail!("no {tool} for {} in the store", pin.req.describe());
                    }
                    let a = if tool == "java" { sources::java(java_major_for(&pin.req), &p)? } else { sources::dotnet(&pin.req, &p)? };
                    let dir = provision(home, tool, &a, &p, pin)?;
                    return Ok(finish(home, root, tool, &a.version, &dir, &p, pin));
                }
            }
        }
        _ => choose(home, tool, pin, &p, default, can_fetch)?,
    };
    let dir = tool_dir(home, tool, &version, &p);
    if !have {
        if !can_fetch {
            bail!("{tool} {version} is not in the store");
        }
        let a = sources::artifact(tool, &version, &p).with_context(|| format!("finding {tool} {version} for {}{sys_note}", p.name()))?;
        provision(home, tool, &a, &p, pin)?;
    }
    Ok(finish(home, root, tool, &version, &dir, &p, pin))
}

fn java_major_for(req: &Req) -> u64 {
    let def: u64 = default_version("java").unwrap().parse().unwrap();
    match req {
        Req::Any => def,
        Req::Exact(v) => pins::java_major(v).unwrap_or(def),
        r => {
            if r.matches(&format!("{def}.0.1")) {
                return def;
            }
            (8..=40).rev().find(|m| r.matches(&format!("{m}.0.1"))).unwrap_or(def)
        }
    }
}

/// The Tool for a provisioned directory.
fn finish(home: &Home, root: &Path, tool: &str, version: &str, dir: &Path, p: &Platform, pin: &Pin) -> Tool {
    let (exe, path, env) = layout(tool, dir);
    let why = if pin.req.is_any() { "not pinned: lode's default".to_string() } else { format!("{}", pin.source) };
    record_use(home, root, tool, version, &p.name(), Some(dir));
    Tool { name: tool.into(), version: version.into(), exe, pre_args: vec![], path, env, origin: "lode", why }
}

/// Executable, PATH dirs and environment of a provisioned tool.
fn layout(tool: &str, dir: &Path) -> (PathBuf, Vec<PathBuf>, Vec<(String, OsString)>) {
    match tool {
        "node" | "bun" | "go" => {
            let bin = dir.join("bin");
            let mut env = vec![];
            if tool == "go" {
                env.push(("GOROOT".to_string(), dir.as_os_str().to_os_string()));
            }
            (bin.join(tool), vec![bin], env)
        }
        "uv" | "php" | "zig" => (dir.join(tool), vec![dir.to_path_buf()], vec![]),
        "dotnet" => {
            let mut env: Vec<(String, OsString)> = vec![("DOTNET_ROOT".into(), dir.into()), ("DOTNET_MULTILEVEL_LOOKUP".into(), "0".into())];
            // Slim container images have no ICU, without which .NET aborts at start.
            if cfg!(target_os = "linux") && std::env::var_os("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT").is_none() && !has_icu() {
                env.push(("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT".into(), "1".into()));
            }
            (dir.join("dotnet"), vec![dir.to_path_buf()], env)
        }
        "java" => {
            let home = if dir.join("Contents/Home").is_dir() { dir.join("Contents/Home") } else { dir.to_path_buf() };
            (home.join("bin/java"), vec![home.join("bin")], vec![("JAVA_HOME".into(), home.into())])
        }
        // JS tools and composer: shims in .lode-bin.
        _ => {
            let bin = dir.join(".lode-bin");
            (bin.join(tool), vec![bin], vec![])
        }
    }
}

/// libicu somewhere the dynamic loader looks.
fn has_icu() -> bool {
    let mut dirs = vec![PathBuf::from("/usr/lib"), PathBuf::from("/lib"), PathBuf::from("/usr/lib64"), PathBuf::from("/usr/local/lib")];
    for d in ["/usr/lib", "/lib"] {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_name().to_string_lossy().ends_with("-linux-gnu") {
                dirs.push(e.path());
            }
        }
    }
    dirs.iter().any(|d| std::fs::read_dir(d).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("libicuuc.so")))
}

// ---------------------------------------------------------------------------
// Download, verify, unpack

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn human(b: u64) -> String {
    let f = b as f64;
    if f >= 1e9 {
        format!("{:.1} GB", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1} MB", f / 1e6)
    } else {
        format!("{:.0} kB", f / 1e3)
    }
}

struct Hashes {
    sha256: String,
    sha512: Vec<u8>,
    sha1: String,
    sha224: String,
}

fn download(url: &str, to: &Path) -> Result<(u64, Hashes)> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(800 << attempt));
        }
        let r = match sources::agent().get(url).set("user-agent", concat!("lode/", env!("CARGO_PKG_VERSION"))).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => bail!("HTTP {code} for {url}"),
            Err(e) => {
                last = e.to_string();
                continue;
            }
        };
        let mut rd = r.into_reader();
        let mut f = std::fs::File::create(to)?;
        let (mut s256, mut s512, mut s1, mut s224) = (sha2::Sha256::new(), sha2::Sha512::new(), <sha1::Sha1 as sha1::Digest>::new(), sha2::Sha224::new());
        let mut buf = vec![0u8; 1 << 16];
        let mut n = 0u64;
        let ok = loop {
            match rd.read(&mut buf) {
                Ok(0) => break true,
                Ok(k) => {
                    f.write_all(&buf[..k])?;
                    s256.update(&buf[..k]);
                    s512.update(&buf[..k]);
                    sha1::Digest::update(&mut s1, &buf[..k]);
                    s224.update(&buf[..k]);
                    n += k as u64;
                }
                Err(e) => {
                    last = e.to_string();
                    break false;
                }
            }
        };
        if ok {
            f.sync_all().ok();
            return Ok((
                n,
                Hashes {
                    sha256: hex(&s256.finalize()),
                    sha512: s512.finalize().to_vec(),
                    sha1: hex(&sha1::Digest::finalize(s1)),
                    sha224: hex(&s224.finalize()),
                },
            ));
        }
    }
    bail!("download failed for {url}: {last}")
}

fn check(d: &Digest, h: &Hashes) -> Result<String> {
    use base64::Engine;
    match d {
        Digest::Sha256(x) => {
            if !x.eq_ignore_ascii_case(&h.sha256) {
                bail!("sha256 mismatch: expected {x}, got {}", h.sha256);
            }
            Ok("sha256 verified".into())
        }
        Digest::Sha512(x) => {
            if !x.eq_ignore_ascii_case(&hex(&h.sha512)) {
                bail!("sha512 mismatch");
            }
            Ok("sha512 verified".into())
        }
        Digest::Sri(s) => {
            let (alg, b64) = s.split_once('-').ok_or_else(|| anyhow!("bad integrity {s}"))?;
            let want = base64::engine::general_purpose::STANDARD.decode(b64)?;
            let ok = match alg {
                "sha512" => want == h.sha512,
                "sha256" => hex(&want) == h.sha256,
                "sha1" => hex(&want) == h.sha1,
                _ => bail!("unsupported integrity {alg}"),
            };
            if !ok {
                bail!("integrity mismatch ({alg})");
            }
            Ok(format!("{alg} integrity verified"))
        }
        Digest::Unverified(why) => {
            if std::env::var("LODE_TOOLS_STRICT").as_deref() == Ok("1") {
                bail!("refusing an unverified download ({why}); unset LODE_TOOLS_STRICT to allow it");
            }
            Ok(format!("not verified: {why}"))
        }
    }
}

/// packageManager `+sha512.<hex>` (corepack): over the downloaded archive or the tool's entry file.
fn check_pin_hash(pin: &Pin, h: &Hashes, entry: Option<&Path>) -> Result<()> {
    let Some((alg, want)) = &pin.hash else { return Ok(()) };
    let of = |data: &[u8]| -> String {
        match alg.as_str() {
            "sha1" => hex(&<sha1::Sha1 as sha1::Digest>::digest(data)),
            "sha224" => hex(&sha2::Sha224::digest(data)),
            "sha256" => hex(&sha2::Sha256::digest(data)),
            _ => hex(&sha2::Sha512::digest(data)),
        }
    };
    let archive = match alg.as_str() {
        "sha1" => h.sha1.clone(),
        "sha224" => h.sha224.clone(),
        "sha256" => h.sha256.clone(),
        _ => hex(&h.sha512),
    };
    if archive.eq_ignore_ascii_case(want) {
        return Ok(());
    }
    if let Some(e) = entry.and_then(|e| std::fs::read(e).ok()) {
        if of(&e).eq_ignore_ascii_case(want) {
            return Ok(());
        }
    }
    bail!("the download does not match the {alg} hash in {}", pin.source)
}

fn safe_join(base: &Path, rel: &Path, strip: usize) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = base.to_path_buf();
    let mut n = 0;
    for c in rel.components() {
        match c {
            Component::Normal(x) => {
                if n >= strip {
                    out.push(x);
                }
                n += 1;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    (n > strip).then_some(out)
}

fn untar_gz(file: &Path, dst: &Path, strip: usize) -> Result<()> {
    let f = std::fs::File::open(file)?;
    untar(flate2::read::GzDecoder::new(std::io::BufReader::new(f)), dst, strip)
}

fn untar_xz(file: &Path, dst: &Path, strip: usize) -> Result<()> {
    let f = std::fs::File::open(file)?;
    untar(xz2::read::XzDecoder::new(std::io::BufReader::new(f)), dst, strip)
}

fn untar<R: std::io::Read>(r: R, dst: &Path, strip: usize) -> Result<()> {
    let mut ar = tar::Archive::new(r);
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    for e in ar.entries()? {
        let mut e = e?;
        let path = e.path()?.into_owned();
        let Some(out) = safe_join(dst, &path, strip) else { continue };
        let ty = e.header().entry_type();
        if ty.is_hard_link() {
            if let Some(t) = e.link_name()?.and_then(|t| safe_join(dst, &t, strip)) {
                links.push((t, out));
            }
            continue;
        }
        if ty.is_pax_global_extensions() || ty.is_pax_local_extensions() || ty.is_gnu_longname() || ty.is_gnu_longlink() {
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        e.set_preserve_mtime(true);
        e.unpack(&out).with_context(|| format!("unpacking {}", path.display()))?;
    }
    for (target, link) in links {
        if std::fs::hard_link(&target, &link).is_err() {
            std::fs::copy(&target, &link)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn chmod_x(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let m = p.metadata()?.permissions().mode();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m | 0o755))?;
    Ok(())
}
#[cfg(not(unix))]
fn chmod_x(_p: &Path) -> Result<()> {
    Ok(())
}

/// A `#!/bin/sh` launcher for a script inside the tool dir, found relative to the shim.
fn write_shim(bin: &Path, name: &str, rel_target: &str, runner: &str) -> Result<()> {
    std::fs::create_dir_all(bin)?;
    let p = bin.join(name);
    let target = format!("\"${{0%/*}}/../{rel_target}\"");
    let body = match runner {
        "" => format!("#!/bin/sh\nexec {target} \"$@\"\n"),
        r => format!("#!/bin/sh\nexec {r} {target} \"$@\"\n"),
    };
    std::fs::write(&p, body)?;
    chmod_x(&p)
}

/// Make shims for an npm-distributed tool from its package.json `bin`.
fn js_shims(dir: &Path) -> Result<()> {
    let pkg: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("package.json"))?)?;
    let bins: Vec<(String, String)> = match pkg.get("bin") {
        Some(serde_json::Value::String(s)) => vec![(pkg.get("name").and_then(|n| n.as_str()).unwrap_or("x").rsplit('/').next().unwrap().to_string(), s.clone())],
        Some(serde_json::Value::Object(m)) => m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string()))).collect(),
        _ => vec![],
    };
    for (name, target) in bins {
        let target = target.trim_start_matches("./").to_string();
        let file = dir.join(&target);
        let head = std::fs::read(&file).map(|b| b.into_iter().take(200).collect::<Vec<u8>>()).unwrap_or_default();
        let first = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
        let runner = if first.starts_with("#!") {
            if first.contains("node") {
                "node"
            } else {
                chmod_x(&file)?;
                ""
            }
        } else if target.ends_with(".js") || target.ends_with(".cjs") || target.ends_with(".mjs") {
            "node"
        } else if head.starts_with(b"\x7fELF") || head.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
            chmod_x(&file)?;
            ""
        } else {
            "sh"
        };
        write_shim(&dir.join(".lode-bin"), &name, &target, runner)?;
    }
    Ok(())
}

/// Download, verify and unpack into the store; returns the tool's directory.
fn provision(home: &Home, tool: &str, a: &Artifact, p: &Platform, pin: &Pin) -> Result<PathBuf> {
    let dir = tool_dir(home, tool, &a.version, p);
    if dir.join(MARKER).exists() {
        return Ok(dir);
    }
    std::fs::create_dir_all(dir.parent().unwrap())?;
    let host = a.url.split('/').nth(2).unwrap_or("");
    eprintln!("lode: fetching {tool} {} for {} from {host}", a.version, p.name());
    let tmp = tools_root(home).join(format!(".tmp-{tool}-{}", crate::store::unique()));
    std::fs::create_dir_all(&tmp)?;
    let res = (|| -> Result<(u64, String)> {
        let file = home.tmp().join(format!("tool-{}", crate::store::unique()));
        let (n, h) = download(&a.url, &file)?;
        let verified = check(&a.digest, &h).with_context(|| format!("verifying {}", a.url));
        let verified = match verified {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&file);
                return Err(e);
            }
        };
        match a.kind {
            Kind::TarGz(strip) => untar_gz(&file, &tmp, strip).with_context(|| format!("unpacking {}", a.url))?,
            Kind::TarXz(strip) => untar_xz(&file, &tmp, strip).with_context(|| format!("unpacking {}", a.url))?,
            Kind::File(name) => {
                std::fs::copy(&file, tmp.join(name))?;
                chmod_x(&tmp.join(name))?;
            }
        }
        let _ = std::fs::remove_file(&file);
        // Per-tool touches.
        let entry: Option<PathBuf> = match tool {
            "bun" => {
                let b = tmp.join("bin/bun");
                chmod_x(&b)?;
                let _ = crate::store::symlink("bun", &tmp.join("bin/bunx"));
                None
            }
            "pnpm" | "yarn" => {
                js_shims_named(&tmp, tool)?;
                Some(tmp.join(if tool == "yarn" { "bin/yarn.js" } else { "bin/pnpm.cjs" }))
            }
            "composer" => {
                write_shim(&tmp.join(".lode-bin"), "composer", "composer.phar", "php")?;
                None
            }
            "php" => {
                chmod_x(&tmp.join("php"))?;
                None
            }
            _ => None,
        };
        check_pin_hash(pin, &h, entry.as_deref())?;
        let (exe, _, _) = layout(tool, &tmp);
        if !exe.exists() {
            bail!("{} not found in the download", exe.strip_prefix(&tmp).unwrap_or(&exe).display());
        }
        let marker = serde_json::json!({
            "name": tool, "version": a.version, "platform": p.name(), "url": a.url,
            "sha256": h.sha256, "verified": verified, "installed_at": now(),
        });
        std::fs::write(tmp.join(MARKER), serde_json::to_vec_pretty(&marker)?)?;
        Ok((n, verified))
    })();
    let (n, verified) = match res {
        Ok(x) => x,
        Err(e) => {
            let _ = crate::eco::rm_rf_writable(&tmp);
            return Err(e.context(format!("provisioning {tool} {} (or install it yourself: {})", a.version, hint(tool))));
        }
    };
    if std::fs::rename(&tmp, &dir).is_err() {
        // Another process got there first.
        let _ = crate::eco::rm_rf_writable(&tmp);
        if !dir.join(MARKER).exists() {
            bail!("could not move {tool} into {}", dir.display());
        }
    }
    eprintln!("lode: {tool} {} ready ({} downloaded, {verified})", a.version, human(n));
    Ok(dir)
}

fn js_shims_named(dir: &Path, tool: &str) -> Result<()> {
    js_shims(dir)?;
    if !dir.join(".lode-bin").join(tool).exists() {
        bail!("{tool} package has no `{tool}` bin");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rust: rustup does the toolchain management, lode only brings rustup.

fn rust(home: &Home, root: &Path, pin: &Pin, can_fetch: bool) -> Result<Tool> {
    let m = mode();
    if m != "lode" {
        // rustup on the system honours rust-toolchain files by itself.
        if let Some(r) = which("rustup") {
            let cargo = r.with_file_name("cargo");
            if cargo.exists() {
                let v = pin.req.describe();
                record_use(home, root, "rust", if pin.req.is_any() { "rustup" } else { &v }, "system", None);
                return Ok(Tool { name: "cargo".into(), version: "rustup".into(), path: vec![r.parent().unwrap().to_path_buf()], exe: cargo, pre_args: vec![], env: vec![], origin: "system", why: "the system's rustup follows the project's toolchain file".into() });
            }
        }
        if let Some((exe, v)) = system("cargo") {
            if !matches!(pin.req, Req::Channel(_)) && pin.req.matches(&v) {
                record_use(home, root, "rust", &v, "system", None);
                return Ok(Tool { name: "cargo".into(), version: v, path: vec![exe.parent().unwrap().to_path_buf()], exe, pre_args: vec![], env: vec![], origin: "system", why: if pin.req.is_any() { "not pinned".into() } else { format!("matches {}", pin.source) } });
            }
        }
        if m == "system" {
            bail!("`cargo` {} not found; install Rust ({}) or unset LODE_TOOLS=system", pin.req.describe(), hint("cargo"));
        }
    }
    let p = Platform::host();
    let dir = tools_root(home).join("rustup").join(p.name());
    let (rhome, chome) = (dir.join("home"), dir.join("cargo"));
    let cargo = chome.join("bin/cargo");
    // rustup's proxies find their install through CARGO_HOME, so cargo's
    // registry cache lives there too while lode's rustup is in use.
    let env: Vec<(String, OsString)> = vec![("RUSTUP_HOME".into(), rhome.clone().into()), ("CARGO_HOME".into(), chome.clone().into())];
    let channel = match &pin.req {
        Req::Exact(v) | Req::Channel(v) => v.clone(),
        _ => "stable".into(),
    };
    if !cargo.exists() {
        if !can_fetch {
            bail!("rustup is not in the store");
        }
        let a = sources::rustup_init(&p)?;
        eprintln!("lode: fetching rustup for {} from static.rust-lang.org", p.name());
        let file = home.tmp().join(format!("rustup-init-{}", crate::store::unique()));
        let (_, h) = download(&a.url, &file)?;
        check(&a.digest, &h)?;
        chmod_x(&file)?;
        let st = Command::new(&file)
            .args(["-y", "--no-modify-path", "--profile", "minimal", "--default-toolchain", &channel])
            .env("RUSTUP_HOME", &rhome)
            .env("CARGO_HOME", &chome)
            .status()
            .context("running rustup-init")?;
        let _ = std::fs::remove_file(&file);
        if !st.success() {
            bail!("rustup-init failed (or install Rust yourself: {})", hint("cargo"));
        }
        std::fs::write(dir.join(MARKER), serde_json::to_vec(&serde_json::json!({"name": "rustup", "installed_at": now(), "sha256": h.sha256}))?)?;
    } else if !matches!(pin.req, Req::Any | Req::Range(_)) && can_fetch {
        // Make sure the pinned toolchain is there (rustup would also do it on first use).
        let _ = Command::new(chome.join("bin/rustup"))
            .args(["toolchain", "install", &channel, "--profile", "minimal"])
            .env("RUSTUP_HOME", &rhome)
            .env("CARGO_HOME", &chome)
            .stdout(std::process::Stdio::null())
            .status();
    }
    record_use(home, root, "rust", &channel, &p.name(), Some(&dir));
    Ok(Tool { name: "cargo".into(), version: channel, exe: cargo, pre_args: vec![], path: vec![chome.join("bin")], env, origin: "lode", why: if pin.req.is_any() { "not pinned: stable".into() } else { pin.source.clone() } })
}

// ---------------------------------------------------------------------------
// Ledger

pub fn ensure_tables(db: &Db) -> Result<()> {
    db.c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tools(
            name TEXT NOT NULL, version TEXT NOT NULL, platform TEXT NOT NULL, dir TEXT NOT NULL,
            bytes INTEGER NOT NULL DEFAULT 0, installed_at INTEGER NOT NULL, last_used INTEGER NOT NULL,
            PRIMARY KEY(name, version, platform));
         CREATE TABLE IF NOT EXISTS tool_refs(
            path TEXT NOT NULL, name TEXT NOT NULL, version TEXT NOT NULL, platform TEXT NOT NULL,
            PRIMARY KEY(path, name, platform));",
    )?;
    Ok(())
}

fn record_use(home: &Home, root: &Path, tool: &str, version: &str, platform: &str, dir: Option<&Path>) {
    if QUIET_LEDGER.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let r = (|| -> Result<()> {
        let db = Db::open(&home.db())?;
        ensure_tables(&db)?;
        let t = now();
        if let Some(d) = dir {
            let bytes: i64 = db
                .c
                .query_row("SELECT bytes FROM tools WHERE name=?1 AND version=?2 AND platform=?3", rusqlite::params![tool, version, platform], |r| r.get(0))
                .unwrap_or(0);
            let bytes = if bytes > 0 { bytes } else { crate::dir_size(d) as i64 };
            db.c.execute(
                "INSERT INTO tools(name, version, platform, dir, bytes, installed_at, last_used) VALUES(?1,?2,?3,?4,?5,?6,?6)
                 ON CONFLICT(name, version, platform) DO UPDATE SET last_used=?6, dir=?4, bytes=?5",
                rusqlite::params![tool, version, platform, d.to_string_lossy(), bytes, t],
            )?;
        }
        db.c.execute(
            "INSERT INTO tool_refs(path, name, version, platform) VALUES(?1,?2,?3,?4)
             ON CONFLICT(path, name, platform) DO UPDATE SET version=?3",
            rusqlite::params![root.to_string_lossy(), tool, version, platform],
        )?;
        Ok(())
    })();
    if let Err(e) = r {
        if std::env::var_os("LODE_DEBUG").is_some() {
            eprintln!("lode: recording tool use: {e:#}");
        }
    }
}

/// After `uv sync`: the Python the venv uses, if uv installed it into lode's tools area.
pub fn record_python(home: &Home, root: &Path, venv: &Path) {
    let Ok(cfg) = std::fs::read_to_string(venv.join("pyvenv.cfg")) else { return };
    let get = |k: &str| cfg.lines().find_map(|l| l.split_once('=').filter(|(a, _)| a.trim() == k).map(|(_, b)| b.trim().to_string()));
    let (Some(h), Some(v)) = (get("home"), get("version_info").or_else(|| get("version"))) else { return };
    let pyroot = tools_root(home).join("python");
    let hp = PathBuf::from(&h);
    let Ok(rel) = hp.strip_prefix(&pyroot) else {
        record_use(home, root, "python", &v, "system", None);
        return;
    };
    let Some(first) = rel.components().next() else { return };
    // uv points venvs at a minor-version link (cpython-3.13-…): record the real install.
    let dir = pyroot.join(first.as_os_str());
    let dir = std::fs::canonicalize(&dir).ok().and_then(|d| d.file_name().map(|n| pyroot.join(n))).unwrap_or(dir);
    let first = dir.file_name().unwrap_or_default().to_os_string();
    // cpython-3.13.18-macos-aarch64-none -> 3.13.18
    let name = first.to_string_lossy().to_string();
    let v = name.split('-').nth(1).filter(|x| parse_version(x).is_some()).map(String::from).unwrap_or(v);
    record_use(home, root, "python", &v, &Platform::host().name(), Some(&dir));
}

pub struct Row {
    pub name: String,
    pub version: String,
    pub platform: String,
    pub dir: String,
    pub bytes: u64,
    pub last_used: i64,
    pub projects: Vec<String>,
}

pub fn rows(db: &Db) -> Result<Vec<Row>> {
    ensure_tables(db)?;
    let mut st = db.c.prepare("SELECT name, version, platform, dir, bytes, last_used FROM tools ORDER BY name, last_used DESC")?;
    let mut out: Vec<Row> = st
        .query_map([], |r| {
            Ok(Row { name: r.get(0)?, version: r.get(1)?, platform: r.get(2)?, dir: r.get(3)?, bytes: r.get::<_, i64>(4)? as u64, last_used: r.get(5)?, projects: vec![] })
        })?
        .collect::<std::result::Result<_, _>>()?;
    let mut refs = db.c.prepare("SELECT path FROM tool_refs WHERE name=?1 AND version=?2 AND platform=?3")?;
    for r in &mut out {
        r.projects = refs.query_map(rusqlite::params![r.name, r.version, r.platform], |x| x.get(0))?.collect::<std::result::Result<_, _>>()?;
    }
    Ok(out)
}

fn ago(t: i64) -> String {
    let d = (now() - t) / 86400;
    if d == 0 {
        "today".into()
    } else {
        format!("{d}d ago")
    }
}

pub fn list(db: &Db) -> Result<()> {
    let rows = rows(db)?;
    if rows.is_empty() {
        println!("no tools in the store yet; lode fetches them on `lode install` / `lode run` when a project needs one");
        return Ok(());
    }
    println!("{:<9} {:<16} {:<20} {:>9} {:>10}  projects", "tool", "version", "platform", "size", "last use");
    let mut total = 0;
    for r in &rows {
        total += r.bytes;
        let missing = if Path::new(&r.dir).exists() { "" } else { "  (missing)" };
        println!(
            "{:<9} {:<16} {:<20} {:>9} {:>10}  {}{missing}",
            r.name,
            r.version,
            r.platform,
            human(r.bytes),
            ago(r.last_used),
            if r.projects.len() <= 2 { r.projects.join(", ") } else { format!("{} projects", r.projects.len()) }
        );
    }
    let sys: i64 = db.c.query_row("SELECT count(DISTINCT path || name) FROM tool_refs WHERE platform='system'", [], |r| r.get(0)).unwrap_or(0);
    println!("\n{} in {} tool version(s); {} project/tool pair(s) use the system's own tool", human(total), rows.len(), sys);
    Ok(())
}

/// One line for `lode status`.
pub fn summary(db: &Db) -> Option<String> {
    let rows = rows(db).ok()?;
    if rows.is_empty() {
        return None;
    }
    let total: u64 = rows.iter().map(|r| r.bytes).sum();
    let names: Vec<String> = rows.iter().map(|r| format!("{} {}", r.name, r.version)).collect();
    Some(format!("tools {}  ({}; `lode tools`)", human(total), names.join(", ")))
}

fn remove_row(db: &Db, r: &Row) -> Result<()> {
    let d = Path::new(&r.dir);
    if d.exists() {
        crate::eco::rm_rf_writable(d).with_context(|| format!("removing {}", d.display()))?;
    }
    // Links left pointing at it (uv's cpython-3.13-… minor-version links).
    if let Some(parent) = d.parent() {
        for e in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            let p = e.path();
            if p.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) && !p.exists() {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    db.c.execute("DELETE FROM tools WHERE name=?1 AND version=?2 AND platform=?3", rusqlite::params![r.name, r.version, r.platform])?;
    db.c.execute("DELETE FROM tool_refs WHERE name=?1 AND version=?2 AND platform=?3", rusqlite::params![r.name, r.version, r.platform])?;
    Ok(())
}

/// `lode tools rm node` / `node@22.11.0`.
pub fn remove(db: &Db, spec: &str) -> Result<()> {
    let (name, ver) = match spec.split_once('@') {
        Some((n, v)) => (n, Some(v)),
        None => (spec, None),
    };
    let rs: Vec<Row> = rows(db)?.into_iter().filter(|r| r.name == name && ver.map(|v| r.version == v).unwrap_or(true)).collect();
    if rs.is_empty() {
        bail!("no {spec} in lode's tools (see `lode tools`)");
    }
    for r in &rs {
        remove_row(db, r)?;
        println!("removed {} {} ({}, {})", r.name, r.version, r.platform, human(r.bytes));
    }
    Ok(())
}

/// Drop tool versions no project in use needs and nobody used for `cold_days`.
pub fn gc(db: &Db, cold_days: u64, dry: bool) -> Result<(usize, u64)> {
    let cut = now() - cold_days as i64 * 86400;
    let mut n = 0;
    let mut bytes = 0;
    for r in rows(db)? {
        if r.last_used >= cut {
            continue;
        }
        let hot: i64 = db.c.query_row(
            "SELECT count(*) FROM tool_refs t JOIN projects j ON j.path=t.path
             WHERE t.name=?1 AND t.version=?2 AND t.platform=?3 AND j.state='flowing' AND j.last_used >= ?4",
            rusqlite::params![r.name, r.version, r.platform, cut],
            |x| x.get(0),
        )?;
        if hot > 0 {
            continue;
        }
        println!("  tool {:>9}  {} {} ({}, {})", human(r.bytes), r.name, r.version, r.platform, ago(r.last_used));
        if !dry {
            remove_row(db, &r)?;
        }
        n += 1;
        bytes += r.bytes;
    }
    Ok((n, bytes))
}

pub fn forget(db: &Db, path: &str) -> Result<()> {
    ensure_tables(db)?;
    db.c.execute("DELETE FROM tool_refs WHERE path=?1", rusqlite::params![path])?;
    Ok(())
}

/// `name` or `name@spec` from the command line.
pub fn parse_spec(spec: &str) -> (String, Option<Pin>) {
    match spec.split_once('@') {
        Some((n, v)) => {
            let req = if n == "rust" || n == "cargo" {
                if parse_version(v).is_some() && v.split('.').count() == 3 { Req::Exact(v.into()) } else { Req::Channel(v.into()) }
            } else {
                pins::parse_loose(v, n, pins::NODE_DEFAULT_MAJOR).unwrap_or(Req::Exact(v.into()))
            };
            (n.to_string(), Some(Pin { req, source: format!("command line {spec}"), hash: None }))
        }
        None => (spec.to_string(), None),
    }
}

/// The tools a project's ecosystems run, for PATH in `lode exec`.
pub fn for_ecosystem(eco: &str, root: &Path) -> &'static [&'static str] {
    match eco {
        "npm" => &["node"],
        "bun" => &["bun"],
        "yarn" => &["yarn"],
        "pnpm" => &["pnpm"],
        "python" => &["uv"],
        "cargo" => &["cargo"],
        "composer" => &["composer"],
        "go" => &["go"],
        "gradle" if root.join("gradlew").exists() => &["java"],
        "dotnet" => &["dotnet"],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_words() {
        assert_eq!(version_in("v22.19.0\n").as_deref(), Some("22.19.0"));
        assert_eq!(version_in("uv 0.9.5 (Homebrew 2025-10-21)").as_deref(), Some("0.9.5"));
        assert_eq!(version_in("go version go1.25.1 darwin/arm64").as_deref(), Some("1.25.1"));
        assert_eq!(version_in("openjdk version \"21.0.2\" 2024-01-16").as_deref(), Some("21.0.2"));
        assert_eq!(version_in("PHP 8.3.1 (cli) (built: Dec 20 2023)").as_deref(), Some("8.3.1"));
        assert_eq!(version_in("Composer version 2.8.4 2024-12-11 11:57:47").as_deref(), Some("2.8.4"));
        assert_eq!(version_in("cargo 1.83.0 (5ffbef321 2024-10-29)").as_deref(), Some("1.83.0"));
        assert_eq!(version_in("1.4.5").as_deref(), Some("1.4.5"));
    }

    #[test]
    fn choosing() {
        let home = Home { root: std::env::temp_dir().join(format!("lode-tools-{}", crate::store::unique())) };
        let p = Platform::host();
        for v in ["22.11.0", "20.18.0"] {
            let d = tool_dir(&home, "node", v, &p);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(MARKER), "{}").unwrap();
        }
        let pin = |r: Req| Pin { req: r, source: "t".into(), hash: None };
        // Unpinned: the default if present, else the newest installed (no download).
        assert_eq!(choose(&home, "node", &pin(Req::Any), &p, "26.13.1", false).unwrap(), ("22.11.0".into(), true));
        // A range an installed version satisfies.
        let r = pins::parse_npm_range("20").unwrap();
        assert_eq!(choose(&home, "node", &pin(r), &p, "26.13.1", false).unwrap(), ("20.18.0".into(), true));
        // A range the default satisfies: the default, to be downloaded.
        let r = pins::parse_npm_range(">=24").unwrap();
        assert_eq!(choose(&home, "node", &pin(r), &p, "26.13.1", false).unwrap(), ("26.13.1".into(), false));
        // Exact.
        assert_eq!(choose(&home, "node", &pin(Req::Exact("18.0.0".into())), &p, "26.13.1", false).unwrap(), ("18.0.0".into(), false));
        let _ = std::fs::remove_dir_all(&home.root);
    }

    #[test]
    fn unpack_strips_and_refuses_escapes() {
        let base = Path::new("/x");
        assert_eq!(safe_join(base, Path::new("node-v1/bin/node"), 1), Some(PathBuf::from("/x/bin/node")));
        assert_eq!(safe_join(base, Path::new("node-v1/"), 1), None);
        assert_eq!(safe_join(base, Path::new("../etc/passwd"), 0), None);
        assert_eq!(safe_join(base, Path::new("php"), 0), Some(PathBuf::from("/x/php")));
    }

    #[test]
    fn pnpm_lockfile_major() {
        let d = std::env::temp_dir().join(format!("lode-pnpm-{}", crate::store::unique()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("pnpm-lock.yaml"), "lockfileVersion: '6.0'\n").unwrap();
        assert_eq!(pnpm_lock_major(&d), Some(8));
        std::fs::write(d.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        assert_eq!(pnpm_lock_major(&d), Some(10));
    }
}
