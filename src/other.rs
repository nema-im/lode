//! Python (via uv) and Rust (via cargo).
//!
//! Both already keep one global download cache; lode points uv's cache into
//! its home with clone/hardlink mode, records every project in the ledger,
//! and evicts the per-project artifacts (the virtualenv, `target`) when cold.
//! The lockfile stays, so the next use restores the exact same versions.

use crate::db::Db;
use crate::home::Home;
use crate::tools;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// The project's virtualenv: `UV_PROJECT_ENVIRONMENT` if set (absolute, or
/// relative to the project, like uv reads it), else `<root>/.venv`.
pub fn venv_dir(root: &Path) -> PathBuf {
    venv_dir_from(root, std::env::var_os("UV_PROJECT_ENVIRONMENT").map(PathBuf::from))
}

fn venv_dir_from(root: &Path, env: Option<PathBuf>) -> PathBuf {
    match env.filter(|p| !p.as_os_str().is_empty()) {
        Some(p) if p.is_absolute() => p,
        Some(p) => root.join(p),
        None => root.join(".venv"),
    }
}

/// `uv sync` arguments. A uv.lock is installed as it is and never
/// re-resolved: `--locked` (fails if it no longer satisfies pyproject.toml,
/// checked beforehand), or with LODE_ALLOW_STALE_LOCK `--frozen` (installs
/// the lock as is without checking).
fn sync_args(has_lock: bool, allow_stale: bool, omit_dev: bool) -> Vec<&'static str> {
    let mut a = vec!["sync"];
    if has_lock {
        a.push(if allow_stale { "--frozen" } else { "--locked" });
    }
    if omit_dev {
        a.push("--no-dev");
    }
    a
}

fn allow_stale() -> bool {
    std::env::var_os("LODE_ALLOW_STALE_LOCK").is_some()
}

pub fn python_install(home: &Home, root: &Path, omit_dev: bool, quiet: bool) -> Result<PathBuf> {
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
    let venv = venv_dir(root);
    let has_lock = root.join("uv.lock").exists();
    if has_lock || root.join("pyproject.toml").exists() {
        if has_lock && !allow_stale() {
            // Like `npm ci`: refuse a lockfile that no longer matches pyproject.toml.
            let mut c = uv.command();
            c.args(["lock", "--check"]).current_dir(root);
            let out = c.output().context("running uv lock --check")?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr);
                let why = why.lines().filter(|l| !l.trim().is_empty()).map(|l| format!("  {}", l.trim())).collect::<Vec<_>>().join("\n");
                bail!("uv.lock is out of sync with pyproject.toml:\n{why}\nRun `uv lock` and commit the lockfile (or set LODE_ALLOW_STALE_LOCK=1).");
            }
        }
        run(&sync_args(has_lock, allow_stale(), omit_dev))?;
    } else {
        let v = venv.to_string_lossy().to_string();
        if !venv.exists() {
            run(&["venv", &v])?;
        }
        run(&["pip", "install", "--python", &v, "-r", "requirements.txt"])?;
    }
    tools::record_python(home, root, &venv);
    Ok(venv)
}

/// Where the project's virtualenv is: what the last install recorded (it may
/// have used UV_PROJECT_ENVIRONMENT), else what this environment says.
pub fn recorded_venv(db: &Db, root: &Path) -> PathBuf {
    db.project_dir(&root.to_string_lossy(), "python").ok().flatten().map(PathBuf::from).unwrap_or_else(|| venv_dir(root))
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

pub fn artifact_dirs(db: &Db, root: &Path, eco: &str) -> Vec<PathBuf> {
    let d = match eco {
        "python" => vec![recorded_venv(db, root)],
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_is_locked_and_omits_dev() {
        assert_eq!(sync_args(true, false, false), vec!["sync", "--locked"]);
        assert_eq!(sync_args(true, false, true), vec!["sync", "--locked", "--no-dev"]);
        assert_eq!(sync_args(true, true, false), vec!["sync", "--frozen"]);
        assert_eq!(sync_args(false, false, true), vec!["sync", "--no-dev"]);
    }

    #[test]
    fn project_environment() {
        let r = Path::new("/srv/app");
        assert_eq!(venv_dir_from(r, None), PathBuf::from("/srv/app/.venv"));
        assert_eq!(venv_dir_from(r, Some("/opt/venv".into())), PathBuf::from("/opt/venv"));
        assert_eq!(venv_dir_from(r, Some("env".into())), PathBuf::from("/srv/app/env"));
        assert_eq!(venv_dir_from(r, Some("".into())), PathBuf::from("/srv/app/.venv"));
    }

    #[test]
    fn recorded_venv_wins() {
        let p = std::env::temp_dir().join(format!("lode-db-{}.db", crate::store::unique()));
        let db = Db::open(&p).unwrap();
        let root = Path::new("/srv/app");
        assert_eq!(recorded_venv(&db, root), venv_dir(root));
        db.set_project_dir("/srv/app", "python", "/opt/venv").unwrap();
        assert_eq!(recorded_venv(&db, root), PathBuf::from("/opt/venv"));
        let _ = std::fs::remove_file(p);
    }
}
