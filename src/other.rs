//! Python (via uv) and Rust (via cargo).
//!
//! Both already keep one global download cache; lode points uv's cache into
//! its home with clone/hardlink mode, records every project in the ledger,
//! and evicts the per-project artifacts (`.venv`, `target`) when cold. The
//! lockfile stays, so the next use restores the exact same versions.

use crate::home::Home;
use crate::tools;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

pub fn python_install(home: &Home, root: &Path, quiet: bool) -> Result<()> {
    let uv = tools::get(home, root, "uv")?;
    let run = |args: &[&str]| -> Result<()> {
        let mut c = uv.command();
        c.args(args).current_dir(root);
        if quiet {
            c.stdout(std::process::Stdio::null());
        }
        let st = c.status().context("running uv")?;
        if !st.success() {
            bail!("`uv {}` failed", args.join(" "));
        }
        Ok(())
    };
    if root.join("uv.lock").exists() || root.join("pyproject.toml").exists() {
        run(&["sync"])?;
    } else {
        if !root.join(".venv").exists() {
            run(&["venv", ".venv"])?;
        }
        run(&["pip", "install", "--python", ".venv", "-r", "requirements.txt"])?;
    }
    tools::record_python(home, root, &root.join(".venv"));
    Ok(())
}

pub fn python_is_current(root: &Path) -> bool {
    root.join(".venv").exists()
}

pub fn cargo_install(home: &Home, root: &Path, quiet: bool) -> Result<()> {
    let mut c = tools::get(home, root, "cargo")?.command();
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
    if dry_run {
        return Ok(());
    }
    // Only a uv that is already there; never download one just to prune.
    let Some(uv) = tools::find(home, &home.root, "uv") else { return Ok(()) };
    let mut c = uv.command();
    c.args(["cache", "prune"]);
    let _ = c.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
    Ok(())
}
