//! Ecosystems lode drives through their own tools.
//!
//! For each one lode knows how to recognise a project, how to (re)install
//! it from its lockfile, which directories are the disposable per-project
//! part, and, where the tool keeps a global cache that never shrinks, how
//! to trim that cache to what registered projects still reference.
//!
//! Per-project trees written by another tool (Bun/Yarn `node_modules`,
//! Composer `vendor`, CocoaPods `Pods`) are "absorbed" afterwards: every
//! file is matched against the shared store and becomes a copy-on-write
//! clone of it, so identical files share their blocks across projects and
//! across ecosystems (an npm and a Bun project share React, say).

use crate::home::{dirs_home, Home};
use crate::store::{self, Entry, PackageIndex};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ALL: &[&str] = &["npm", "bun", "yarn", "python", "cargo", "composer", "pods", "gradle", "go", "dotnet", "models"];

fn has_ext(root: &Path, ext: &str) -> bool {
    std::fs::read_dir(root)
        .map(|rd| rd.flatten().any(|e| e.path().extension().map(|x| x == ext).unwrap_or(false)))
        .unwrap_or(false)
}

pub fn detect(root: &Path) -> Vec<&'static str> {
    let f = |n: &str| root.join(n).exists();
    let mut v = Vec::new();
    if f("package-lock.json") {
        v.push("npm");
    } else if f("bun.lock") || f("bun.lockb") {
        v.push("bun");
    } else if f("yarn.lock") {
        v.push("yarn");
    }
    if f("uv.lock") || f("pyproject.toml") || f("requirements.txt") {
        v.push("python");
    }
    if f("Cargo.lock") {
        v.push("cargo");
    }
    if f("composer.lock") {
        v.push("composer");
    }
    if f("Podfile.lock") {
        v.push("pods");
    }
    if f("settings.gradle") || f("settings.gradle.kts") {
        v.push("gradle");
    }
    if f("go.mod") {
        v.push("go");
    }
    if has_ext(root, "csproj") || has_ext(root, "fsproj") || has_ext(root, "sln") {
        v.push("dotnet");
    }
    if f("lode.toml") && !crate::models::declared(root).is_empty() {
        v.push("models");
    }
    v
}

/// The lockfile whose mtime best tells when a project was last touched.
pub fn lockfiles(eco: &str) -> &'static [&'static str] {
    match eco {
        "npm" => &["package-lock.json", "node_modules/.package-lock.json", "node_modules/.lode-state"],
        "bun" => &["bun.lock", "bun.lockb", "node_modules"],
        "yarn" => &["yarn.lock", "node_modules/.yarn-integrity", "node_modules"],
        "python" => &["uv.lock", ".venv/pyvenv.cfg"],
        "cargo" => &["Cargo.lock", "target/.rustc_info.json"],
        "composer" => &["composer.lock", "vendor/autoload.php"],
        "pods" => &["Podfile.lock", "Pods/Manifest.lock"],
        "gradle" => &[".gradle", "build", "app/build"],
        "go" => &["go.sum", "go.mod"],
        "dotnet" => &["obj/project.assets.json"],
        "models" => &["lode.toml"],
        _ => &[],
    }
}

