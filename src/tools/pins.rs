//! Which version of a tool a project asks for.
//!
//! Every ecosystem has its own place to say it: `packageManager` and
//! `engines` in package.json, `.nvmrc`, `.node-version`, `.tool-versions`
//! (asdf/mise), `rust-toolchain.toml`, `go.mod`, composer.json, global.json,
//! `[tool.uv] required-version`, ... and its own range syntax (npm,
//! Composer, PEP 440). This module reads them into one `Req`.

use semver::{Version, VersionReq};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// What a project asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Req {
    /// Nothing pinned: any installed version will do, else lode's default.
    Any,
    /// One exact version (`22.11.0`, `1.2.3`).
    Exact(String),
    /// Any version matching one of these (OR of AND-ranges).
    Range(Vec<VersionReq>),
    /// A named channel the tool resolves itself (rustup: `stable`, `nightly-2025-01-01`).
    Channel(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pin {
    pub req: Req,
    /// Where it came from, for messages: `.nvmrc "22"`.
    pub source: String,
    /// `packageManager: "yarn@4.5.0+sha512.abc…"`: (algorithm, hex) to verify the download.
    pub hash: Option<(String, String)>,
}

impl Pin {
    pub fn any() -> Pin {
        Pin { req: Req::Any, source: "not pinned".into(), hash: None }
    }
    fn new(req: Req, source: String) -> Pin {
        Pin { req, source, hash: None }
    }
}

impl Req {
    pub fn is_any(&self) -> bool {
        matches!(self, Req::Any)
    }
    pub fn matches(&self, version: &str) -> bool {
        match self {
            Req::Any => true,
            Req::Channel(c) => c == version,
            Req::Exact(e) => match (parse_version(e), parse_version(version)) {
                (Some(a), Some(b)) => a == b,
                _ => e == version,
            },
            Req::Range(rs) => match parse_version(version) {
                Some(v) => rs.iter().any(|r| r.matches(&v)),
                None => false,
            },
        }
    }
    pub fn describe(&self) -> String {
        match self {
            Req::Any => "any".into(),
            Req::Exact(v) | Req::Channel(v) => v.clone(),
            Req::Range(rs) => rs.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(" || "),
        }
    }
}

/// `v22.1.0`, `go1.22`, `1.22rc1` (None: pre-release), `21.0.2+13`, `3.14.0`.
/// Missing parts are zero; a fourth part is ignored.
pub fn parse_version(s: &str) -> Option<Version> {
    let s = s.trim();
    let s = s.strip_prefix("go").unwrap_or(s);
    let s = s.strip_prefix('v').unwrap_or(s);
    let core = s.split('+').next().unwrap_or(s);
    if core.contains('-') || core.chars().any(|c| c.is_ascii_alphabetic()) {
        return None; // pre-release or a name
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut n = [0u64; 3];
    for (i, p) in parts.iter().take(3).enumerate() {
        n[i] = p.parse().ok()?;
    }
    Some(Version::new(n[0], n[1], n[2]))
}

fn is_numeric_version(s: &str) -> bool {
    !s.is_empty() && s.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// A bare `22` / `22.1` means "22.x" / "22.1.x"; a full `22.1.0` is exact.
fn bare(s: &str) -> Option<Req> {
    let s = s.strip_prefix('v').unwrap_or(s);
    if !is_numeric_version(s) {
        return None;
    }
    match s.split('.').count() {
        1 | 2 => VersionReq::parse(&format!("~{s}")).ok().map(|r| Req::Range(vec![r])),
        _ => Some(Req::Exact(s.split('.').take(3).collect::<Vec<_>>().join("."))),
    }
}

/// npm/node-semver ranges: `>=18 <21`, `^18 || ^20`, `18.x`, `1.2 - 2.3`, `>= 18`.
pub fn parse_npm_range(s: &str) -> Option<Req> {
    let s = s.trim();
    if s.is_empty() || s == "*" || s == "x" || s == "latest" {
        return Some(Req::Any);
    }
    if let Some(r) = bare(s) {
        return Some(r);
    }
    let mut alts = Vec::new();
    for alt in s.split("||") {
        let alt = alt.trim();
        if alt.is_empty() || alt == "*" || alt == "x" {
            return Some(Req::Any);
        }
        let mut comps: Vec<String> = Vec::new();
        if let Some((lo, hi)) = alt.split_once(" - ") {
            comps.push(format!(">={}", lo.trim()));
            let hi = hi.trim();
            let n = hi.split('.').count();
            comps.push(if n < 3 { format!("<{}", bump(hi)) } else { format!("<={hi}") });
        } else {
            let mut pending_op = String::new();
            for tok in alt.split_whitespace() {
                if tok.chars().all(|c| "<>=~^".contains(c)) {
                    pending_op.push_str(tok);
                    continue;
                }
                let tok = format!("{pending_op}{tok}");
                pending_op.clear();
                comps.push(npm_comp(&tok));
            }
        }
        let joined = comps.iter().map(|c| c.replace(".x", ".*").replace(".X", ".*")).collect::<Vec<_>>().join(", ");
        alts.push(VersionReq::parse(&joined).ok()?);
    }
    Some(Req::Range(alts))
}

/// `1.2` -> `1.3.0`, `1` -> `2.0.0` (upper bound of a partial version).
fn bump(v: &str) -> String {
    let p: Vec<u64> = v.split('.').filter_map(|x| x.parse().ok()).collect();
    match p.as_slice() {
        [a] => format!("{}.0.0", a + 1),
        [a, b] => format!("{a}.{}.0", b + 1),
        _ => v.to_string(),
    }
}

fn npm_comp(tok: &str) -> String {
    let tok = tok.trim_start_matches('v');
    let op_end = tok.find(|c: char| c.is_ascii_digit() || c == '*' || c == 'x').unwrap_or(tok.len());
    let (op, ver) = tok.split_at(op_end);
    let ver = ver.trim_start_matches('v');
    if op.is_empty() {
        // npm: bare full version is exact, partial is a wildcard.
        return if is_numeric_version(ver) && ver.split('.').count() >= 3 { format!("={ver}") } else if is_numeric_version(ver) { format!("~{ver}") } else { ver.to_string() };
    }
    format!("{op}{ver}")
}

/// Composer constraints: `^8.1 || ^8.2`, `>=8.1`, `~8.1` (= >=8.1 <9), `8.2.*`, `>=8.1,<8.4`.
pub fn parse_composer(s: &str) -> Option<Req> {
    let s = s.trim();
    if s.is_empty() || s == "*" {
        return Some(Req::Any);
    }
    let mut alts = Vec::new();
    for alt in s.split("||").flat_map(|a| a.split('|')) {
        let mut comps = Vec::new();
        for tok in alt.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()) {
            let tok = tok.split('@').next().unwrap_or(tok).trim_end_matches("-dev");
            if let Some(v) = tok.strip_prefix('~') {
                // Composer's tilde: ~1.2 = >=1.2 <2.0; ~1.2.3 = >=1.2.3 <1.3.
                if v.split('.').count() == 2 {
                    let major: u64 = v.split('.').next()?.parse().ok()?;
                    comps.push(format!(">={v}"));
                    comps.push(format!("<{}.0.0", major + 1));
                    continue;
                }
                comps.push(format!("~{v}"));
                continue;
            }
            comps.push(npm_comp(tok));
        }
        if comps.is_empty() {
            continue;
        }
        alts.push(VersionReq::parse(&comps.join(", ")).ok()?);
    }
    if alts.is_empty() {
        return Some(Req::Any);
    }
    Some(Req::Range(alts))
}

/// PEP 440 specifiers: `>=0.5`, `==0.4.*`, `~=0.5.1`, `>=0.5,<0.7`.
pub fn parse_pep440(s: &str) -> Option<Req> {
    let s = s.trim();
    if s.is_empty() {
        return Some(Req::Any);
    }
    if let Some(r) = bare(s) {
        return Some(r);
    }
    let mut comps = Vec::new();
    for c in s.split(',').map(str::trim).filter(|c| !c.is_empty()) {
        if let Some(v) = c.strip_prefix("~=") {
            let v = v.trim();
            let p: Vec<&str> = v.split('.').collect();
            comps.push(format!(">={v}"));
            if p.len() >= 2 {
                comps.push(format!("<{}", bump(&p[..p.len() - 1].join("."))));
            }
        } else if let Some(v) = c.strip_prefix("===").or_else(|| c.strip_prefix("==")) {
            let v = v.trim();
            comps.push(if v.ends_with(".*") { v.to_string() } else { format!("={v}") });
        } else if c.starts_with("!=") {
            continue; // exclusions cannot be expressed; the rest still narrows it
        } else {
            comps.push(c.replace(' ', ""));
        }
    }
    if comps.is_empty() {
        return Some(Req::Any);
    }
    VersionReq::parse(&comps.join(", ")).ok().map(|r| Req::Range(vec![r]))
}

/// Node LTS code names -> major.
const NODE_LTS: &[(&str, u64)] = &[
    ("argon", 4), ("boron", 6), ("carbon", 8), ("dubnium", 10), ("erbium", 12), ("fermium", 14),
    ("gallium", 16), ("hydrogen", 18), ("iron", 20), ("jod", 22), ("krypton", 24), ("lithium", 26),
];

/// A version file line (`.nvmrc`, `.node-version`, `.tool-versions` value):
/// `22`, `v22.1.0`, `lts/*`, `lts/iron`, `node`, `>=20`.
pub fn parse_loose(s: &str, tool: &str, default_major: u64) -> Option<Req> {
    let s = s.trim();
    let l = s.to_ascii_lowercase();
    if l.is_empty() || ["node", "latest", "current", "stable", "system"].contains(&l.as_str()) {
        return Some(Req::Any);
    }
    if tool == "node" {
        if let Some(name) = l.strip_prefix("lts/").or(if l == "lts" { Some("*") } else { None }) {
            let major = if name == "*" { default_major } else { NODE_LTS.iter().find(|(n, _)| *n == name).map(|x| x.1)? };
            return VersionReq::parse(&format!("~{major}")).ok().map(|r| Req::Range(vec![r]));
        }
    }
    bare(s).or_else(|| parse_npm_range(s))
}

// ---------------------------------------------------------------------------
// Reading the project

fn read(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn json(p: &Path) -> Option<Value> {
    serde_json::from_str(&read(p)?).ok()
}

/// The project dir, then its parents up to and including the repository
/// root (the first one with `.git`): where version files are looked up.
fn upwards(root: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let mut d = Some(root);
    while let Some(x) = d {
        v.push(x.to_path_buf());
        if x.join(".git").exists() || v.len() >= 8 {
            break;
        }
        d = x.parent();
    }
    v
}

/// First non-comment line of a version file found in `root` or above.
fn version_file(root: &Path, names: &[&str]) -> Option<(String, String)> {
    for d in upwards(root) {
        for n in names {
            if let Some(s) = read(&d.join(n)) {
                let line = s.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty());
                if let Some(l) = line {
                    return Some((n.to_string(), l.to_string()));
                }
            }
        }
    }
    None
}

/// `.tool-versions` (asdf, mise): `nodejs 22.1.0`. The first version listed wins.
pub fn tool_versions(root: &Path, keys: &[&str]) -> Option<String> {
    for d in upwards(root) {
        let Some(s) = read(&d.join(".tool-versions")) else { continue };
        for line in s.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let mut it = line.split_whitespace();
            if let (Some(k), Some(v)) = (it.next(), it.next()) {
                if keys.contains(&k) {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// `packageManager: "pnpm@9.1.0+sha512.abc"` -> ("pnpm", "9.1.0", Some(("sha512", "abc"))).
pub fn package_manager(pkg: &Value) -> Option<(String, String, Option<(String, String)>)> {
    let s = pkg.get("packageManager")?.as_str()?;
    let (name, rest) = s.rsplit_once('@')?;
    let (ver, hash) = match rest.split_once('+') {
        Some((v, h)) => (v, h.split_once('.').map(|(a, b)| (a.to_string(), b.to_string()))),
        None => (rest, None),
    };
    Some((name.to_string(), ver.to_string(), hash))
}

fn engines(pkg: &Value, key: &str) -> Option<String> {
    pkg.get("engines")?.get(key)?.as_str().map(String::from)
}

/// Lode's built-in default when nothing is pinned; also the major `lts/*` means.
pub const NODE_DEFAULT_MAJOR: u64 = 26;

/// The pin for one tool in project `root`.
pub fn pin(root: &Path, tool: &str) -> Pin {
    let pkg = json(&root.join("package.json")).unwrap_or(Value::Null);
    let tv = |keys: &[&str]| tool_versions(root, keys);
    let from_pm = |want: &str| -> Option<Pin> {
        let (name, ver, hash) = package_manager(&pkg)?;
        if name != want {
            return None;
        }
        let req = bare(&ver).or_else(|| parse_npm_range(&ver))?;
        Some(Pin { req, source: format!("package.json packageManager \"{name}@{ver}\""), hash })
    };
    let loose = |src: String, v: &str| parse_loose(v, tool, NODE_DEFAULT_MAJOR).map(|r| Pin::new(r, format!("{src} \"{v}\"")));
    let found: Option<Pin> = match tool {
        "node" => pkg
            .pointer("/volta/node")
            .and_then(|v| v.as_str())
            .and_then(|v| loose("package.json volta.node".into(), v))
            .or_else(|| version_file(root, &[".nvmrc", ".node-version"]).and_then(|(f, v)| loose(f, &v)))
            .or_else(|| tv(&["nodejs", "node"]).and_then(|v| loose(".tool-versions nodejs".into(), &v)))
            .or_else(|| {
                engines(&pkg, "node").and_then(|v| parse_npm_range(&v).map(|r| Pin::new(r, format!("package.json engines.node \"{v}\""))))
            }),
        "bun" | "pnpm" | "yarn" => from_pm(tool)
            .or_else(|| if tool == "bun" { version_file(root, &[".bun-version"]).and_then(|(f, v)| loose(f, &v)) } else { None })
            .or_else(|| tv(&[tool]).and_then(|v| loose(".tool-versions".into(), &v)))
            .or_else(|| engines(&pkg, tool).and_then(|v| parse_npm_range(&v).map(|r| Pin::new(r, format!("package.json engines.{tool} \"{v}\""))))),
        "uv" => {
            let from_toml = |file: &str, path: &[&str]| -> Option<Pin> {
                let t: toml::Value = toml::from_str(&read(&root.join(file))?).ok()?;
                let mut v = &t;
                for k in path {
                    v = v.get(k)?;
                }
                let s = v.as_str()?;
                parse_pep440(s).map(|r| Pin::new(r, format!("{file} required-version \"{s}\"")))
            };
            from_toml("uv.toml", &["required-version"])
                .or_else(|| from_toml("pyproject.toml", &["tool", "uv", "required-version"]))
                .or_else(|| tv(&["uv"]).and_then(|v| loose(".tool-versions uv".into(), &v)))
        }
        "php" => {
            let c = json(&root.join("composer.json")).unwrap_or(Value::Null);
            tv(&["php"])
                .and_then(|v| loose(".tool-versions php".into(), &v))
                .or_else(|| version_file(root, &[".php-version"]).and_then(|(f, v)| loose(f, &v)))
                .or_else(|| {
                    // The lockfile was resolved for this version: same minor, newest patch.
                    let v = c.pointer("/config/platform/php")?.as_str()?;
                    let mm: Vec<&str> = v.split('.').take(2).collect();
                    let r = VersionReq::parse(&format!("~{}", mm.join("."))).ok()?;
                    Some(Pin::new(Req::Range(vec![r]), format!("composer.json config.platform.php \"{v}\"")))
                })
                .or_else(|| {
                    let v = c.pointer("/require/php")?.as_str()?;
                    parse_composer(v).map(|r| Pin::new(r, format!("composer.json require.php \"{v}\"")))
                })
        }
        "composer" => tv(&["composer"]).and_then(|v| loose(".tool-versions composer".into(), &v)).or_else(|| {
            // composer.lock records the plugin API of the Composer that wrote it.
            let l = json(&root.join("composer.lock"))?;
            let api = l.get("plugin-api-version")?.as_str()?;
            let major = api.split('.').next()?;
            let r = VersionReq::parse(&format!("^{major}")).ok()?;
            Some(Pin::new(Req::Range(vec![r]), format!("composer.lock plugin-api-version \"{api}\"")))
        }),
        "rust" => rust_pin(root).or_else(|| tv(&["rust"]).map(|v| rust_channel(&v, ".tool-versions rust"))).or_else(|| {
            let t: toml::Value = toml::from_str(&read(&root.join("Cargo.toml"))?).ok()?;
            let v = t.get("package")?.get("rust-version")?.as_str()?;
            let r = VersionReq::parse(&format!(">={v}")).ok()?;
            Some(Pin::new(Req::Range(vec![r]), format!("Cargo.toml rust-version \"{v}\"")))
        }),
        "go" => tv(&["golang", "go"])
            .and_then(|v| loose(".tool-versions golang".into(), &v))
            .or_else(|| version_file(root, &[".go-version"]).and_then(|(f, v)| loose(f, &v)))
            .or_else(|| go_mod_pin(root)),
        "java" => java_pin(root),
        "zig" => tv(&["zig"])
            .and_then(|v| loose(".tool-versions zig".into(), &v))
            .or_else(|| version_file(root, &[".zig-version"]).and_then(|(f, v)| loose(f, &v))),
        "dotnet" => tv(&["dotnet", "dotnet-core"]).and_then(|v| loose(".tool-versions dotnet".into(), &v)).or_else(|| dotnet_pin(root)),
        _ => None,
    };
    found.unwrap_or_else(Pin::any)
}

fn rust_channel(v: &str, src: &str) -> Pin {
    let v = v.trim();
    let req = if is_numeric_version(v) && v.split('.').count() == 3 { Req::Exact(v.to_string()) } else { Req::Channel(v.to_string()) };
    Pin::new(req, format!("{src} \"{v}\""))
}

fn rust_pin(root: &Path) -> Option<Pin> {
    for d in upwards(root) {
        if let Some(s) = read(&d.join("rust-toolchain.toml")) {
            let t: toml::Value = toml::from_str(&s).ok()?;
            let c = t.get("toolchain")?.get("channel")?.as_str()?;
            return Some(rust_channel(c, "rust-toolchain.toml"));
        }
        if let Some(s) = read(&d.join("rust-toolchain")) {
            if let Ok(t) = toml::from_str::<toml::Value>(&s) {
                if let Some(c) = t.get("toolchain").and_then(|x| x.get("channel")).and_then(|x| x.as_str()) {
                    return Some(rust_channel(c, "rust-toolchain"));
                }
            }
            let l = s.lines().next()?.trim().to_string();
            return Some(rust_channel(&l, "rust-toolchain"));
        }
    }
    None
}

/// go.mod: `toolchain go1.22.3` or `go 1.22` — both minimums (Go >= 1.21 semantics).
fn go_mod_pin(root: &Path) -> Option<Pin> {
    let s = read(&root.join("go.mod"))?;
    let mut go = None;
    let mut tc = None;
    for l in s.lines() {
        let l = l.trim();
        if let Some(v) = l.strip_prefix("toolchain ") {
            tc = Some(v.trim().trim_start_matches("go").to_string());
        } else if let Some(v) = l.strip_prefix("go ") {
            go = Some(v.trim().to_string());
        }
    }
    let (v, src) = match (tc, go) {
        (Some(t), _) if t != "default" => (t, "go.mod toolchain"),
        (_, Some(g)) => (g, "go.mod go"),
        _ => return None,
    };
    let pv = parse_version(&v)?;
    let r = VersionReq::parse(&format!(">={pv}")).ok()?;
    Some(Pin::new(Req::Range(vec![r]), format!("{src} \"{v}\"")))
}

fn java_major_req(major: u64, src: String) -> Pin {
    Pin::new(Req::Range(vec![VersionReq::parse(&format!("~{major}")).unwrap()]), src)
}

/// `21`, `21.0.2`, `temurin-21.0.2+13.0.LTS`, `openjdk-17`, `21.0.2-tem`, `1.8` -> major.
pub fn java_major(s: &str) -> Option<u64> {
    let digits = s.trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut it = digits.split(|c: char| !c.is_ascii_digit());
    let a: u64 = it.next()?.parse().ok()?;
    if a == 1 {
        return it.next()?.parse().ok(); // 1.8 -> 8
    }
    Some(a)
}

fn java_pin(root: &Path) -> Option<Pin> {
    if let Some((f, v)) = version_file(root, &[".java-version"]) {
        return java_major(&v).map(|m| java_major_req(m, format!("{f} \"{v}\"")));
    }
    if let Some(v) = tool_versions(root, &["java"]) {
        return java_major(&v).map(|m| java_major_req(m, format!(".tool-versions java \"{v}\"")));
    }
    for d in upwards(root) {
        if let Some(s) = read(&d.join(".sdkmanrc")) {
            if let Some(v) = s.lines().find_map(|l| l.trim().strip_prefix("java=")) {
                return java_major(v).map(|m| java_major_req(m, format!(".sdkmanrc java \"{v}\"")));
            }
        }
    }
    // Gradle toolchains: jvmToolchain(17) / JavaLanguageVersion.of(17).
    let mut files = vec![root.join("build.gradle"), root.join("build.gradle.kts")];
    for m in ["app", "lib", "core"] {
        files.push(root.join(m).join("build.gradle"));
        files.push(root.join(m).join("build.gradle.kts"));
    }
    for f in files {
        let Some(s) = read(&f) else { continue };
        for pat in ["jvmToolchain(", "JavaLanguageVersion.of("] {
            if let Some(i) = s.find(pat) {
                let n: String = s[i + pat.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(m) = n.parse() {
                    let name = f.strip_prefix(root).unwrap_or(&f).display().to_string();
                    return Some(java_major_req(m, format!("{name} {pat}{m})")));
                }
            }
        }
    }
    // No pin: the newest LTS the project's Gradle supports.
    let gv = crate::caches::wrapper_version(root)?;
    let v = parse_version(&gv)?;
    let major = if v < Version::new(7, 3, 0) {
        11
    } else if v < Version::new(8, 5, 0) {
        17
    } else if v < Version::new(9, 1, 0) {
        21
    } else {
        25
    };
    Some(java_major_req(major, format!("gradle wrapper {gv}")))
}

/// global.json `sdk.version` with its `rollForward` policy (default latestPatch:
/// same feature band, e.g. 8.0.1xx, at least that patch).
fn dotnet_pin(root: &Path) -> Option<Pin> {
    let (dir, g) = upwards(root).into_iter().find_map(|d| json(&d.join("global.json")).map(|j| (d, j)))?;
    let sdk = g.get("sdk")?;
    let v = sdk.get("version")?.as_str()?;
    let pv = parse_version(v)?;
    let roll = sdk.get("rollForward").and_then(|x| x.as_str()).unwrap_or("latestPatch");
    let band = pv.patch / 100;
    let upper = match roll {
        "disable" => return Some(Pin::new(Req::Exact(pv.to_string()), format!("global.json sdk.version \"{v}\""))),
        "patch" | "latestPatch" => format!("<{}.{}.{}", pv.major, pv.minor, (band + 1) * 100),
        "feature" | "latestFeature" => format!("<{}.{}.0", pv.major, pv.minor + 1),
        "minor" | "latestMinor" => format!("<{}.0.0", pv.major + 1),
        _ => String::new(),
    };
    let s = if upper.is_empty() { format!(">={pv}") } else { format!(">={pv}, {upper}") };
    let r = VersionReq::parse(&s).ok()?;
    let _ = dir;
    Some(Pin::new(Req::Range(vec![r]), format!("global.json sdk.version \"{v}\" (rollForward {roll})")))
}

/// `.tool-versions python` when the project has no `.python-version` (which
/// uv reads itself): passed to uv as UV_PYTHON.
pub fn python_for_uv(root: &Path) -> Option<String> {
    if version_file(root, &[".python-version"]).is_some() {
        return None;
    }
    tool_versions(root, &["python"])
}

/// `requires-python = ">=3.12"` (uv.lock, else pyproject.toml) -> "3.12", when
/// nothing names the Python to use.
pub fn python_floor(root: &Path) -> Option<String> {
    if version_file(root, &[".python-version"]).is_some() || tool_versions(root, &["python"]).is_some() {
        return None;
    }
    let from = |f: &str, path: &[&str]| -> Option<String> {
        let t: toml::Value = toml::from_str(&read(&root.join(f))?).ok()?;
        let mut v = &t;
        for k in path {
            v = v.get(k)?;
        }
        v.as_str().map(String::from)
    };
    let spec = from("uv.lock", &["requires-python"]).or_else(|| from("pyproject.toml", &["project", "requires-python"]))?;
    let lo = spec.split(',').map(str::trim).find_map(|c| c.strip_prefix(">=").or_else(|| c.strip_prefix("~=")).or_else(|| c.strip_prefix("==")))?;
    let lo = lo.trim().trim_end_matches(".*");
    let p: Vec<&str> = lo.split('.').take(2).collect();
    (p.len() == 2 && p.iter().all(|x| x.parse::<u32>().is_ok())).then(|| p.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(files: &[(&str, &str)]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lode-pins-{}", crate::store::unique()));
        std::fs::create_dir_all(d.join(".git")).unwrap();
        for (n, c) in files {
            let p = d.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        }
        d
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v22.1.0"), Some(Version::new(22, 1, 0)));
        assert_eq!(parse_version("go1.22"), Some(Version::new(1, 22, 0)));
        assert_eq!(parse_version("21.0.13.1+2"), Some(Version::new(21, 0, 13)));
        assert_eq!(parse_version("1.22rc1"), None);
        assert_eq!(parse_version("1.2.0-canary.1"), None);
    }

    #[test]
    fn npm_ranges() {
        let r = parse_npm_range(">=18 <21").unwrap();
        assert!(r.matches("20.11.0") && !r.matches("21.0.0") && !r.matches("16.0.0"));
        let r = parse_npm_range("^18 || ^20").unwrap();
        assert!(r.matches("18.1.0") && r.matches("20.0.0") && !r.matches("19.0.0"));
        let r = parse_npm_range("18.x").unwrap();
        assert!(r.matches("18.20.1") && !r.matches("19.0.0"));
        let r = parse_npm_range(">= 20").unwrap();
        assert!(r.matches("26.1.0"));
        let r = parse_npm_range("1.2 - 2.3").unwrap();
        assert!(r.matches("2.3.9") && !r.matches("2.4.0"));
        assert_eq!(parse_npm_range("1.2.3"), Some(Req::Exact("1.2.3".into())));
        assert!(parse_npm_range("22").unwrap().matches("22.9.0"));
        assert!(!parse_npm_range("22").unwrap().matches("23.0.0"));
        assert_eq!(parse_npm_range("*"), Some(Req::Any));
    }

    #[test]
    fn composer_ranges() {
        let r = parse_composer("^8.1 || ^8.2").unwrap();
        assert!(r.matches("8.4.1") && !r.matches("9.0.0") && !r.matches("7.4.0"));
        let r = parse_composer("~8.1").unwrap();
        assert!(r.matches("8.4.0") && !r.matches("9.0.0") && !r.matches("8.0.9"));
        let r = parse_composer("~8.1.3").unwrap();
        assert!(r.matches("8.1.9") && !r.matches("8.2.0"));
        let r = parse_composer(">=8.1,<8.4").unwrap();
        assert!(r.matches("8.3.0") && !r.matches("8.4.0"));
        let r = parse_composer("8.2.*").unwrap();
        assert!(r.matches("8.2.30") && !r.matches("8.3.0"));
        let r = parse_composer(">=7.4 <8.3").unwrap();
        assert!(r.matches("8.2.0") && !r.matches("8.3.0"));
    }

    #[test]
    fn pep440_ranges() {
        let r = parse_pep440(">=0.5.0").unwrap();
        assert!(r.matches("0.13.10") && !r.matches("0.4.0"));
        let r = parse_pep440("~=0.5.1").unwrap();
        assert!(r.matches("0.5.9") && !r.matches("0.6.0"));
        let r = parse_pep440("~=0.5").unwrap();
        assert!(r.matches("0.9.0") && !r.matches("1.0.0"));
        let r = parse_pep440("==0.4.*").unwrap();
        assert!(r.matches("0.4.30") && !r.matches("0.5.0"));
        assert_eq!(parse_pep440("==0.4.18"), Some(Req::Range(vec![VersionReq::parse("=0.4.18").unwrap()])));
        let r = parse_pep440(">=0.5, <0.7, !=0.6.1").unwrap();
        assert!(r.matches("0.6.2") && !r.matches("0.7.0"));
    }

    #[test]
    fn loose_lines() {
        assert!(parse_loose("lts/iron", "node", 26).unwrap().matches("20.18.0"));
        assert!(!parse_loose("lts/iron", "node", 26).unwrap().matches("22.0.0"));
        assert!(parse_loose("lts/*", "node", 26).unwrap().matches("26.13.1"));
        assert_eq!(parse_loose("v22.1.0", "node", 26), Some(Req::Exact("22.1.0".into())));
        assert_eq!(parse_loose("node", "node", 26), Some(Req::Any));
        assert!(parse_loose("22.1", "node", 26).unwrap().matches("22.1.5"));
        assert!(!parse_loose("22.1", "node", 26).unwrap().matches("22.2.0"));
    }

    #[test]
    fn node_pins() {
        let d = dir(&[(".nvmrc", "20\n"), ("package.json", r#"{"engines":{"node":">=18"}}"#)]);
        let p = pin(&d, "node");
        assert!(p.req.matches("20.1.0") && !p.req.matches("22.0.0"), "{p:?}");
        assert!(p.source.contains(".nvmrc"));
        let d = dir(&[("package.json", r#"{"engines":{"node":">=18 <23"}}"#)]);
        assert!(pin(&d, "node").req.matches("22.3.0"));
        let d = dir(&[(".tool-versions", "python 3.12.1\nnodejs 22.11.0\n"), ("package.json", "{}")]);
        assert_eq!(pin(&d, "node").req, Req::Exact("22.11.0".into()));
        let d = dir(&[("package.json", r#"{"volta":{"node":"22.2.0"}}"#), (".nvmrc", "20")]);
        assert_eq!(pin(&d, "node").req, Req::Exact("22.2.0".into()));
        // Version file in the repository root, project in a subdirectory.
        let d = dir(&[(".node-version", "lts/jod"), ("web/package.json", "{}")]);
        assert!(pin(&d.join("web"), "node").req.matches("22.11.0"));
        let d = dir(&[("package.json", "{}")]);
        assert_eq!(pin(&d, "node").req, Req::Any);
    }

    #[test]
    fn package_manager_pins() {
        let d = dir(&[("package.json", r#"{"packageManager":"pnpm@9.15.0+sha512.76e2379760a4328ec4415815bcd6628dee727af3779aaa4c914e3944156c4299921a89f976381ee107d41f12cfa4b66681ca9c718f0668fa0831ed4c6d8ba56c"}"#)]);
        let p = pin(&d, "pnpm");
        assert_eq!(p.req, Req::Exact("9.15.0".into()));
        assert_eq!(p.hash.as_ref().unwrap().0, "sha512");
        assert_eq!(pin(&d, "yarn").req, Req::Any);
        let d = dir(&[("package.json", r#"{"packageManager":"bun@1.2.3"}"#)]);
        assert_eq!(pin(&d, "bun").req, Req::Exact("1.2.3".into()));
        let d = dir(&[("package.json", r#"{"engines":{"bun":">=1.1"}}"#)]);
        assert!(pin(&d, "bun").req.matches("1.4.5"));
        let d = dir(&[("package.json", "{}"), (".bun-version", "1.1.38")]);
        assert_eq!(pin(&d, "bun").req, Req::Exact("1.1.38".into()));
    }

    #[test]
    fn python_and_uv_pins() {
        let d = dir(&[("pyproject.toml", "[project]\nname='x'\n[tool.uv]\nrequired-version = \">=0.5\"\n")]);
        assert!(pin(&d, "uv").req.matches("0.13.10"));
        let d = dir(&[("uv.toml", "required-version = \"==0.4.30\"\n"), ("pyproject.toml", "")]);
        assert_eq!(pin(&d, "uv").req, Req::Range(vec![VersionReq::parse("=0.4.30").unwrap()]));
        let d = dir(&[(".tool-versions", "python 3.12.1\n")]);
        assert_eq!(python_for_uv(&d).as_deref(), Some("3.12.1"));
        let d = dir(&[(".tool-versions", "python 3.12.1\n"), (".python-version", "3.13\n")]);
        assert_eq!(python_for_uv(&d), None);
        assert_eq!(python_floor(&d), None);
        let d = dir(&[("pyproject.toml", "[project]\nrequires-python = \">=3.14\"\n"), ("uv.lock", "version = 1\nrequires-python = \">=3.14\"\n")]);
        assert_eq!(python_floor(&d).as_deref(), Some("3.14"));
        let d = dir(&[("pyproject.toml", "[project]\nrequires-python = \">=3.10.2, <4\"\n")]);
        assert_eq!(python_floor(&d).as_deref(), Some("3.10"));
    }

    #[test]
    fn php_pins() {
        let d = dir(&[("composer.json", r#"{"require":{"php":"^8.2"},"config":{"platform":{"php":"8.3.4"}}}"#)]);
        let p = pin(&d, "php");
        assert!(p.req.matches("8.3.20") && !p.req.matches("8.4.0"), "{p:?}");
        let d = dir(&[("composer.json", r#"{"require":{"php":">=8.1 <8.4"}}"#)]);
        assert!(pin(&d, "php").req.matches("8.3.1") && !pin(&d, "php").req.matches("8.4.1"));
        let d = dir(&[("composer.json", "{}"), ("composer.lock", r#"{"plugin-api-version":"2.6.0"}"#)]);
        assert!(pin(&d, "composer").req.matches("2.11.3") && !pin(&d, "composer").req.matches("1.10.0"));
    }

    #[test]
    fn rust_go_java_dotnet_pins() {
        let d = dir(&[("rust-toolchain.toml", "[toolchain]\nchannel = \"1.83.0\"\n")]);
        assert_eq!(pin(&d, "rust").req, Req::Exact("1.83.0".into()));
        let d = dir(&[("rust-toolchain", "nightly-2025-01-01\n")]);
        assert_eq!(pin(&d, "rust").req, Req::Channel("nightly-2025-01-01".into()));
        let d = dir(&[("Cargo.toml", "[package]\nname='x'\nrust-version = \"1.80\"\n")]);
        assert!(pin(&d, "rust").req.matches("1.83.0") && !pin(&d, "rust").req.matches("1.79.0"));
        let d = dir(&[("go.mod", "module x\n\ngo 1.22\n")]);
        assert!(pin(&d, "go").req.matches("1.27.4") && !pin(&d, "go").req.matches("1.21.9"));
        let d = dir(&[("go.mod", "module x\n\ngo 1.22\ntoolchain go1.23.4\n")]);
        assert!(!pin(&d, "go").req.matches("1.23.3"));
        let d = dir(&[(".sdkmanrc", "java=17.0.9-tem\n")]);
        assert!(pin(&d, "java").req.matches("17.0.13") && !pin(&d, "java").req.matches("21.0.1"));
        let d = dir(&[("app/build.gradle.kts", "kotlin { jvmToolchain(21) }")]);
        assert!(pin(&d, "java").req.matches("21.0.13"));
        let d = dir(&[("gradle/wrapper/gradle-wrapper.properties", "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.2-bin.zip\n")]);
        assert!(pin(&d, "java").req.matches("17.0.1"), "{:?}", pin(&d, "java"));
        assert_eq!(java_major("temurin-21.0.2+13.0.LTS"), Some(21));
        assert_eq!(java_major("1.8"), Some(8));
        let d = dir(&[("global.json", r#"{"sdk":{"version":"8.0.100"}}"#)]);
        let p = pin(&d, "dotnet");
        assert!(p.req.matches("8.0.110") && !p.req.matches("8.0.200") && !p.req.matches("8.0.99"));
        let d = dir(&[("global.json", r#"{"sdk":{"version":"8.0.100","rollForward":"latestMajor"}}"#)]);
        assert!(pin(&d, "dotnet").req.matches("10.0.404"));
    }
}
