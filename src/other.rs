//! Python (via uv) and Rust (via cargo).
//!
//! Both already keep one global download cache; lode points uv's cache into
//! its home with clone/hardlink mode, records every project in the ledger,
//! and evicts the per-project artifacts (`.venv`, `target`) when cold. The
//! lockfile stays, so the next use restores the exact same versions.

use crate::home::Home;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn uv_env(home: &Home, cmd: &mut Command) {
    cmd.env("UV_CACHE_DIR", home.uv_cache());
    if std::env::var_os("UV_LINK_MODE").is_none() {
        cmd.env("UV_LINK_MODE", if cfg!(target_os = "macos") { "clone" } else { "hardlink" });
    }
}

pub fn python_install(home: &Home, root: &Path, quiet: bool) -> Result<()> {
    let run = |args: &[&str]| -> Result<()> {
        let mut c = Command::new("uv");
        c.args(args).current_dir(root);
        uv_env(home, &mut c);
        if quiet {
            c.stdout(std::process::Stdio::null());
        }
        let st = c.status().context("running uv (is it installed? https://docs.astral.sh/uv/)")?;
        if !st.success() {
            bail!("`uv {}` failed", args.join(" "));
        }
        Ok(())
    };
    if root.join("uv.lock").exists() || root.join("pyproject.toml").exists() {
        run(&["sync"])
    } else {
        if !root.join(".venv").exists() {
            run(&["venv", ".venv"])?;
        }
        run(&["pip", "install", "--python", ".venv", "-r", "requirements.txt"])
    }
}

pub fn python_is_current(root: &Path) -> bool {
    root.join(".venv").exists()
}

/// `cargo` from PATH, else rustup's default location.
pub fn cargo_bin() -> PathBuf {
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("cargo").exists()))
        .unwrap_or(false);
    if on_path {
        return PathBuf::from("cargo");
    }
    let home = std::env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or_else(|| crate::home::dirs_home().join(".cargo"));
    home.join("bin").join("cargo")
}

pub fn cargo_install(root: &Path, quiet: bool) -> Result<()> {
    let mut c = Command::new(cargo_bin());
    c.args(["fetch", "--locked"]).current_dir(root);
    if quiet {
        c.stdout(std::process::Stdio::null());
    }
    let st = c.status().context("running cargo")?;
    if !st.success() {
        bail!("`cargo fetch --locked` failed");
    }
    Ok(())
}

pub fn artifact_dirs(root: &Path, eco: &str) -> Vec<PathBuf> {
    let d = match eco {
        "python" => vec![root.join(".venv")],
        "cargo" => vec![root.join("target")],
        _ => vec![],
    };
    d.into_iter().filter(|p| p.exists()).collect()
}

pub fn uv_prune(home: &Home, dry_run: bool) -> Result<()> {
    if dry_run || Command::new("uv").arg("--version").output().is_err() {
        return Ok(());
    }
    let mut c = Command::new("uv");
    c.args(["cache", "prune"]);
    uv_env(home, &mut c);
    let _ = c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    Ok(())
}
