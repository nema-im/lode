//! lode: one store for npm, pip and cargo projects.

mod caches;
mod compose;
mod db;
mod eco;
mod home;
mod models;
mod npm;
mod other;
mod registry;
mod store;
mod tools;

use anyhow::{bail, Context, Result};
use db::Db;
use home::{now, Home, Policy};
use std::path::{Path, PathBuf};

const HELP: &str = "lode - one store for npm, bun, pnpm, yarn, python, cargo, composer, cocoapods, gradle, go and .net projects

USAGE
  lode install [DIR] [--omit-dev] [--ignore-scripts] [--only npm,python,...] [--platform P] [-j N]
                         install from the lockfile(s) found in DIR
  lode run SCRIPT [ARGS]  restore if needed, mark used, run (npm run / uv run / cargo run)
  lode exec CMD [ARGS]    restore if needed, mark used, run CMD in the project
  lode scan DIR...        register every project below DIR (nothing is changed)
  lode adopt DIR... [--apply]
                         move every npm project below DIR onto the shared store
                         (dry run without --apply; projects in use are skipped)
  lode caches [--all]     every tool's cache on this machine: size, last write, growth
  lode caches clean [--apply] [--only TOOL]
                         delete regenerable caches idle > LODE_COLD_DAYS, set Gradle's cleanup policy
  lode model get ORG/NAME[@REV] [--include GLOB]
                         download into the Hugging Face cache (standard layout), print its path
  lode model use ORG/NAME[@REV]
                         declare a model in this project's lode.toml and fetch it
  lode model list         cached models, size, last use, which projects declare them
  lode model rm ORG/NAME  remove a model from the cache
  lode tools [list]       toolchains lode provisioned (node, bun, uv, php, ...): size, last use, projects
  lode tools which NAME   the tool this project gets (version, origin, why), fetched if needed
  lode tools install NAME[@VERSION]
                         provision a tool for this project (or that version) now
  lode tools rm NAME[@VERSION]
                         remove provisioned tool versions
  lode gradle             Gradle versions, which project uses which, what ~/.gradle holds
  lode status             store size, projects, what is cold
  lode gc [--dry-run]     evict cold projects and unused packages
  lode touch [DIR]        mark the project containing DIR as used
  lode forget [DIR]       remove a project from the ledger
  lode hook zsh|bash      shell hook: marks projects used when you cd into them

ENVIRONMENT
  LODE_HOME               state directory (default ~/.lode)
  LODE_COLD_DAYS          evict a project's node_modules/.venv/target after N idle days (60)
  LODE_UNREFERENCED_DAYS  drop packages no active project uses after N days (14)
  LODE_MAX_STORE_GB       cap the store, least recently used first
  LODE_LINK               clone | hardlink | copy (default: clone on macOS, hardlink elsewhere)
  LODE_MIRROR             registry mirror tried first (e.g. a proxy on the CI runner)
  LODE_AUTO_RESTORE=1     the shell hook restores evicted projects on cd
  LODE_TOOLS              auto (system tool if it matches the pin, else lode's) | lode | system
  LODE_<TOOL>_VERSION     override a project's pin, e.g. LODE_NODE_VERSION=22
  LODE_TOOLS_STRICT=1     refuse tool downloads without a published checksum (static PHP)
  LODE_ALLOW_STALE_LOCK=1 install a package-lock.json / uv.lock that is out of sync
";

fn main() {
    // `lode status | head` must end quietly, not panic on a closed pipe.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("lode: {e:#}");
        std::process::exit(1);
    }
}

fn abs(p: &str) -> Result<PathBuf> {
    let p = Path::new(p);
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) };
    Ok(p.canonicalize().unwrap_or(p))
}

fn ecosystems(root: &Path) -> Vec<&'static str> {
    eco::detect(root)
}

/// Walk up from `dir` to the first directory that is a project.
fn project_root(dir: &Path) -> Option<PathBuf> {
    let mut d = Some(dir);
    while let Some(x) = d {
        if !ecosystems(x).is_empty() {
            return Some(x.to_path_buf());
        }
        d = x.parent();
    }
    None
}

fn human(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else if b >= 1e3 {
        format!("{:.0} kB", b / 1e3)
    } else {
        format!("{b:.0} B")
    }
}

