//! `lode caches`: every tool's hidden cache on this machine, in one list.
//!
//! Tools drop caches all over the home directory and never look back. lode
//! knows the usual places, measures them (size, last write), splits
//! multi-version directories into their versions, remembers each scan so
//! growth becomes visible, lists big unknown directories too, and cleans
//! what regenerates by itself.

use crate::db::Db;
use crate::home::{dirs_home, now, Policy};
use anyhow::Result;
use rusqlite::params;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Rebuilt or re-downloaded automatically when needed: safe to delete.
    Regenerable,
    /// Re-downloadable, but costly (toolchains, SDK parts, models, emulators):
    /// shown with the command to remove it, never deleted by lode.
    Review,
    /// The tool trims it itself; lode sets the policy (Gradle) or leaves it.
    ToolManaged,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Regenerable => "regenerable",
            Kind::Review => "review",
            Kind::ToolManaged => "tool-managed",
        }
    }
}

struct Known {
    tool: &'static str,
    path: &'static str,
    kind: Kind,
    /// List each child (version, project, model) separately.
    split: bool,
    hint: &'static str,
}

const fn k(tool: &'static str, path: &'static str, kind: Kind, split: bool, hint: &'static str) -> Known {
    Known { tool, path, kind, split, hint }
}

use Kind::*;

/// Paths are relative to $HOME.
const KNOWN: &[Known] = &[
    // JVM / Android
    k("gradle", ".gradle/caches", ToolManaged, true, "per Gradle version (transforms, compiled scripts); Gradle trims it by its cleanup policy"),
    k("gradle", ".gradle/caches/modules-2", ToolManaged, false, "Gradle cleans it after unused days (lode sets the days)"),
    k("gradle", ".gradle/caches/build-cache-1", Regenerable, false, ""),
    k("gradle", ".gradle/caches/transforms-4", Regenerable, false, ""),
    k("gradle", ".gradle/wrapper/dists", Review, true, "`lode gc` drops versions no project uses"),
    k("gradle", ".gradle/daemon", Regenerable, true, "daemon logs"),
    k("maven", ".m2/repository", Review, false, "rm -rf ~/.m2/repository (re-downloads)"),
    k("android", ".android/avd", Review, true, "emulators: avdmanager delete avd -n NAME"),
    k("android", ".android/cache", Regenerable, false, ""),
    k("android-sdk", "Library/Android/sdk/system-images", Review, true, "sdkmanager --uninstall \"system-images;…\""),
    k("android-sdk", "Library/Android/sdk/ndk", Review, true, "sdkmanager --uninstall \"ndk;VERSION\""),
    k("android-sdk", "Library/Android/sdk/build-tools", Review, true, "sdkmanager --uninstall \"build-tools;VERSION\""),
    k("android-sdk", "Library/Android/sdk/platforms", Review, true, "sdkmanager --uninstall \"platforms;android-N\""),
    // Apple
    k("xcode", "Library/Developer/Xcode/DerivedData", Regenerable, true, ""),
    k("xcode", "Library/Developer/Xcode/Archives", Review, true, "old app archives (dSYMs for crash reports!)"),
    k("xcode", "Library/Developer/Xcode/iOS DeviceSupport", Review, true, "symbols per iOS version of devices you once plugged in"),
    k("xcode", "Library/Developer/CoreSimulator/Devices", Review, false, "xcrun simctl delete unavailable"),
    k("xcode", "Library/Developer/CoreSimulator/Caches", Regenerable, false, ""),
    k("cocoapods", "Library/Caches/CocoaPods", Regenerable, false, ""),
    k("cocoapods", ".cocoapods/repos", Review, false, "pod repo remove NAME"),
    // JavaScript
    k("npm", ".npm/_cacache", ToolManaged, false, "lode reuses it as download source"),
    k("npm", ".npm/_npx", Regenerable, true, ""),
    k("yarn", "Library/Caches/Yarn", Regenerable, false, ""),
    k("pnpm", "Library/pnpm/store", ToolManaged, false, "pnpm store prune"),
    k("bun", ".bun/install/cache", Regenerable, false, ""),
    k("node", ".nvm/versions/node", Review, true, "nvm uninstall VERSION"),
    k("playwright", "Library/Caches/ms-playwright", Review, true, "browsers; `npx playwright install` brings back what a project needs"),
    k("puppeteer", ".cache/puppeteer", Review, true, "browsers"),
    k("electron", "Library/Caches/electron", Regenerable, false, ""),
    k("deno", "Library/Caches/deno", Regenerable, false, ""),
    // Python
    k("pip", "Library/Caches/pip", Regenerable, false, ""),
    k("uv", ".cache/uv", Regenerable, false, ""),
    k("poetry", "Library/Caches/pypoetry", Regenerable, false, ""),
    k("conda", "miniconda3/pkgs", Regenerable, false, ""),
    k("huggingface", ".cache/huggingface/hub", Review, true, "models: huggingface-cli delete-cache"),
    k("torch", ".cache/torch", Review, true, ""),
    k("whisper", ".cache/whisper", Review, true, ""),
    // Rust / Go / .NET / PHP
    k("cargo", ".cargo/registry/cache", Regenerable, false, ""),
    k("cargo", ".cargo/registry/src", Regenerable, false, ""),
    k("cargo", ".cargo/git", Regenerable, false, ""),
    k("rustup", ".rustup/toolchains", Review, true, "rustup toolchain uninstall NAME"),
    k("go", "go/pkg/mod", ToolManaged, false, "`lode gc` drops versions in no go.sum"),
    k("go", "Library/Caches/go-build", ToolManaged, false, "Go trims entries unused for 5 days"),
    k("nuget", ".nuget/packages", ToolManaged, false, "`lode gc` drops versions no project restores"),
    k("composer", "Library/Caches/composer", Regenerable, false, ""),
    k("composer", ".composer/cache", Regenerable, false, ""),
    // Misc
    k("homebrew", "Library/Caches/Homebrew", Regenerable, false, "brew cleanup"),
    k("jetbrains", "Library/Caches/JetBrains", Regenerable, true, ""),
    k("docker", "Library/Containers/com.docker.docker/Data/vms", Review, false, "docker system prune -a"),
];