/// Find a tool on PATH or in the usual per-user install locations.
pub fn tool(name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            let c = d.join(name);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    let h = dirs_home();
    let extra = [
        h.join(".bun/bin"),
        h.join(".cargo/bin"),
        h.join(".dotnet"),
        h.join("go/bin"),
        PathBuf::from("/usr/local/share/dotnet"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/local/go/bin"),
    ];
    extra.into_iter().map(|d| d.join(name)).find(|c| c.is_file())
}

fn need(name: &str, hint: &str) -> Result<PathBuf> {
    tool(name).with_context(|| format!("`{name}` not found ({hint})"))
}

fn run(mut c: Command, what: &str, quiet: bool) -> Result<()> {
    if quiet {
        c.stdout(std::process::Stdio::null());
    }
    let st = c.status().with_context(|| format!("running {what}"))?;
    if !st.success() {
        bail!("{what} failed");
    }
    Ok(())
}

pub fn install(home: &Home, root: &Path, eco: &str, quiet: bool) -> Result<()> {
    let cache = home.root.join("cache").join(eco);
    std::fs::create_dir_all(&cache)?;
    match eco {
        "bun" => {
            let mut c = Command::new(need("bun", "https://bun.sh")?);
            c.args(["install", "--frozen-lockfile"]).current_dir(root);
            c.env("BUN_INSTALL_CACHE_DIR", &cache);
            run(c, "bun install", quiet)
        }
        "yarn" => {
            let berry = root.join(".yarnrc.yml").exists();
            let mut c = match tool("yarn") {
                Some(y) => Command::new(y),
                None => {
                    let mut c = Command::new(need("corepack", "install Node.js >= 16")?);
                    c.arg("yarn");
                    c
                }
            };
            c.arg("install").arg(if berry { "--immutable" } else { "--frozen-lockfile" }).current_dir(root);
            if !berry {
                c.env("YARN_CACHE_FOLDER", &cache);
            }
            run(c, "yarn install", quiet)
        }
        "composer" => {
            let mut c = Command::new(need("composer", "https://getcomposer.org")?);
            c.args(["install", "--no-interaction", "--no-progress"]).current_dir(root);
            c.env("COMPOSER_CACHE_DIR", &cache);
            run(c, "composer install", quiet)
        }
        "pods" => {
            let mut c = Command::new(need("pod", "gem install cocoapods / brew install cocoapods")?);
            c.args(["install"]).current_dir(root);
            run(c, "pod install", quiet)
        }
        "gradle" => {
            // Dependencies arrive with the first build; make sure the
            // wrapper's Gradle distribution is there again.
            let w = root.join("gradlew");
            if !w.exists() {
                return Ok(());
            }
            let mut c = Command::new(w);
            c.args(["--version", "-q"]).current_dir(root);
            run(c, "gradlew --version", true)
        }
        "go" => {
            let mut c = Command::new(need("go", "https://go.dev/dl")?);
            c.args(["mod", "download"]).current_dir(root);
            run(c, "go mod download", quiet)
        }
        "dotnet" => {
            let mut c = Command::new(need("dotnet", "https://dot.net")?);
            c.args(["restore"]).current_dir(root);
            run(c, "dotnet restore", quiet)
        }
        _ => Ok(()),
    }
}

pub fn is_current(root: &Path, eco: &str) -> bool {
    match eco {
        "bun" | "yarn" => root.join("node_modules").exists(),
        "composer" => root.join("vendor").exists(),
        "pods" => root.join("Pods").exists(),
        "dotnet" => root.join("obj").exists(),
        _ => true,
    }
}

/// The disposable, re-creatable part of a project.
pub fn artifact_dirs(root: &Path, eco: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = match eco {
        "bun" | "yarn" => vec![root.join("node_modules")],
        "composer" => vec![root.join("vendor")],
        "pods" => vec![root.join("Pods")],
        "dotnet" => {
            let mut v = vec![root.join("bin"), root.join("obj")];
            // Projects of a solution keep their own bin/obj.
            if let Ok(rd) = std::fs::read_dir(root) {
                for e in rd.flatten() {
                    if e.path().is_dir() && has_ext(&e.path(), "csproj") {
                        v.push(e.path().join("bin"));
                        v.push(e.path().join("obj"));
                    }
                }
            }
            v
        }
        "gradle" => {
            let mut v = vec![root.join("build"), root.join(".gradle")];
            // Module build dirs: app/build, lib/build, ...
            if let Ok(rd) = std::fs::read_dir(root) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && (p.join("build.gradle").exists() || p.join("build.gradle.kts").exists()) {
                        v.push(p.join("build"));
                    }
                }
            }
            v
        }
        _ => vec![],
    };
    v.retain(|p| p.exists());
    v
}

pub fn absorbs(eco: &str) -> bool {
    cfg!(target_os = "macos") && matches!(eco, "bun" | "yarn" | "composer" | "pods")
}

pub fn absorb_key(root: &Path, eco: &str) -> String {
    let h = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
    format!("{eco}-{}", &h[..20])
}