fn days(secs: i64) -> String {
    let d = secs / 86400;
    if d == 0 {
        "today".into()
    } else {
        format!("{d}d ago")
    }
}

/// Bytes of a directory tree; files with several links are counted once.
fn dir_size(p: &Path) -> u64 {
    let mut seen = std::collections::HashSet::new();
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.path().symlink_metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if md.nlink() > 1 && !seen.insert((md.dev(), md.ino())) {
                        continue;
                    }
                }
                total += md.len();
            }
        }
    }
    let _ = &mut seen;
    total
}

fn flag(args: &[String], f: &str) -> bool {
    args.iter().any(|a| a == f)
}

fn opt<'a>(args: &'a [String], f: &str) -> Option<&'a str> {
    args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn positional(args: &[String]) -> Vec<&String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        if a == "-j" || a == "--only" || a == "--platform" {
            skip = true;
            continue;
        }
        if !a.starts_with('-') {
            out.push(a);
        }
    }
    out
}

fn run(args: &[String]) -> Result<()> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");
    let rest = if args.is_empty() { &[][..] } else { &args[1..] };
    match cmd {
        "install" | "i" | "restore" => {
            let dir = abs(positional(rest).first().map(|s| s.as_str()).unwrap_or("."))?;
            let o = npm::InstallOpts {
                omit_dev: flag(rest, "--omit-dev") || flag(rest, "--production"),
                ignore_scripts: flag(rest, "--ignore-scripts"),
                jobs: opt(rest, "-j").and_then(|s| s.parse().ok()).unwrap_or(16),
                quiet: flag(rest, "-q"),
                platforms: rest
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i > 0 && rest[i - 1] == "--platform")
                    .flat_map(|(_, v)| v.split(',').map(String::from).collect::<Vec<_>>())
                    .map(|v| npm::Platform::parse(&v).with_context(|| format!("bad platform `{v}` (e.g. host, darwin-arm64, linux-arm64-musl, linux-x64-gnu)")))
                    .collect::<Result<_>>()?,
                container_image: None,
            };
            // --only npm,python: just these ecosystems of the directory.
            let only: Option<Vec<&str>> = opt(rest, "--only").map(|v| v.split(',').collect());
            install_some(&dir, &o, only.as_deref())
        }
        "run" | "exec" => {
            if rest.is_empty() {
                bail!("usage: lode {cmd} ...");
            }
            let here = std::env::current_dir()?;
            let root = project_root(&here).context("not inside a project (no lockfile found)")?;
            ensure(&root)?;
            let eco = ecosystems(&root);
            let home = Home::open()?;
            let get = |t: &str| tools::get(&home, &root, t);
            let mut c = if cmd == "exec" {
                let mut c = std::process::Command::new(&rest[0]);
                c.args(&rest[1..]);
                // The project's tools on PATH, so `lode exec node x.js` gets the pinned node.
                for e in &eco {
                    for t in tools::for_ecosystem(e, &root) {
                        match get(t) {
                            Ok(t) => t.apply(&mut c),
                            Err(err) => eprintln!("lode: {err:#}"),
                        }
                    }
                }
                c
            } else if eco.contains(&npm::ECO) {
                let mut c = get("node")?.sibling("npm");
                c.arg("run").args(rest);
                c
            } else if let Some(t) = ["bun", "pnpm", "yarn"].into_iter().find(|t| eco.contains(t)) {
                let mut c = get(t)?.command();
                c.arg("run").args(rest);
                c
            } else if eco.contains(&"python") {
                let mut c = get("uv")?.command();
                c.arg("run").args(rest);
                c
            } else if eco.contains(&"cargo") {
                let mut c = get("cargo")?.command();
                c.arg("run").arg("--").args(rest);
                c
            } else {
                bail!("`lode run` knows npm, bun, pnpm, yarn, python and cargo projects; use `lode exec CMD`");
            };
            if eco.iter().any(|e| matches!(*e, "npm" | "bun" | "yarn" | "pnpm")) {
                // npm-style PATH so `lode exec tsc` finds local bins.
                let bin = root.join("node_modules/.bin");
                let path = c.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v.map(|v| v.to_os_string())).or_else(|| std::env::var_os("PATH")).unwrap_or_default();
                let mut paths = vec![bin];
                paths.extend(std::env::split_paths(&path));
                c.env("PATH", std::env::join_paths(paths)?);
            }
            let st = c.current_dir(&here).status()?;
            std::process::exit(st.code().unwrap_or(1));
        }
        "touch" => {
            let dir = abs(positional(rest).first().map(|s| s.as_str()).unwrap_or("."))?;
            touch(&dir, flag(rest, "--quiet"))
        }
        "scan" => {
            let dirs = positional(rest);
            if dirs.is_empty() {
                bail!("usage: lode scan DIR...");
            }
            let home = Home::open()?;
            let db = Db::open(&home.db())?;
            let mut n = 0;
            for d in dirs {
                n += scan(&db, &abs(d)?)?;
            }
            println!("registered {n} project(s); see `lode status`");
            Ok(())
        }
        "adopt" => {
            let dirs = positional(rest);
            if dirs.is_empty() {
                bail!("usage: lode adopt DIR... [--apply]");
            }
            let dirs: Vec<PathBuf> = dirs.iter().map(|d| abs(d)).collect::<Result<_>>()?;
            adopt(&dirs, flag(rest, "--apply"))
        }
        "caches" => {
            let home = Home::open()?;
            let db = Db::open(&home.db())?;
            if rest.first().map(|s| s.as_str()) == Some("clean") {
                caches::clean(&db, flag(rest, "--apply"), opt(rest, "--only"))
            } else {
                caches::show(&db, flag(rest, "--all"))
            }
        }
        "model" | "models" => {
            let home = Home::open()?;
            let db = Db::open(&home.db())?;
            let sub = rest.first().map(|s| s.as_str()).unwrap_or("list");
            let args: Vec<String> = rest.iter().skip(1).cloned().collect();
            let includes: Vec<String> = args
                .iter()
                .enumerate()
                .filter(|(i, _)| *i > 0 && args[i - 1] == "--include")
                .map(|(_, a)| a.clone())
                .collect();
            let spec = args.iter().enumerate().find(|(i, a)| !a.starts_with('-') && (*i == 0 || args[i - 1] != "--include")).map(|(_, a)| a.clone());
            match sub {
                "list" | "ls" => models::list(&db),
                "get" | "path" => {
                    let spec = spec.context("usage: lode model get ORG/NAME[@REV] [--include GLOB]...")?;
                    let snap = models::get_model(&db, &spec, &includes, sub == "path")?;
                    if let Some(root) = project_root(&std::env::current_dir()?) {
                        let _ = db.touch_project(&root.to_string_lossy(), models::ECO, None);
                    }
                    println!("{}", snap.display());
                    Ok(())
                }
                "use" => {
                    let spec = spec.context("usage: lode model use ORG/NAME[@REV]")?;
                    let here = std::env::current_dir()?;
                    let root = project_root(&here).unwrap_or(here);
                    models::declare(&root, &spec)?;
                    drop(db);
                    install_some(&root, &npm::InstallOpts { omit_dev: false, ignore_scripts: false, jobs: 16, quiet: false, platforms: vec![], container_image: None }, Some(&["models"]))?;
                    println!("declared {spec} in {}", root.join("lode.toml").display());
                    Ok(())
                }
                "rm" | "remove" => models::remove(&db, &spec.context("usage: lode model rm ORG/NAME")?),
                other => bail!("unknown `lode model {other}`; use get, path, use, list or rm"),
            }
        }
        "tools" | "tool" => tools_cmd(rest),
        "gradle" => {
            let home = Home::open()?;
            let db = Db::open(&home.db())?;
            caches::gradle_report(&db)
        }
        "status" | "st" => status(flag(rest, "--all")),
        "gc" => gc(flag(rest, "--dry-run") || flag(rest, "-n")),
        "forget" => {
            let dir = abs(positional(rest).first().map(|s| s.as_str()).unwrap_or("."))?;
            let home = Home::open()?;
            let db = Db::open(&home.db())?;
            for eco in eco::ALL {
                db.forget_project(&dir.to_string_lossy(), eco)?;
            }
            tools::forget(&db, &dir.to_string_lossy())?;
            Ok(())
        }
        "hook" => {
            let sh = rest.first().map(|s| s.as_str()).unwrap_or("zsh");
            match sh {
                "zsh" => println!(
                    "_lode_chpwd() {{ command lode touch --quiet \"$PWD\" }}\nautoload -U add-zsh-hook\nadd-zsh-hook chpwd _lode_chpwd"
                ),
                "bash" => println!(
                    "_lode_prompt() {{ if [ \"$PWD\" != \"$_LODE_LAST\" ]; then _LODE_LAST=\"$PWD\"; command lode touch --quiet \"$PWD\"; fi; }}\nPROMPT_COMMAND=\"_lode_prompt${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}\""
                ),
                _ => bail!("unknown shell {sh}"),
            }
            Ok(())
        }
        "help" | "-h" | "--help" => {
            print!("{HELP}");
            Ok(())
        }
        "--version" | "-V" => {
            println!("lode {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => bail!("unknown command `{other}`; see `lode help`"),
    }
}


