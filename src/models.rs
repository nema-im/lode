//! Hugging Face models: download, track who uses what, evict, restore.
//!
//! lode writes the standard Hugging Face cache layout
//! (`models--org--name/{blobs,snapshots,refs}`), so `from_pretrained`,
//! `hf_hub_download` and friends find the files without any change.
//! On top, lode records which project declared which model (`lode.toml`)
//! and when it was last used, so `lode gc` can drop what nobody needs.
//! Dropping is safe: the revision is pinned, and both lode and the
//! huggingface_hub library download it again on the next use.

use crate::db::Db;
use crate::home::{dirs_home, now};
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::params;
use sha2::Digest;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const ECO: &str = "models";

pub fn hub_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("HF_HUB_CACHE") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HF_HOME").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".cache/huggingface"));
    home.join("hub")
}

fn endpoint() -> String {
    std::env::var("HF_ENDPOINT").unwrap_or_else(|_| "https://huggingface.co".into()).trim_end_matches('/').to_string()
}

fn token() -> Option<String> {
    if let Ok(t) = std::env::var("HF_TOKEN") {
        return Some(t);
    }
    let home = std::env::var_os("HF_HOME").map(PathBuf::from).unwrap_or_else(|| dirs_home().join(".cache/huggingface"));
    std::fs::read_to_string(home.join("token")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// `org/name@rev` -> (repo, rev)
pub fn parse_spec(spec: &str) -> (String, String) {
    match spec.split_once('@') {
        Some((r, v)) => (r.to_string(), v.to_string()),
        None => (spec.to_string(), "main".to_string()),
    }
}

pub fn repo_dir(repo: &str) -> PathBuf {
    hub_dir().join(format!("models--{}", repo.replace('/', "--")))
}

fn ensure_table(db: &Db) -> Result<()> {
    db.c.execute_batch(
        "CREATE TABLE IF NOT EXISTS models(
            repo TEXT PRIMARY KEY, revision TEXT NOT NULL, bytes INTEGER NOT NULL,
            last_used INTEGER NOT NULL, first_seen INTEGER NOT NULL)",
    )?;
    Ok(())
}

fn record_use(db: &Db, repo: &str, commit: &str, bytes: u64) -> Result<()> {
    ensure_table(db)?;
    let t = now();
    db.c.execute(
        "INSERT INTO models(repo, revision, bytes, last_used, first_seen) VALUES(?1,?2,?3,?4,?4)
         ON CONFLICT(repo) DO UPDATE SET revision=?2, bytes=?3, last_used=?4",
        params![repo, commit, bytes as i64, t],
    )?;
    Ok(())
}

fn glob_match(pat: &str, s: &str) -> bool {
    // '*' only; enough for "*.safetensors", "onnx/*", "*.json".
    let parts: Vec<&str> = pat.split('*').collect();
    if parts.len() == 1 {
        return pat == s;
    }
    let mut pos = 0;
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() {
            continue;
        }
        match s[pos..].find(p) {
            Some(j) if i > 0 || j == 0 => pos += j + p.len(),
            _ => return false,
        }
    }
    parts.last().map(|l| l.is_empty() || s.ends_with(l)).unwrap_or(true)
}

struct Sibling {
    name: String,
    etag: String,
    sha256: Option<String>,
    size: u64,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout_connect(std::time::Duration::from_secs(30)).build()
}

fn get(agent: &ureq::Agent, url: &str) -> Result<ureq::Response> {
    let mut req = agent.get(url).set("user-agent", concat!("lode/", env!("CARGO_PKG_VERSION")));
    if let Some(t) = token() {
        req = req.set("authorization", &format!("Bearer {t}"));
    }
    match req.call() {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            bail!("access denied for {url} (gated or private: set HF_TOKEN or run `hf auth login`)")
        }
        Err(ureq::Error::Status(404, _)) => bail!("not found: {url}"),
        Err(e) => Err(anyhow!("{url}: {e}")),
    }
}