pub struct Item {
    pub tool: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub bytes: u64,
    pub newest: i64,
    pub hint: String,
}

/// Size and newest mtime of a tree, without following symlinks. Hard links
/// and clones count fully (that is what the tool "costs" if alone).
fn measure(p: &Path) -> (u64, i64) {
    let mut bytes = 0;
    let mut newest = 0i64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(md) = d.symlink_metadata() else { continue };
        let m = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0);
        newest = newest.max(m);
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        } else if md.is_file() {
            // Allocated blocks, not the nominal length: sparse disk images
            // (Docker, VMs) are mostly holes.
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                bytes += (md.blocks() * 512).min(md.len().max(md.blocks() * 512));
            }
            #[cfg(not(unix))]
            {
                bytes += md.len();
            }
        }
    }
    (bytes, newest)
}

fn measure_all(paths: Vec<(usize, PathBuf)>) -> Vec<(usize, PathBuf, u64, i64)> {
    let q = std::sync::Mutex::new(paths);
    let out = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| loop {
                let Some((i, p)) = q.lock().unwrap().pop() else { break };
                let (b, n) = measure(&p);
                out.lock().unwrap().push((i, p, b, n));
            });
        }
    });
    out.into_inner().unwrap()
}

pub fn scan() -> Vec<Item> {
    let h = dirs_home();
    let mut jobs: Vec<(usize, PathBuf)> = Vec::new();
    for (i, kn) in KNOWN.iter().enumerate() {
        let p = h.join(kn.path);
        if !p.exists() {
            continue;
        }
        if kn.split {
            if let Ok(rd) = std::fs::read_dir(&p) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    // A child that has its own entry is listed there.
                    let own = KNOWN.iter().any(|o| h.join(o.path) == e.path());
                    if !name.starts_with('.') && name != "CACHEDIR.TAG" && !own && !name.starts_with("journal") {
                        jobs.push((i, e.path()));
                    }
                }
            }
        } else {
            jobs.push((i, p));
        }
    }
    // Unknown big directories in the usual dumping grounds.
    let known_paths: Vec<PathBuf> = KNOWN.iter().map(|k| h.join(k.path)).collect();
    let covered = |p: &Path| known_paths.iter().any(|k| k.starts_with(p) || p.starts_with(k));
    let mut unknown: Vec<PathBuf> = Vec::new();
    for base in [h.join("Library/Caches"), h.join(".cache")] {
        if let Ok(rd) = std::fs::read_dir(&base) {
            unknown.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && !covered(p)));
        }
    }
    let skip_dot = [".Trash", ".lode", ".ssh", ".config", ".local", ".zsh_sessions", ".claude", ".git"];
    if let Ok(rd) = std::fs::read_dir(&h) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let p = e.path();
            if name.starts_with('.') && p.is_dir() && !skip_dot.contains(&name.as_str()) && !covered(&p) && name != ".cache" {
                unknown.push(p);
            }
        }
    }
    let base = KNOWN.len();
    jobs.extend(unknown.into_iter().map(|p| (base, p)));
    let mut items: Vec<Item> = measure_all(jobs)
        .into_iter()
        .filter_map(|(i, path, bytes, newest)| {
            if i == base {
                if bytes < 200_000_000 {
                    return None;
                }
                let tool = path.file_name().unwrap().to_string_lossy().to_string();
                return Some(Item { tool: format!("? {tool}"), path, kind: Review, bytes, newest, hint: "unknown to lode".into() });
            }
            let kn = &KNOWN[i];
            Some(Item { tool: kn.tool.into(), path, kind: kn.kind, bytes, newest, hint: kn.hint.into() })
        })
        .filter(|it| it.bytes > 0)
        .collect();
    annotate_android(&mut items);
    items.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    items
}