fn install_some(dir: &Path, o: &npm::InstallOpts, only: Option<&[&str]>) -> Result<()> {
    let home = Home::open()?;
    let mut db = Db::open(&home.db())?;
    let mut ecos = ecosystems(dir);
    if ecos.is_empty() {
        bail!("no lockfile or project file lode knows in {}", dir.display());
    }
    if let Some(only) = only {
        ecos.retain(|e| only.contains(e));
    }
    let key = dir.to_string_lossy().to_string();
    for eco in ecos {
        let t0 = std::time::Instant::now();
        match eco {
            npm::ECO => {
                let auth = registry::Auth::load(dir);
                // Platforms: given > detected (container/lode.toml), plus
                // whatever this tree was installed for before.
                let mut o2 = npm::InstallOpts {
                    platforms: o.platforms.clone(),
                    container_image: compose::container(dir).map(|c| c.2),
                    ..*o
                };
                let mut why = "given".to_string();
                if o2.platforms.is_empty() {
                    let (det, w) = npm::detect_platforms(dir);
                    why = w;
                    o2.platforms = det;
                    let stored = npm::stored_platforms(dir);
                    // First lode install: keep what the current tree serves.
                    let existing = if stored.is_empty() { npm::existing_platforms(dir) } else { vec![] };
                    for p in stored.into_iter().chain(existing) {
                        if !o2.platforms.contains(&p) {
                            o2.platforms.push(p);
                        }
                    }
                }
                let r = npm::install(&home, &auth, dir, &o2)?;
                db.set_refs(&key, eco, &r.refs)?;
                if !o.quiet {
                    println!("npm: for {} ({why})", r.platforms.join(" + "));
                    if !r.deferred.is_empty() {
                        println!("npm: install scripts left for the container: {} (node_modules/.lode-rebuild)", r.deferred.join(", "));
                    }
                    println!(
                        "npm: {} packages ({} new, {} fetched{}){} in {:.1}s",
                        r.packages,
                        r.fetched,
                        human(r.fetched_bytes),
                        if r.skipped_platform > 0 { format!(", {} other-platform skipped", r.skipped_platform) } else { String::new() },
                        if r.rebuilt.is_empty() { String::new() } else { format!(", {} rebuilt", r.rebuilt.len()) },
                        t0.elapsed().as_secs_f64()
                    );
                }
            }
            "python" => {
                let venv = other::python_install(&home, dir, o.omit_dev, o.quiet)?;
                db.set_project_dir(&key, eco, &venv.to_string_lossy())?;
                if !o.quiet {
                    println!("python: synced in {:.1}s", t0.elapsed().as_secs_f64());
                }
            }
            "cargo" => {
                other::cargo_install(&home, dir, o.quiet)?;
                if !o.quiet {
                    println!("cargo: fetched in {:.1}s", t0.elapsed().as_secs_f64());
                }
            }
            "models" => {
                models::install_project(&mut db, dir, o.quiet)?;
                if !o.quiet {
                    println!("models: {} declared, present in {:.1}s", models::declared(dir).len(), t0.elapsed().as_secs_f64());
                }
            }
            other_eco => {
                eco::install(&home, dir, other_eco, o.quiet)?;
                let mut extra = String::new();
                if eco::absorbs(other_eco) {
                    let (idx, shared) = eco::absorb(&home, dir, other_eco)?;
                    db.set_refs(&key, other_eco, &[(idx.key.clone(), idx.bytes())])?;
                    extra = format!(", {} files absorbed, {} shared", idx.files.len(), human(shared));
                }
                if !o.quiet {
                    println!("{other_eco}: installed{extra} in {:.1}s", t0.elapsed().as_secs_f64());
                }
            }
        }
        db.touch_project(&key, eco, None)?;
        db.set_state(&key, eco, "flowing")?;
    }
    Ok(())
}

