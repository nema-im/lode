//! Content-addressed file store.
//!
//! Each distinct file content exists once under `files/`. Projects get it
//! via a copy-on-write clone (APFS, btrfs, XFS: shares blocks, safe against
//! in-place edits) or a hard link (shares the inode: a package that edits
//! its own files at install time must get a real copy instead).

use crate::home::Home;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// One entry of a package's file list.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    /// Path inside the package, `/`-separated.
    pub path: String,
    /// BLAKE3 hex of the content; empty for symlinks.
    pub hash: String,
    pub exec: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink: Option<String>,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PackageIndex {
    pub key: String,
    pub files: Vec<Entry>,
}

impl PackageIndex {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkMode {
    /// Copy-on-write clone where the filesystem supports it, else a copy.
    Clone,
    /// Hard link (falls back to copy across devices).
    Hardlink,
    Copy,
}

impl LinkMode {
    pub fn default_for_platform() -> LinkMode {
        match std::env::var("LODE_LINK").as_deref() {
            Ok("clone") => LinkMode::Clone,
            Ok("hardlink") => LinkMode::Hardlink,
            Ok("copy") => LinkMode::Copy,
            // std::fs::copy uses fclonefileat on macOS: a real CoW clone.
            _ if cfg!(target_os = "macos") => LinkMode::Clone,
            _ => LinkMode::Hardlink,
        }
    }
}

pub fn file_path(home: &Home, hash: &str, exec: bool) -> PathBuf {
    let name = if exec { format!("{}.x", &hash[2..]) } else { hash[2..].to_string() };
    home.files().join(&hash[..2]).join(name)
}

/// Put `data` into the store; returns its hash. Writing is atomic (tmp +
/// rename), so concurrent installs of the same file are harmless.
pub fn put(home: &Home, data: &[u8], exec: bool) -> Result<String> {
    let hash = blake3::hash(data).to_hex().to_string();
    let dst = file_path(home, &hash, exec);
    if dst.exists() {
        return Ok(hash);
    }
    std::fs::create_dir_all(dst.parent().unwrap())?;
    let tmp = home.tmp().join(format!("f-{}-{}", std::process::id(), unique()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
    }
    set_mode(&tmp, if exec { 0o755 } else { 0o644 })?;
    match std::fs::rename(&tmp, &dst) {
        Ok(()) => {}
        Err(_) if dst.exists() => {
            let _ = std::fs::remove_file(&tmp);
        }
        Err(e) => return Err(e.into()),
    }
    Ok(hash)
}

/// Temp-name suffix. The pid alone is not unique: CI jobs in separate containers
/// share one store and often have the same pid, so each process also gets a
/// random-ish seed from its start time, pid and hostname (the container id).
pub(crate) fn unique() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    static N: AtomicU64 = AtomicU64::new(0);
    static SEED: OnceLock<String> = OnceLock::new();
    let seed = SEED.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        let h = blake3::hash(format!("{nanos}-{}-{host}", std::process::id()).as_bytes()).to_hex();
        h[..12].to_string()
    });
    format!("{seed}-{}", N.fetch_add(1, Ordering::Relaxed))
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}
#[cfg(not(unix))]
fn set_mode(_p: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Materialize one package's files under `dir`.
pub fn materialize(home: &Home, idx: &PackageIndex, dir: &Path, mode: LinkMode) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut made: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for e in &idx.files {
        let dst = dir.join(&e.path);
        if let Some(parent) = dst.parent() {
            if made.insert(parent.to_path_buf()) {
                std::fs::create_dir_all(parent)?;
            }
        }
        if e.symlink.is_some() && dst.symlink_metadata().is_ok() {
            std::fs::remove_file(&dst).ok();
        }
        if let Some(target) = &e.symlink {
            symlink(target, &dst)?;
            continue;
        }
        let src = file_path(home, &e.hash, e.exec);
        link_one(&src, &dst, mode, e.exec).with_context(|| format!("linking {}", dst.display()))?;
    }
    Ok(())
}

fn link_one(src: &Path, dst: &Path, mode: LinkMode, exec: bool) -> Result<()> {
    match mode {
        LinkMode::Hardlink => {
            if std::fs::hard_link(src, dst).is_ok() {
                return Ok(());
            }
            std::fs::copy(src, dst)?;
        }
        LinkMode::Clone | LinkMode::Copy => {
            std::fs::copy(src, dst)?;
        }
    }
    let _ = exec; // clones and copies keep the store file's mode
    Ok(())
}

#[cfg(unix)]
pub fn symlink(target: &str, dst: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, dst)?;
    Ok(())
}
#[cfg(windows)]
pub fn symlink(target: &str, dst: &Path) -> Result<()> {
    std::os::windows::fs::symlink_file(target, dst)?;
    Ok(())
}

pub fn index_path(home: &Home, eco: &str, key: &str) -> PathBuf {
    let safe: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
    home.pkgs().join(eco).join(format!("{safe}.json"))
}

pub fn load_index(home: &Home, eco: &str, key: &str) -> Option<PackageIndex> {
    let p = index_path(home, eco, key);
    let s = std::fs::read(&p).ok()?;
    let idx: PackageIndex = serde_json::from_slice(&s).ok()?;
    // An index is only valid while all its files are still present.
    for e in &idx.files {
        if e.symlink.is_none() && !file_path(home, &e.hash, e.exec).exists() {
            return None;
        }
    }
    Some(idx)
}