/// Emulators read their system image on every boot but never write it, so
/// the image's mtime says "installed", not "used". Mark images an AVD uses
/// and give them the AVD's last use.
fn annotate_android(items: &mut [Item]) {
    let avd_dir = dirs_home().join(".android/avd");
    let Ok(rd) = std::fs::read_dir(&avd_dir) else { return };
    let mut avds: Vec<(String, String, i64)> = Vec::new(); // (name, sysdir, last use)
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().map(|x| x == "avd").unwrap_or(false) {
            let Ok(cfg) = std::fs::read_to_string(p.join("config.ini")) else { continue };
            let sys = cfg.lines().find_map(|l| l.strip_prefix("image.sysdir.1=")).unwrap_or("").trim().to_string();
            let (_, last) = measure(&p);
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            avds.push((name, sys, last));
        }
    }
    for it in items.iter_mut() {
        if it.tool != "android-sdk" {
            continue;
        }
        let rel = it.path.strip_prefix(dirs_home().join("Library/Android/sdk")).map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
        if !rel.starts_with("system-images/") {
            continue;
        }
        let users: Vec<&(String, String, i64)> = avds.iter().filter(|a| a.1.starts_with(&format!("{rel}/"))).collect();
        if !users.is_empty() {
            it.newest = it.newest.max(users.iter().map(|u| u.2).max().unwrap_or(0));
            it.hint = format!("used by emulator {}", users.iter().map(|u| u.0.as_str()).collect::<Vec<_>>().join(", "));
        }
    }
}

pub fn ensure_table(db: &Db) -> Result<()> {
    db.c.execute_batch(
        "CREATE TABLE IF NOT EXISTS caches(
            path TEXT PRIMARY KEY, tool TEXT NOT NULL, bytes INTEGER NOT NULL, newest INTEGER NOT NULL,
            first_seen INTEGER NOT NULL, last_scan INTEGER NOT NULL, prev_bytes INTEGER NOT NULL DEFAULT 0)",
    )?;
    Ok(())
}

/// Store this scan; returns the previous size per path (for growth).
pub fn record(db: &Db, items: &[Item]) -> Result<std::collections::HashMap<String, (u64, i64)>> {
    ensure_table(db)?;
    let mut prev = std::collections::HashMap::new();
    {
        let mut st = db.c.prepare("SELECT path, bytes, last_scan FROM caches")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)?)))?;
        for r in rows.flatten() {
            prev.insert(r.0, (r.1, r.2));
        }
    }
    let t = now();
    for it in items {
        db.c.execute(
            "INSERT INTO caches(path, tool, bytes, newest, first_seen, last_scan, prev_bytes) VALUES(?1,?2,?3,?4,?5,?5,0)
             ON CONFLICT(path) DO UPDATE SET prev_bytes=bytes, bytes=?3, newest=?4, last_scan=?5, tool=?2",
            params![it.path.to_string_lossy(), it.tool, it.bytes as i64, it.newest, t],
        )?;
    }
    Ok(prev)
}

fn human(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.0} MB", b / 1e6)
    } else {
        format!("{:.0} kB", b / 1e3)
    }
}

fn age(t: i64) -> String {
    if t == 0 {
        return "?".into();
    }
    let d = (now() - t) / 86400;
    if d <= 0 {
        "today".into()
    } else {
        format!("{d}d")
    }
}