/// Restore whatever is missing, then mark everything used.
fn ensure(root: &Path) -> Result<()> {
    let home = Home::open()?;
    let db = Db::open(&home.db())?;
    let key = root.to_string_lossy().to_string();
    let mut need: Vec<&str> = Vec::new();
    for eco in ecosystems(root) {
        let current = match eco {
            // Running something here needs this machine's native packages too.
            npm::ECO => npm::is_current(root) && npm::stored_platforms(root).iter().any(|p| p.is_host()),
            "python" => other::recorded_venv(&db, root).join("pyvenv.cfg").exists(),
            "cargo" => true, // cargo rebuilds target/ on its own
            "models" => models::is_current(root),
            e => eco::is_current(root, e),
        };
        if !current {
            need.push(eco);
        }
    }
    drop(db);
    if !need.is_empty() {
        eprintln!("lode: restoring {} ({})", root.display(), need.join(", "));
        let mut platforms = Vec::new();
        if need.contains(&npm::ECO) {
            let (det, _) = npm::detect_platforms(root);
            platforms = det;
            for p in npm::stored_platforms(root).into_iter().chain([npm::Platform::host()]) {
                if !platforms.contains(&p) {
                    platforms.push(p);
                }
            }
        }
        let o = npm::InstallOpts { omit_dev: false, ignore_scripts: false, jobs: 16, quiet: false, platforms, container_image: None };
        install_some(root, &o, Some(&need))?;
    }
    let db = Db::open(&home.db())?;
    for eco in ecosystems(root) {
        db.touch_project(&key, eco, None)?;
        db.touch_refs(&key, eco)?;
    }
    Ok(())
}