fn resolve(agent: &ureq::Agent, repo: &str, rev: &str) -> Result<(String, Vec<Sibling>)> {
    let url = format!("{}/api/models/{repo}/revision/{rev}?blobs=true", endpoint());
    let v: serde_json::Value = serde_json::from_reader(get(agent, &url)?.into_reader())?;
    let commit = v.get("sha").and_then(|x| x.as_str()).ok_or_else(|| anyhow!("no commit for {repo}@{rev}"))?.to_string();
    let mut sibs = Vec::new();
    for s in v.get("siblings").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
        let name = s.get("rfilename").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let lfs = s.get("lfs");
        let sha256 = lfs.and_then(|l| l.get("sha256")).and_then(|x| x.as_str()).map(String::from);
        let etag = sha256.clone().or_else(|| s.get("blobId").and_then(|x| x.as_str()).map(String::from)).unwrap_or_default();
        let size = lfs.and_then(|l| l.get("size")).or_else(|| s.get("size")).and_then(|x| x.as_u64()).unwrap_or(0);
        if !name.is_empty() && !etag.is_empty() {
            sibs.push(Sibling { name, etag, sha256, size });
        }
    }
    Ok((commit, sibs))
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

/// Download (what is missing of) `repo@rev` into the HF cache; returns the
/// snapshot directory.
pub fn get_model(db: &Db, spec: &str, include: &[String], quiet: bool) -> Result<PathBuf> {
    let (repo, rev) = parse_spec(spec);
    let agent = agent();
    let dir = repo_dir(&repo);
    // Offline fast path: a pinned commit or a known ref that is complete.
    let (commit, sibs) = match resolve(&agent, &repo, &rev) {
        Ok(x) => x,
        Err(e) => {
            let commit = if rev.len() == 40 { Some(rev.clone()) } else { std::fs::read_to_string(dir.join("refs").join(&rev)).ok() };
            if let Some(c) = commit.map(|c| c.trim().to_string()) {
                let snap = dir.join("snapshots").join(&c);
                if snap.exists() {
                    if !quiet {
                        eprintln!("lode: offline ({e:#}); using cached {repo}@{}", &c[..8.min(c.len())]);
                    }
                    record_use(db, &repo, &c, 0)?;
                    return Ok(snap);
                }
            }
            return Err(e);
        }
    };
    let snap = dir.join("snapshots").join(&commit);
    std::fs::create_dir_all(dir.join("blobs"))?;
    std::fs::create_dir_all(&snap)?;
    if rev != commit {
        std::fs::create_dir_all(dir.join("refs"))?;
        std::fs::write(dir.join("refs").join(&rev), &commit)?;
    }
    let want: Vec<&Sibling> =
        sibs.iter().filter(|s| include.is_empty() || include.iter().any(|p| glob_match(p, &s.name))).collect();
    let (mut fetched, mut total) = (0u64, 0u64);
    for s in &want {
        total += s.size;
        let blob = dir.join("blobs").join(&s.etag);
        if !blob.exists() {
            let url = format!("{}/{repo}/resolve/{commit}/{}", endpoint(), s.name);
            if !quiet {
                eprintln!("  fetching {} ({})", s.name, human(s.size));
            }
            let tmp = blob.with_extension("incomplete");
            let mut r = get(&agent, &url)?.into_reader();
            let mut f = std::fs::File::create(&tmp)?;
            let mut h = sha2::Sha256::new();
            let mut buf = vec![0u8; 1 << 20];
            loop {
                let n = r.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                f.write_all(&buf[..n])?;
            }
            drop(f);
            if let Some(want) = &s.sha256 {
                let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
                if &got != want {
                    let _ = std::fs::remove_file(&tmp);
                    bail!("checksum mismatch for {}", s.name);
                }
            }
            std::fs::rename(&tmp, &blob)?;
            fetched += s.size;
        }
        // snapshots/<commit>/<path> -> ../../blobs/<etag> (one more ../ per sub dir)
        let link = snap.join(&s.name);
        if link.symlink_metadata().is_err() {
            if let Some(p) = link.parent() {
                std::fs::create_dir_all(p)?;
            }
            let depth = s.name.matches('/').count() + 2;
            let target = format!("{}blobs/{}", "../".repeat(depth), s.etag);
            crate::store::symlink(&target, &link)?;
        }
    }
    record_use(db, &repo, &commit, total)?;
    if !quiet {
        eprintln!("{repo}@{}: {} files, {} ({} downloaded)", &commit[..8], want.len(), human(total), human(fetched));
    }
    Ok(snap)
}