pub fn show(db: &Db, all: bool) -> Result<()> {
    let items = scan();
    let prev = record(db, &items)?;
    let total: u64 = items.iter().map(|i| i.bytes).sum();
    let h = dirs_home().to_string_lossy().to_string();
    println!("{:<13} {:<12} {:>9} {:>7} {:>9}  path", "tool", "kind", "size", "written", "growth");
    let mut by_kind = [0u64; 3];
    for it in &items {
        let ki = it.kind as usize;
        by_kind[ki] += it.bytes;
        if !all && it.bytes < 100_000_000 {
            continue;
        }
        let growth = match prev.get(&*it.path.to_string_lossy()) {
            Some((b, _)) if it.bytes > *b + 10_000_000 => format!("+{}", human(it.bytes - b)),
            Some((b, _)) if *b > it.bytes + 10_000_000 => format!("-{}", human(b - it.bytes)),
            Some(_) => "".into(),
            None => "new".into(),
        };
        let p = it.path.to_string_lossy().replacen(&h, "~", 1);
        let hint = if it.hint.is_empty() { String::new() } else { format!("   ({})", it.hint) };
        println!("{:<13} {:<12} {:>9} {:>7} {:>9}  {p}{hint}", it.tool, it.kind.label(), human(it.bytes), age(it.newest), growth);
    }
    if !all {
        println!("  (entries under 100 MB hidden; lode caches --all)");
    }
    println!(
        "\n{} in caches: {} regenerable (`lode caches clean`), {} to review, {} trimmed by their tools",
        human(total),
        human(by_kind[Kind::Regenerable as usize]),
        human(by_kind[Kind::Review as usize]),
        human(by_kind[Kind::ToolManaged as usize]),
    );
    Ok(())
}

/// Gradle 8+ trims its own caches by its access journal; this init script
/// makes it do so with lode's policy and on every build.
fn gradle_policy(days: u64, dry: bool) -> Option<String> {
    let gh = std::env::var_os("GRADLE_USER_HOME").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".gradle"));
    if !gh.exists() {
        return None;
    }
    let f = gh.join("init.d/lode-cache-cleanup.gradle");
    let body = format!(
        "// Written by lode (`lode caches clean`). Gradle 8+ removes cache entries it\n\
         // has not used for the given days, based on its own access journal.\n\
         beforeSettings {{ settings ->\n    if (GradleVersion.current() >= GradleVersion.version('8.0')) {{\n        settings.caches {{\n            \
         cleanup = Cleanup.ALWAYS\n            releasedWrappers.removeUnusedEntriesAfterDays = {d}\n            \
         snapshotWrappers.removeUnusedEntriesAfterDays = 7\n            downloadedResources.removeUnusedEntriesAfterDays = {d}\n            \
         createdResources.removeUnusedEntriesAfterDays = 7\n            buildCache.removeUnusedEntriesAfterDays = 7\n        }}\n    }}\n}}\n",
        d = days
    );
    if std::fs::read_to_string(&f).ok().as_deref() == Some(body.as_str()) {
        return None;
    }
    if !dry {
        let _ = std::fs::create_dir_all(f.parent().unwrap());
        let _ = std::fs::write(&f, body);
    }
    Some(format!("gradle: {} cleanup policy ({} days) in {}", if dry { "would set" } else { "set" }, days, f.display()))
}

pub fn clean(db: &Db, apply: bool, only: Option<&str>) -> Result<()> {
    let pol = Policy::from_env();
    let cut = now() - pol.cold_days as i64 * 86400;
    let items = scan();
    record(db, &items)?;
    let h = dirs_home().to_string_lossy().to_string();
    let mut freed = 0u64;
    for it in &items {
        // Regenerable and not written to for the cold period. Docker's disk
        // image and the like are "review", never touched here.
        if it.kind != Kind::Regenerable || it.newest >= cut || only.map(|o| o != it.tool).unwrap_or(false) {
            continue;
        }
        let p = it.path.to_string_lossy().replacen(&h, "~", 1);
        println!("  {} {:>9}  {p} ({}, {} idle)", if apply { "rm" } else { "would rm" }, human(it.bytes), it.tool, age(it.newest));
        if apply {
            let r = if it.path.is_dir() { std::fs::remove_dir_all(&it.path) } else { std::fs::remove_file(&it.path) };
            if let Err(e) = r {
                eprintln!("    warning: {e}");
                continue;
            }
        }
        freed += it.bytes;
    }
    if only.map(|o| o == "gradle").unwrap_or(true) {
        match gradle_policy(pol.cold_days, !apply) {
            Some(msg) => println!("  {msg}"),
            None => println!("  gradle: cleanup policy already in place"),
        }
    }
    println!(
        "{} {} of regenerable caches idle for more than {} days{}",
        if apply { "freed" } else { "would free" },
        human(freed),
        pol.cold_days,
        if apply { "" } else { "  (dry run; add --apply)" }
    );
    Ok(())
}

fn gradle_home() -> PathBuf {
    std::env::var_os("GRADLE_USER_HOME").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".gradle"))
}