fn touch(dir: &Path, quiet: bool) -> Result<()> {
    let Some(root) = project_root(dir) else { return Ok(()) };
    let home = Home::open()?;
    let db = Db::open(&home.db())?;
    let key = root.to_string_lossy().to_string();
    let mut ebbed = false;
    let mut known = false;
    for eco in ecosystems(&root) {
        if let Some(p) = db.project(&key, eco)? {
            known = true;
            ebbed |= p.state == "ebbed";
            db.touch_project(&key, eco, None)?;
            db.touch_refs(&key, eco)?;
        }
    }
    if known && ebbed {
        if std::env::var("LODE_AUTO_RESTORE").as_deref() == Ok("1") {
            drop(db);
            return ensure(&root);
        }
        eprintln!("lode: this project was evicted to save space; `lode install` restores it");
    } else if !known && !quiet {
        eprintln!("lode: {} is not registered (run `lode install` or `lode scan`)", root.display());
    }
    Ok(())
}

const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", ".venv", "venv", ".next", "dist", "build", "Pods", ".gradle"];

fn mtime(p: &Path) -> Option<i64> {
    let m = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
}

/// Best guess of when a project was last used before lode knew it.
fn guess_last_used(root: &Path, eco: &str) -> i64 {
    let mut cands: Vec<PathBuf> = vec![root.join(".git/index"), root.join(".git/HEAD")];
    cands.extend(eco::lockfiles(eco).iter().map(|f| root.join(f)));
    // A repo-level .git one or two levels up also counts.
    for up in [root.parent(), root.parent().and_then(|p| p.parent())].into_iter().flatten() {
        cands.push(up.join(".git/index"));
    }
    cands.iter().filter_map(|p| mtime(p)).max().unwrap_or(0)
}

fn scan(db: &Db, dir: &Path) -> Result<usize> {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let ecos = ecosystems(&d);
        for eco in &ecos {
            let key = d.to_string_lossy().to_string();
            if db.project(&key, eco)?.is_none() {
                db.touch_project(&key, eco, Some(guess_last_used(&d, eco)))?;
                n += 1;
            }
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            }
        }
    }
    Ok(n)
}