/// Models a project declares in `lode.toml`:
///
/// ```toml
/// models = ["BAAI/bge-m3", "openai/whisper-small@main"]
/// ```
pub fn declared(root: &Path) -> Vec<String> {
    let Ok(s) = std::fs::read_to_string(root.join("lode.toml")) else { return vec![] };
    let Ok(v) = s.parse::<toml::Table>() else { return vec![] };
    v.get("models")
        .and_then(|m| m.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Add a model to the project's lode.toml (keeps everything else in it).
pub fn declare(root: &Path, spec: &str) -> Result<()> {
    let p = root.join("lode.toml");
    let mut t: toml::Table = std::fs::read_to_string(&p).ok().and_then(|s| s.parse().ok()).unwrap_or_default();
    let mut list: Vec<toml::Value> = t.get("models").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let (repo, _) = parse_spec(spec);
    list.retain(|x| x.as_str().map(|s| parse_spec(s).0 != repo).unwrap_or(true));
    list.push(toml::Value::String(spec.to_string()));
    t.insert("models".into(), toml::Value::Array(list));
    std::fs::write(&p, toml::to_string(&t)?)?;
    Ok(())
}

/// Install = make sure every declared model is present; record references.
pub fn install_project(db: &mut Db, root: &Path, quiet: bool) -> Result<()> {
    let key = root.to_string_lossy().to_string();
    let mut refs = Vec::new();
    for spec in declared(root) {
        get_model(db, &spec, &[], quiet)?;
        refs.push((parse_spec(&spec).0, 0u64));
    }
    db.set_refs(&key, ECO, &refs)?;
    Ok(())
}

pub fn is_current(root: &Path) -> bool {
    declared(root).iter().all(|s| {
        let (repo, rev) = parse_spec(s);
        let d = repo_dir(&repo);
        let commit = if rev.len() == 40 { Some(rev) } else { std::fs::read_to_string(d.join("refs").join(&rev)).ok() };
        commit.map(|c| d.join("snapshots").join(c.trim()).exists()).unwrap_or(false)
    })
}

/// Size and newest download time (mtime of real files: blobs; links and
/// directories change on unrelated cache operations).
fn tree_bytes(p: &Path) -> (u64, i64) {
    let (mut b, mut newest) = (0u64, 0i64);
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(md) = d.symlink_metadata() else { continue };
        if md.is_file() {
            let m = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs() as i64).unwrap_or(0);
            newest = newest.max(m);
        }
        // huggingface_hub >= 2.5 keeps the content once in <hub>/blobs and
        // makes the repo's blobs/<etag> a symlink to it: count the target.
        let md = if md.file_type().is_symlink() && d.parent().map(|p| p.ends_with("blobs")).unwrap_or(false) {
            match std::fs::metadata(&d) {
                Ok(t) => {
                    let m = t.modified().ok().and_then(|x| x.duration_since(std::time::UNIX_EPOCH).ok()).map(|x| x.as_secs() as i64).unwrap_or(0);
                    newest = newest.max(m);
                    t
                }
                Err(_) => continue,
            }
        } else {
            md
        };
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                stack.extend(rd.flatten().map(|e| e.path()));
            }
        } else if md.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                b += md.blocks() * 512;
            }
            #[cfg(not(unix))]
            {
                b += md.len();
            }
        }
    }
    (b, newest)
}

/// Remove a repo from the cache. With the shared-blob layout, drop this
/// repo's lines from each shared blob's `.refs` and delete the blob once
/// nothing refers to it any more.
fn remove_repo_dir(dir: &Path) -> Result<()> {
    let hub = hub_dir();
    if let Ok(rd) = std::fs::read_dir(dir.join("blobs")) {
        for e in rd.flatten() {
            let link = e.path();
            let Ok(md) = link.symlink_metadata() else { continue };
            if !md.file_type().is_symlink() {
                continue;
            }
            let Ok(target) = std::fs::read_link(&link) else { continue };
            let shared = link.parent().unwrap().join(&target);
            let refs = PathBuf::from(format!("{}.refs", shared.display()));
            let me = link.strip_prefix(&hub).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            let rest: Vec<String> = std::fs::read_to_string(&refs)
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty() && *l != me)
                .collect();
            if rest.is_empty() {
                let _ = std::fs::remove_file(&shared);
                let _ = std::fs::remove_file(&refs);
                let _ = std::fs::remove_file(format!("{}.lock", shared.display()));
            } else {
                std::fs::write(&refs, rest.join("\n") + "\n")?;
            }
        }
    }
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

pub struct CachedModel {
    pub repo: String,
    pub dir: PathBuf,
    pub bytes: u64,
    pub last_used: i64,
    pub first_seen: i64,
    pub users: Vec<String>,
}