/// Turn every file under the project's artifact dirs into a clone of the
/// shared store (macOS). Returns (files, bytes that are now shared with
/// some other file in the store).
pub fn absorb(home: &Home, root: &Path, eco: &str) -> Result<(PackageIndex, u64)> {
    let mut files: Vec<Entry> = Vec::new();
    let mut shared = 0u64;
    for dir in artifact_dirs(root, eco) {
        let mut stack = vec![dir.clone()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(md) = p.symlink_metadata() else { continue };
                if md.is_dir() {
                    stack.push(p);
                    continue;
                }
                // Small files do not pay for the work (APFS blocks are 4 kB).
                if !md.is_file() || md.len() < 4096 {
                    continue;
                }
                #[cfg(unix)]
                let exec = {
                    use std::os::unix::fs::PermissionsExt;
                    md.permissions().mode() & 0o111 != 0
                };
                #[cfg(not(unix))]
                let exec = false;
                let data = match std::fs::read(&p) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let hash = blake3::hash(&data).to_hex().to_string();
                let cas = store::file_path(home, &hash, exec);
                if cas.exists() {
                    // Replace our copy by a clone of the store's: frees its blocks.
                    let tmp = p.with_file_name(format!(".lode-absorb-{}", std::process::id()));
                    if std::fs::copy(&cas, &tmp).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
                        shared += md.len();
                    } else {
                        let _ = std::fs::remove_file(&tmp);
                    }
                } else {
                    // First time we see this content: clone it into the store.
                    std::fs::create_dir_all(cas.parent().unwrap())?;
                    let tmp = home.tmp().join(format!("a-{}-{}-{}", std::process::id(), crate::store::unique(), hash));
                    if std::fs::copy(&p, &tmp).is_ok() {
                        let _ = std::fs::rename(&tmp, &cas);
                    }
                }
                let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().to_string();
                files.push(Entry { path: rel, hash, exec, symlink: None, size: md.len() });
            }
        }
    }
    let idx = PackageIndex { key: absorb_key(root, eco), files };
    store::save_index(home, eco, &idx)?;
    Ok((idx, shared))
}

// ---------------------------------------------------------------------------
// Global caches

pub struct GlobalGc {
    pub what: String,
    pub bytes: u64,
    pub paths: Vec<PathBuf>,
}

fn rm_rf_writable(p: &Path) -> Result<()> {
    // Go and some others make their cache read-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![p.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(md) = d.symlink_metadata() {
                if md.is_dir() {
                    let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755));
                    if let Ok(rd) = std::fs::read_dir(&d) {
                        stack.extend(rd.flatten().map(|e| e.path()));
                    }
                }
            }
        }
    }
    if p.is_dir() {
        std::fs::remove_dir_all(p)?;
    } else if p.exists() {
        std::fs::remove_file(p)?;
    }
    Ok(())
}

pub fn apply(g: &GlobalGc) -> Result<()> {
    for p in &g.paths {
        rm_rf_writable(p).with_context(|| format!("removing {}", p.display()))?;
    }
    Ok(())
}

fn running_cmdlines() -> String {
    Command::new("ps").args(["-axww", "-o", "command="]).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
}

/// Gradle keeps one wrapper distribution and one cache directory per Gradle
/// version forever. Drop the versions no registered project's wrapper uses.
pub fn gradle_gc(projects: &[PathBuf], size: &dyn Fn(&Path) -> u64) -> Vec<GlobalGc> {
    let gh = std::env::var_os("GRADLE_USER_HOME").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".gradle"));
    if !gh.exists() || projects.is_empty() {
        return vec![];
    }
    let mut wanted_dists: HashSet<String> = HashSet::new();
    let mut wanted_versions: HashSet<String> = HashSet::new();
    let mut unknown = false;
    for p in projects {
        let props = p.join("gradle/wrapper/gradle-wrapper.properties");
        match std::fs::read_to_string(&props) {
            Ok(s) => {
                for line in s.lines() {
                    if let Some(url) = line.trim().strip_prefix("distributionUrl=") {
                        let file = url.rsplit('/').next().unwrap_or("").replace(".zip", "");
                        // gradle-8.7-bin -> 8.7
                        if let Some(v) = file.strip_prefix("gradle-") {
                            let ver = v.rsplit_once('-').map(|x| x.0).unwrap_or(v).to_string();
                            wanted_versions.insert(ver);
                        }
                        wanted_dists.insert(file);
                    }
                }
            }
            Err(_) => unknown = true,
        }
    }
    if unknown && wanted_versions.is_empty() {
        return vec![]; // projects without a wrapper: we cannot know their version
    }
    let ps = running_cmdlines();
    let mut out = Vec::new();
    let dists = gh.join("wrapper/dists");
    if let Ok(rd) = std::fs::read_dir(&dists) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let ver = name.strip_prefix("gradle-").and_then(|v| v.rsplit_once('-')).map(|x| x.0.to_string()).unwrap_or_default();
            if wanted_dists.contains(&name) || wanted_versions.contains(&ver) || ps.contains(&format!("gradle-{ver}")) {
                continue;
            }
            out.push(GlobalGc { what: format!("gradle wrapper {name}"), bytes: size(&e.path()), paths: vec![e.path()] });
        }
    }
    for sub in ["caches", "daemon", "native"] {
        let Ok(rd) = std::fs::read_dir(gh.join(sub)) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            // Only version-named dirs (8.7, 7.6.1, 9.0-rc-1); modules-2 etc. are shared.
            if !name.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) || !name.contains('.') {
                continue;
            }
            if wanted_versions.contains(&name) || ps.contains(&format!("gradle-{name}")) {
                continue;
            }
            out.push(GlobalGc { what: format!("gradle {sub}/{name}"), bytes: size(&e.path()), paths: vec![e.path()] });
        }
    }
    out
}