/// Working directories of all running processes (to avoid swapping
/// node_modules under a running dev server).
fn busy_dirs() -> Vec<PathBuf> {
    let out = std::process::Command::new("lsof").args(["-a", "-d", "cwd", "-Fn"]).output();
    let Ok(out) = out else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix('n'))
        .map(PathBuf::from)
        .collect()
}

fn free_bytes(p: &Path) -> u64 {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = CString::new(p.as_os_str().as_bytes()).unwrap();
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
            return st.f_bavail as u64 * st.f_frsize as u64;
        }
    }
    0
}

fn find_projects(dir: &Path, out: &mut Vec<(PathBuf, &'static str)>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in ecosystems(&d) {
            if e == "npm" || eco::absorbs(e) {
                out.push((d.clone(), e));
            }
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if SKIP_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                continue;
            }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            }
        }
    }
}

/// Move existing projects onto the store. npm projects are re-laid out
/// from their lockfile (same versions, every file shared; npm's cache makes
/// it mostly offline). Bun, Yarn, Composer and CocoaPods trees are absorbed
/// in place: the files stay, but identical ones now share their blocks.
fn adopt(dirs: &[PathBuf], apply: bool) -> Result<()> {
    let home = Home::open()?;
    let mut db = Db::open(&home.db())?;
    let mut projects = Vec::new();
    for d in dirs {
        find_projects(d, &mut projects);
    }
    projects.sort();
    let busy = busy_dirs();
    let (mut done, mut skipped, mut failed) = (0, 0, 0);
    let mut before_total = 0u64;
    let free0 = free_bytes(&home.root);
    for (p, e) in &projects {
        let show = p.to_string_lossy().replacen(&home::dirs_home().to_string_lossy().to_string(), "~", 1);
        let art = artifacts(&db, p, e);
        let why = if *e == "npm" && npm::is_current(p) {
            Some("already on lode")
        } else if art.is_empty() {
            Some("nothing installed (`lode install` when needed)")
        } else if busy.iter().any(|b| b.starts_with(p)) {
            Some("in use by a running process")
        } else if *e == "npm" && npm::read_lockfile(p).is_err() {
            Some("lockfile v1 (run `npm install --lockfile-version 3` once)")
        } else {
            None
        };
        if let Some(w) = why {
            skipped += 1;
            println!("  skip  {e:<8} {show}: {w}");
            continue;
        }
        let size: u64 = art.iter().map(|a| dir_size(a)).sum();
        before_total += size;
        if !apply {
            println!("  adopt {e:<8} {:>9}  {show}", human(size));
            done += 1;
            continue;
        }
        let key = p.to_string_lossy().to_string();
        let r = if *e == "npm" {
            let o = npm::InstallOpts { omit_dev: false, ignore_scripts: false, jobs: 16, quiet: true, platforms: vec![], container_image: None };
            install_some(p, &o, Some(&["npm"]))
        } else {
            eco::absorb(&home, p, e).and_then(|(idx, _)| {
                db.set_refs(&key, e, &[(idx.key.clone(), idx.bytes())])?;
                db.touch_project(&key, e, Some(guess_last_used(p, e)))?;
                Ok(())
            })
        };
        match r {
            Ok(()) => {
                done += 1;
                println!("  ok    {e:<8} {:>9}  {show}", human(size));
            }
            Err(err) => {
                failed += 1;
                println!("  FAIL  {e:<8} {show}: {err:#}");
            }
        }
    }
    if apply {
        let freed = free_bytes(&home.root) as i64 - free0 as i64;
        println!(
            "adopted {done}, skipped {skipped}, failed {failed}; they held {}, free disk space changed by {}{}",
            human(before_total),
            if freed >= 0 { "+" } else { "-" },
            human(freed.unsigned_abs())
        );
    } else {
        println!("would adopt {done} project(s) holding {}; skipped {skipped}. Run again with --apply.", human(before_total));
    }
    Ok(())
}

fn artifacts(db: &Db, root: &Path, eco: &str) -> Vec<PathBuf> {
    match eco {
        "npm" => npm::artifact_dirs(root),
        "python" | "cargo" => other::artifact_dirs(db, root, eco),
        e => eco::artifact_dirs(root, e),
    }
}