/// Everything in the HF cache, with lode's knowledge about it.
pub fn cached(db: &Db) -> Result<Vec<CachedModel>> {
    ensure_table(db)?;
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(hub_dir()) else { return Ok(out) };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("models--") else { continue };
        let repo = rest.replacen("--", "/", 1);
        let (bytes, newest) = tree_bytes(&e.path());
        let t = now();
        // First sight counts as a use: lode cannot know older reads.
        db.c.execute(
            "INSERT OR IGNORE INTO models(repo, revision, bytes, last_used, first_seen) VALUES(?1,'',?2,?3,?4)",
            params![repo, bytes as i64, newest.max(0), t],
        )?;
        let (last, first): (i64, i64) =
            db.c.query_row("SELECT last_used, first_seen FROM models WHERE repo=?1", params![repo], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut st = db.c.prepare("SELECT r.path FROM refs r WHERE r.eco=?1 AND r.key=?2")?;
        let users: Vec<String> = st.query_map(params![ECO, repo], |r| r.get(0))?.flatten().collect();
        out.push(CachedModel { repo, dir: e.path(), bytes, last_used: last.max(newest), first_seen: first, users });
    }
    out.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    Ok(out)
}

pub fn list(db: &Db) -> Result<()> {
    let ms = cached(db)?;
    let h = dirs_home().to_string_lossy().to_string();
    println!("Hugging Face cache {}\n", hub_dir().to_string_lossy().replacen(&h, "~", 1));
    println!("{:>9} {:>9}  {:<45} used by", "size", "last use", "model");
    let mut total = 0;
    for m in &ms {
        total += m.bytes;
        let d = (now() - m.last_used) / 86400;
        let users = if m.users.is_empty() {
            "-".to_string()
        } else {
            m.users.iter().map(|u| u.replacen(&h, "~", 1)).collect::<Vec<_>>().join(", ")
        };
        println!("{:>9} {:>8}d  {:<45} {}", human(m.bytes), d, m.repo, users);
    }
    println!("\n{} models, {}. Declare what a project needs in its lode.toml (`lode model use REPO`);", ms.len(), human(total));
    println!("`lode gc` drops models no active project declares once they are idle for LODE_COLD_DAYS.");
    Ok(())
}

/// Models nobody active declares and idle longer than `cold_days`.
pub fn gc(db: &Db, cold_days: u64, dry: bool) -> Result<(usize, u64)> {
    let cut = now() - cold_days as i64 * 86400;
    let (mut n, mut bytes) = (0, 0);
    for m in cached(db)? {
        let hot: i64 = db.c.query_row(
            "SELECT count(*) FROM refs r JOIN projects j ON j.path=r.path AND j.eco=r.eco
             WHERE r.eco=?1 AND r.key=?2 AND j.state='flowing' AND j.last_used >= ?3",
            params![ECO, m.repo, cut],
            |r| r.get(0),
        )?;
        // Known to lode for less than the cold period: no evidence yet that
        // it is unused (lode cannot see reads that happened before).
        if hot > 0 || m.last_used >= cut || m.first_seen >= cut {
            continue;
        }
        println!("  model {:>9}  {} ({}d idle)", human(m.bytes), m.repo, (now() - m.last_used) / 86400);
        if !dry {
            remove_repo_dir(&m.dir).with_context(|| format!("removing {}", m.dir.display()))?;
            db.c.execute("DELETE FROM models WHERE repo=?1", params![m.repo])?;
        }
        n += 1;
        bytes += m.bytes;
    }
    Ok((n, bytes))
}

pub fn remove(db: &Db, repo: &str) -> Result<()> {
    let d = repo_dir(repo);
    if !d.exists() {
        bail!("{repo} is not in the cache");
    }
    remove_repo_dir(&d)?;
    ensure_table(db)?;
    db.c.execute("DELETE FROM models WHERE repo=?1", params![repo])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn globs() {
        assert!(glob_match("*.safetensors", "model.safetensors"));
        assert!(!glob_match("*.safetensors", "model.bin"));
        assert!(glob_match("onnx/*", "onnx/model.onnx"));
        assert!(glob_match("config.json", "config.json"));
        assert!(!glob_match("onnx/*", "x/onnx/model.onnx"));
    }
    #[test]
    fn specs() {
        assert_eq!(parse_spec("a/b"), ("a/b".into(), "main".into()));
        assert_eq!(parse_spec("a/b@v1"), ("a/b".into(), "v1".into()));
    }
}