/// Go's module cache only grows. Drop module versions that appear in no
/// registered project's go.sum.
pub fn go_gc(projects: &[PathBuf], size: &dyn Fn(&Path) -> u64) -> Vec<GlobalGc> {
    let modcache = std::env::var_os("GOMODCACHE").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("GOPATH").map(PathBuf::from).unwrap_or_else(|| dirs_home().join("go")).join("pkg/mod")
    });
    if !modcache.exists() || projects.is_empty() {
        return vec![];
    }
    let enc = |s: &str| -> String {
        s.chars().map(|c| if c.is_ascii_uppercase() { format!("!{}", c.to_ascii_lowercase()) } else { c.to_string() }).collect()
    };
    let mut wanted: HashSet<String> = HashSet::new();
    for p in projects {
        let Ok(s) = std::fs::read_to_string(p.join("go.sum")) else { continue };
        for line in s.lines() {
            let mut it = line.split_whitespace();
            if let (Some(m), Some(v)) = (it.next(), it.next()) {
                let v = v.trim_end_matches("/go.mod");
                wanted.insert(format!("{}@{}", enc(m), enc(v)));
            }
        }
    }
    let mut out = Vec::new();
    // Extracted modules: <modcache>/<module path>@<version>, module paths nest.
    let mut stack = vec![modcache.clone()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            let rel = p.strip_prefix(&modcache).unwrap().to_string_lossy().to_string();
            if rel == "cache" {
                continue;
            }
            if rel.contains('@') {
                if !wanted.contains(&rel) {
                    let (m, v) = rel.split_once('@').unwrap();
                    let mut paths = vec![p.clone()];
                    let dl = modcache.join("cache/download").join(m).join("@v");
                    for ext in ["zip", "ziphash", "mod", "info", "lock"] {
                        let f = dl.join(format!("{v}.{ext}"));
                        if f.exists() {
                            paths.push(f);
                        }
                    }
                    let bytes = paths.iter().map(|x| if x.is_dir() { size(x) } else { x.metadata().map(|m| m.len()).unwrap_or(0) }).sum();
                    out.push(GlobalGc { what: format!("go {rel}"), bytes, paths });
                }
            } else {
                stack.push(p);
            }
        }
    }
    out
}

/// NuGet keeps every package version ever restored. Drop versions that no
/// registered project's `obj/project.assets.json` lists. If any project has
/// no assets file we cannot know what it needs, so nothing is dropped.
pub fn nuget_gc(projects: &[PathBuf], size: &dyn Fn(&Path) -> u64) -> Vec<GlobalGc> {
    let root = std::env::var_os("NUGET_PACKAGES").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".nuget/packages"));
    if !root.exists() || projects.is_empty() {
        return vec![];
    }
    let mut wanted: HashSet<String> = HashSet::new();
    for p in projects {
        let mut assets = vec![p.join("obj/project.assets.json")];
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let a = e.path().join("obj/project.assets.json");
                if a.exists() {
                    assets.push(a);
                }
            }
        }
        let assets: Vec<PathBuf> = assets.into_iter().filter(|a| a.exists()).collect();
        if assets.is_empty() {
            return vec![];
        }
        for a in assets {
            let Ok(b) = std::fs::read(&a) else { return vec![] };
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&b) else { return vec![] };
            if let Some(libs) = v.get("libraries").and_then(|x| x.as_object()) {
                for k in libs.keys() {
                    wanted.insert(k.to_lowercase());
                }
            }
        }
    }
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&root) else { return out };
    for id in rd.flatten() {
        let Ok(vs) = std::fs::read_dir(id.path()) else { continue };
        for v in vs.flatten() {
            let key = format!("{}/{}", id.file_name().to_string_lossy(), v.file_name().to_string_lossy()).to_lowercase();
            if !wanted.contains(&key) {
                out.push(GlobalGc { what: format!("nuget {key}"), bytes: size(&v.path()), paths: vec![v.path()] });
            }
        }
    }
    out
}