fn status(all: bool) -> Result<()> {
    let home = Home::open()?;
    let db = Db::open(&home.db())?;
    let pol = Policy::from_env();
    let (files, bytes) = store::store_size(&home);
    let (npk, _) = db.count_packages()?;
    let projects = db.projects()?;
    println!("store {}  ({} files, {} package versions)  at {}", human(bytes), files, npk, home.root.display());
    if let Some(t) = tools::summary(&db) {
        println!("{t}");
    }
    let t = now();
    let cold_cut = t - pol.cold_days as i64 * 86400;
    let (mut hot, mut cold, mut ebbed, mut cold_bytes) = (0, 0, 0, 0u64);
    println!("\n{:<9} {:<7} {:>10} {:>10}  project", "state", "eco", "last use", "on disk");
    for p in &projects {
        let root = Path::new(&p.path);
        let art = artifacts(&db, root, &p.eco);
        let is_cold = p.state == "flowing" && p.last_used < cold_cut && !art.is_empty();
        let size: u64 = if all || is_cold { art.iter().map(|a| dir_size(a)).sum() } else { 0 };
        let state = if p.state == "ebbed" {
            ebbed += 1;
            "ebbed"
        } else if is_cold {
            cold += 1;
            cold_bytes += size;
            "cold"
        } else {
            hot += 1;
            "flowing"
        };
        if all || state != "flowing" || hot <= 15 {
            let disk = if size > 0 { human(size) } else if art.is_empty() { "-".into() } else { "".into() };
            println!("{:<9} {:<7} {:>10} {:>10}  {}", state, p.eco, days(t - p.last_used), disk, p.path);
        }
    }
    if hot > 15 && !all {
        println!("  … {} more flowing (lode status --all)", hot - 15);
    }
    println!(
        "\n{} flowing, {} cold (idle > {}d, {} reclaimable with `lode gc`), {} ebbed",
        hot,
        cold,
        pol.cold_days,
        human(cold_bytes),
        ebbed
    );
    Ok(())
}

