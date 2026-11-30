//! Where lode keeps its state, and the policy knobs.
//!
//! Layout under `$LODE_HOME` (default `~/.lode`):
//!
//! ```text
//! files/ab/cdef…      every distinct file once, named by its BLAKE3 hash
//!                      (suffix `.x` for executables: links share mode bits)
//! pkgs/npm/<key>.json  file list of one package version (path -> hash)
//! tmp/                 downloads and atomic writes
//! uv/                  uv's cache (Python), shared by all projects
//! tools/<name>/<version>-<platform>/  toolchains lode provisioned (node, bun, uv, ...)
//! tools/python/        Pythons uv downloaded (UV_PYTHON_INSTALL_DIR)
//! tools/rustup/<platform>/  a rustup of lode's own, when the system has none
//! lode.db              projects, packages, references, last use
//! ```

use std::path::PathBuf;

pub struct Home {
    pub root: PathBuf,
}

impl Home {
    pub fn open() -> anyhow::Result<Home> {
        let root = match std::env::var_os("LODE_HOME") {
            Some(p) => PathBuf::from(p),
            None => dirs_home().join(".lode"),
        };
        for d in ["files", "pkgs/npm", "trees/npm", "tmp", "uv", "tools"] {
            std::fs::create_dir_all(root.join(d))?;
        }
        Ok(Home { root })
    }
    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }
    pub fn pkgs(&self) -> PathBuf {
        self.root.join("pkgs")
    }
    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }
    pub fn uv_cache(&self) -> PathBuf {
        self.root.join("uv")
    }
    pub fn db(&self) -> PathBuf {
        self.root.join("lode.db")
    }
}

pub fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// Eviction policy. Every value can be overridden by an environment variable
/// so CI runners can keep things far longer than laptops.
pub struct Policy {
    /// A package no project references any more is dropped after this many days.
    pub unreferenced_days: u64,
    /// A project unused for this many days is "ebbed": its node_modules /
    /// .venv / target is removed (the lockfile stays, so it can be restored).
    pub cold_days: u64,
    /// Upper bound for the store; least recently used packages go first.
    pub max_store_bytes: Option<u64>,
}

impl Policy {
    pub fn from_env() -> Policy {
        let num = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        Policy {
            unreferenced_days: num("LODE_UNREFERENCED_DAYS", 14),
            cold_days: num("LODE_COLD_DAYS", 60),
            max_store_bytes: std::env::var("LODE_MAX_STORE_GB")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|g| (g * 1e9) as u64),
        }
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