/// Gradle version a project's wrapper pins, e.g. "8.14.3".
pub fn wrapper_version(root: &Path) -> Option<String> {
    let s = std::fs::read_to_string(root.join("gradle/wrapper/gradle-wrapper.properties")).ok()?;
    let url = s.lines().find_map(|l| l.trim().strip_prefix("distributionUrl="))?;
    let file = url.rsplit('/').next()?.trim_end_matches(".zip");
    let v = file.strip_prefix("gradle-")?;
    Some(v.rsplit_once('-').map(|x| x.0).unwrap_or(v).to_string())
}

/// `lode gradle`: what ~/.gradle holds, per Gradle version and project.
pub fn gradle_report(db: &Db) -> Result<()> {
    let gh = gradle_home();
    let h = dirs_home().to_string_lossy().to_string();
    let short = |p: &Path| p.to_string_lossy().replacen(&h, "~", 1);
    let mut projects: Vec<(String, Option<String>, i64)> = Vec::new();
    for p in db.projects()? {
        if p.eco == "gradle" && Path::new(&p.path).exists() {
            projects.push((p.path.clone(), wrapper_version(Path::new(&p.path)), p.last_used));
        }
    }
    let mut versions: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(gh.join("caches")) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            if n.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) && n.contains('.') {
                versions.push(n);
            }
        }
    }
    for (_, v, _) in &projects {
        if let Some(v) = v {
            if !versions.contains(v) {
                versions.push(v.clone());
            }
        }
    }
    versions.sort();
    println!("Gradle user home {} \n", short(&gh));
    let mut per_version: Vec<(String, u64)> = Vec::new();
    for v in &versions {
        let (cb, cn) = measure(&gh.join("caches").join(v));
        let (tb, _) = measure(&gh.join("caches").join(v).join("transforms"));
        let dist = std::fs::read_dir(gh.join("wrapper/dists"))
            .ok()
            .and_then(|rd| rd.flatten().find(|e| e.file_name().to_string_lossy().starts_with(&format!("gradle-{v}-"))))
            .map(|e| measure(&e.path()).0)
            .unwrap_or(0);
        let (db_, _) = measure(&gh.join("daemon").join(v));
        let users: Vec<&(String, Option<String>, i64)> = projects.iter().filter(|p| p.1.as_deref() == Some(v.as_str())).collect();
        let total = cb + dist + db_;
        per_version.push((v.clone(), total));
        println!(
            "Gradle {v}: {}  (caches {} of which transforms {}, distribution {}, daemon logs {}), last write {}",
            human(total),
            human(cb),
            human(tb),
            human(dist),
            human(db_),
            age(cn)
        );
        if users.is_empty() {
            println!("    used by no registered project -> `lode gc` removes it");
        }
        for u in users {
            println!("    {}  (last use {})", short(Path::new(&u.0)), age(u.2));
        }
    }
    let no_wrapper: Vec<&(String, Option<String>, i64)> = projects.iter().filter(|p| p.1.is_none()).collect();
    if !no_wrapper.is_empty() {
        println!("without wrapper (version unknown):");
        for u in no_wrapper {
            println!("    {}", short(Path::new(&u.0)));
        }
    }
    let m2 = gh.join("caches/modules-2/files-2.1");
    let (mb, _) = measure(&gh.join("caches/modules-2"));
    println!("\nDownloaded dependencies (shared by all versions): {}", human(mb));
    let mut groups: Vec<(String, u64)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&m2) {
        let paths: Vec<(usize, PathBuf)> = rd.flatten().map(|e| (0, e.path())).collect();
        for (_, p, b, _) in measure_all(paths) {
            groups.push((p.file_name().unwrap().to_string_lossy().to_string(), b));
        }
    }
    groups.sort_by(|a, b| b.1.cmp(&a.1));
    for (g, b) in groups.iter().take(8) {
        println!("    {:>9}  {g}", human(*b));
    }
    let policy = gh.join("init.d/lode-cache-cleanup.gradle").exists();
    println!(
        "\ncleanup policy: {}",
        if policy { "set by lode (Gradle trims by its own access journal)" } else { "Gradle defaults; `lode caches clean --only gradle --apply` sets lode's" }
    );
    if per_version.len() > 1 {
        let target = versions.last().unwrap().clone();
        let rest: u64 = per_version.iter().filter(|x| x.0 != target).map(|x| x.1).sum();
        println!(
            "hint: every Gradle version keeps its own transforms of the same libraries. Moving all projects to Gradle {} would free about {}.",
            versions.last().unwrap(),
            human(rest)
        );
    }
    Ok(())
}