pub fn save_index(home: &Home, eco: &str, idx: &PackageIndex) -> Result<()> {
    let p = index_path(home, eco, &idx.key);
    std::fs::create_dir_all(p.parent().unwrap())?;
    let tmp = home.tmp().join(format!("i-{}-{}", std::process::id(), unique()));
    std::fs::write(&tmp, serde_json::to_vec(idx)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Every file hash (with exec flag) referenced by any saved package index.
pub fn live_files(home: &Home) -> Result<std::collections::HashSet<(String, bool)>> {
    let mut live = std::collections::HashSet::new();
    for eco in std::fs::read_dir(home.pkgs())? {
        let eco = eco?.path();
        if !eco.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&eco)? {
            let f = f?.path();
            if let Ok(s) = std::fs::read(&f) {
                if let Ok(idx) = serde_json::from_slice::<PackageIndex>(&s) {
                    for e in idx.files {
                        if e.symlink.is_none() {
                            live.insert((e.hash, e.exec));
                        }
                    }
                }
            }
        }
    }
    Ok(live)
}

/// Delete store files no package index refers to. Returns (files, bytes).
pub fn sweep(home: &Home, dry_run: bool) -> Result<(u64, u64)> {
    let live = live_files(home)?;
    let (mut n, mut bytes) = (0u64, 0u64);
    for shard in std::fs::read_dir(home.files())? {
        let shard = shard?;
        let prefix = shard.file_name().to_string_lossy().to_string();
        if !shard.path().is_dir() {
            continue;
        }
        for f in std::fs::read_dir(shard.path())? {
            let f = f?;
            let name = f.file_name().to_string_lossy().to_string();
            let (rest, exec) = match name.strip_suffix(".x") {
                Some(r) => (r.to_string(), true),
                None => (name.clone(), false),
            };
            let hash = format!("{prefix}{rest}");
            if !live.contains(&(hash, exec)) {
                n += 1;
                bytes += f.metadata().map(|m| m.len()).unwrap_or(0);
                if !dry_run {
                    std::fs::remove_file(f.path()).ok();
                }
            }
        }
    }
    Ok((n, bytes))
}

/// Total bytes and file count of the store (each content once).
pub fn store_size(home: &Home) -> (u64, u64) {
    let (mut n, mut b) = (0, 0);
    if let Ok(rd) = std::fs::read_dir(home.files()) {
        for shard in rd.flatten() {
            if let Ok(rd2) = std::fs::read_dir(shard.path()) {
                for f in rd2.flatten() {
                    n += 1;
                    b += f.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
    }
    (n, b)
}

/// A ready-made copy of one package's directory, used as clone source:
/// on APFS a whole tree is cloned with one `clonefile` call instead of one
/// call per file. Its blocks are shared with `files/`, so it costs no space.
pub fn tree_path(home: &Home, eco: &str, key: &str) -> PathBuf {
    let p = index_path(home, eco, key);
    home.root.join("trees").join(eco).join(p.file_stem().unwrap())
}

pub fn ensure_tree(home: &Home, eco: &str, idx: &PackageIndex) -> Result<PathBuf> {
    let t = tree_path(home, eco, &idx.key);
    if t.exists() {
        return Ok(t);
    }
    std::fs::create_dir_all(t.parent().unwrap())?;
    let tmp = home.tmp().join(format!("t-{}-{}", std::process::id(), unique()));
    materialize(home, idx, &tmp, LinkMode::Clone)?;
    match std::fs::rename(&tmp, &t) {
        Ok(()) => {}
        Err(_) if t.exists() => {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        Err(e) => return Err(e.into()),
    }
    Ok(t)
}

pub fn remove_tree(home: &Home, eco: &str, key: &str) {
    let _ = std::fs::remove_dir_all(tree_path(home, eco, key));
}

/// Clone a directory tree in one call (macOS/APFS). `dst` must not exist.
#[cfg(target_os = "macos")]
pub fn clone_dir(src: &Path, dst: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let s = CString::new(src.as_os_str().as_bytes())?;
    let d = CString::new(dst.as_os_str().as_bytes())?;
    // CLONE_NOFOLLOW = 1: keep symlinks as symlinks.
    let r = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 1) };
    if r != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(not(target_os = "macos"))]
pub fn clone_dir(_src: &Path, _dst: &Path) -> Result<()> {
    anyhow::bail!("directory clones need APFS")
}

/// Remove a directory tree using several threads (node_modules has tens of
/// thousands of small files; a single thread is syscall bound).
pub fn remove_tree_fast(p: &Path) -> Result<()> {
    let Ok(rd) = std::fs::read_dir(p) else { return Ok(()) };
    let kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    let q = std::sync::Mutex::new(kids);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| loop {
                let Some(k) = q.lock().unwrap().pop() else { break };
                match k.symlink_metadata() {
                    Ok(m) if m.is_dir() => {
                        let _ = std::fs::remove_dir_all(&k);
                    }
                    _ => {
                        let _ = std::fs::remove_file(&k);
                    }
                }
            });
        }
    });
    std::fs::remove_dir_all(p).or_else(|e| if p.exists() { Err(e) } else { Ok(()) })?;
    Ok(())
}