fn gc(dry: bool) -> Result<()> {
    let home = Home::open()?;
    let db = Db::open(&home.db())?;
    let pol = Policy::from_env();
    let t = now();
    let verb = if dry { "would free" } else { "freed" };

    // 1. Cold projects: drop node_modules / .venv / target, keep the lockfile.
    let cold_cut = t - pol.cold_days as i64 * 86400;
    let mut proj_bytes = 0u64;
    let mut nproj = 0;
    for p in db.projects()? {
        if p.state != "flowing" || p.last_used >= cold_cut {
            continue;
        }
        let root = Path::new(&p.path);
        if !root.exists() {
            if !dry {
                db.forget_project(&p.path, &p.eco)?;
            }
            continue;
        }
        let art = artifacts(&db, root, &p.eco);
        if art.is_empty() {
            continue;
        }
        let size: u64 = art.iter().map(|a| dir_size(a)).sum();
        println!("  cold {:>9}  {} ({}, {})", human(size), p.path, p.eco, days(t - p.last_used));
        if !dry {
            for a in &art {
                std::fs::remove_dir_all(a).with_context(|| format!("removing {}", a.display()))?;
            }
            db.set_state(&p.path, &p.eco, "ebbed")?;
        }
        proj_bytes += size;
        nproj += 1;
    }

    // 2. Packages no flowing project needs, idle long enough (or over the cap).
    let un_cut = t - pol.unreferenced_days as i64 * 86400;
    let mut store_now = store::store_size(&home).1;
    let mut npk = 0;
    for (eco, key, bytes, last, _) in db.packages_lru()? {
        if eco == models::ECO {
            continue; // models are collected in step 5
        }
        let (total_refs, hot_refs) = ref_counts(&db, &eco, &key, cold_cut)?;
        if hot_refs > 0 {
            continue;
        }
        let over_cap = pol.max_store_bytes.map(|m| store_now > m).unwrap_or(false);
        // Only cold or evicted projects use it: drop now, it is restored on
        // demand. Nobody uses it: keep it for a grace period (branch switches).
        if total_refs == 0 && last >= un_cut && !over_cap {
            continue;
        }
        if !dry {
            let _ = std::fs::remove_file(store::index_path(&home, &eco, &key));
            store::remove_tree(&home, &eco, &key);
            db.drop_package(&eco, &key)?;
        }
        store_now = store_now.saturating_sub(bytes);
        npk += 1;
    }

    // 3. Files no package index refers to any more.
    let (nf, fb) = if dry { (0, 0) } else { store::sweep(&home, false)? };
    other::uv_prune(&home, dry)?;

    // 4. Global caches that only ever grow (Gradle, Go, NuGet).
    let by_eco = |e: &str| -> Vec<PathBuf> {
        db.projects()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.eco == e)
            .map(|p| PathBuf::from(p.path))
            .filter(|p| p.exists())
            .collect()
    };
    let size = |p: &Path| dir_size(p);
    let mut global = Vec::new();
    global.extend(eco::gradle_gc(&by_eco("gradle"), &size));
    global.extend(eco::go_gc(&by_eco("go"), &size));
    global.extend(eco::nuget_gc(&by_eco("dotnet"), &size));
    let mut gbytes = 0u64;
    let mut kinds: std::collections::BTreeMap<String, (usize, u64)> = std::collections::BTreeMap::new();
    for g in &global {
        let kind = g.what.split_whitespace().next().unwrap_or("").to_string();
        let k = kinds.entry(kind).or_default();
        k.0 += 1;
        k.1 += g.bytes;
        gbytes += g.bytes;
        if std::env::var_os("LODE_VERBOSE").is_some() || g.bytes > 50_000_000 {
            println!("  unused {:>9}  {}", human(g.bytes), g.what);
        }
        if !dry {
            if let Err(e) = eco::apply(g) {
                eprintln!("  warning: {e:#}");
            }
        }
    }
    for (k, (n, b)) in &kinds {
        println!("  {k}: {n} unused cache entr{} ({})", if *n == 1 { "y" } else { "ies" }, human(*b));
    }
    if gbytes > 0 {
        println!("{verb} {} from global caches", human(gbytes));
    }

    // 5. Tool versions no project in use needs.
    let (nt, tb) = tools::gc(&db, pol.cold_days, dry)?;
    if nt > 0 {
        println!("{verb} {} from {nt} unused tool version(s)", human(tb));
    }

    // 6. Hugging Face models no active project declares.
    let (nm, mb) = models::gc(&db, pol.cold_days, dry)?;
    if nm > 0 {
        println!("{verb} {} from {nm} idle model(s)", human(mb));
    }

    println!(
        "{verb} {} from {} cold project(s); dropped {} package version(s) from the store{}",
        human(proj_bytes),
        nproj,
        npk,
        if dry { String::new() } else { format!(" ({} files, {})", nf, human(fb)) }
    );
    if dry {
        println!("(dry run: nothing was changed)");
    }
    Ok(())
}

/// (all references, references from projects that are in use: flowing and
/// used after the cold cutoff).
fn ref_counts(db: &Db, eco: &str, key: &str, cold_cut: i64) -> Result<(i64, i64)> {
    Ok(db.c.query_row(
        "SELECT count(*), coalesce(sum(j.state='flowing' AND j.last_used >= ?3), 0)
         FROM refs r JOIN projects j ON j.path=r.path AND j.eco=r.eco
         WHERE r.eco=?1 AND r.key=?2",
        rusqlite::params![eco, key, cold_cut],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

fn tools_cmd(rest: &[String]) -> Result<()> {
    let home = Home::open()?;
    let db = Db::open(&home.db())?;
    let sub = rest.first().map(|s| s.as_str()).unwrap_or("list");
    let arg = rest.get(1).map(|s| s.as_str());
    let here = std::env::current_dir()?;
    let dir = match rest.get(2) {
        Some(d) => abs(d)?,
        None => project_root(&here).unwrap_or(here),
    };
    match sub {
        "list" | "ls" => tools::list(&db),
        "which" | "install" | "add" => {
            let spec = arg.with_context(|| format!("usage: lode tools {sub} NAME[@VERSION] [DIR]"))?;
            let (name, pin) = tools::parse_spec(spec);
            let t = tools::resolve(&home, &dir, &name, pin, true)?;
            println!("{} {} ({}, {})  {}", t.name, t.version, t.origin, t.why, t.exe.display());
            Ok(())
        }
        "rm" | "remove" => tools::remove(&db, arg.context("usage: lode tools rm NAME[@VERSION]")?),
        other => bail!("unknown `lode tools {other}`; use list, which, install or rm"),
    }
}
