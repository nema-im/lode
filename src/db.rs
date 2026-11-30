//! The ledger: which project uses which package, and when anything was last used.

use crate::home::now;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;

pub struct Db {
    pub c: Connection,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub path: String,
    pub eco: String,
    pub last_used: i64,
    /// "flowing" (installed) or "ebbed" (evicted, lockfile kept).
    pub state: String,
}

impl Db {
    pub fn open(p: &Path) -> Result<Db> {
        let c = Connection::open(p)?;
        c.busy_timeout(std::time::Duration::from_secs(30))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS projects(
                path TEXT NOT NULL, eco TEXT NOT NULL, last_used INTEGER NOT NULL,
                state TEXT NOT NULL DEFAULT 'flowing', PRIMARY KEY(path, eco));
             CREATE TABLE IF NOT EXISTS packages(
                eco TEXT NOT NULL, key TEXT NOT NULL, bytes INTEGER NOT NULL,
                last_used INTEGER NOT NULL, fetched_at INTEGER NOT NULL, PRIMARY KEY(eco, key));
             CREATE TABLE IF NOT EXISTS refs(
                path TEXT NOT NULL, eco TEXT NOT NULL, key TEXT NOT NULL, PRIMARY KEY(path, eco, key));
             CREATE INDEX IF NOT EXISTS refs_key ON refs(eco, key);
             CREATE TABLE IF NOT EXISTS project_dirs(
                path TEXT NOT NULL, eco TEXT NOT NULL, dir TEXT NOT NULL, PRIMARY KEY(path, eco));",
        )?;
        Ok(Db { c })
    }

    pub fn touch_project(&self, path: &str, eco: &str, when: Option<i64>) -> Result<()> {
        let t = when.unwrap_or_else(now);
        self.c.execute(
            "INSERT INTO projects(path, eco, last_used, state) VALUES(?1, ?2, ?3, 'flowing')
             ON CONFLICT(path, eco) DO UPDATE SET last_used = max(last_used, ?3)",
            params![path, eco, t],
        )?;
        Ok(())
    }

    pub fn set_state(&self, path: &str, eco: &str, state: &str) -> Result<()> {
        self.c.execute("UPDATE projects SET state=?3 WHERE path=?1 AND eco=?2", params![path, eco, state])?;
        Ok(())
    }

    /// Replace the reference set of a project and mark its packages used now.
    pub fn set_refs(&mut self, path: &str, eco: &str, pkgs: &[(String, u64)]) -> Result<()> {
        let t = now();
        let tx = self.c.transaction()?;
        tx.execute("DELETE FROM refs WHERE path=?1 AND eco=?2", params![path, eco])?;
        {
            let mut ins = tx.prepare("INSERT OR IGNORE INTO refs(path, eco, key) VALUES(?1, ?2, ?3)")?;
            let mut up = tx.prepare(
                "INSERT INTO packages(eco, key, bytes, last_used, fetched_at) VALUES(?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(eco, key) DO UPDATE SET last_used=?4, bytes=?3",
            )?;
            for (k, b) in pkgs {
                ins.execute(params![path, eco, k])?;
                up.execute(params![eco, k, *b as i64, t])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark every package of a project as used now (e.g. on `lode run`).
    pub fn touch_refs(&self, path: &str, eco: &str) -> Result<()> {
        self.c.execute(
            "UPDATE packages SET last_used=?3 WHERE eco=?2 AND key IN (SELECT key FROM refs WHERE path=?1 AND eco=?2)",
            params![path, eco, now()],
        )?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut st = self.c.prepare("SELECT path, eco, last_used, state FROM projects ORDER BY last_used DESC")?;
        let rows = st.query_map([], |r| {
            Ok(Project { path: r.get(0)?, eco: r.get(1)?, last_used: r.get(2)?, state: r.get(3)? })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn project(&self, path: &str, eco: &str) -> Result<Option<Project>> {
        Ok(self
            .c
            .query_row(
                "SELECT path, eco, last_used, state FROM projects WHERE path=?1 AND eco=?2",
                params![path, eco],
                |r| Ok(Project { path: r.get(0)?, eco: r.get(1)?, last_used: r.get(2)?, state: r.get(3)? }),
            )
            .optional()?)
    }

    /// Where a project keeps its installed part when that is not the default
    /// (a virtualenv from UV_PROJECT_ENVIRONMENT, say).
    pub fn set_project_dir(&self, path: &str, eco: &str, dir: &str) -> Result<()> {
        self.c.execute(
            "INSERT INTO project_dirs(path, eco, dir) VALUES(?1, ?2, ?3) ON CONFLICT(path, eco) DO UPDATE SET dir=?3",
            params![path, eco, dir],
        )?;
        Ok(())
    }

    pub fn project_dir(&self, path: &str, eco: &str) -> Result<Option<String>> {
        Ok(self.c.query_row("SELECT dir FROM project_dirs WHERE path=?1 AND eco=?2", params![path, eco], |r| r.get(0)).optional()?)
    }

    pub fn forget_project(&self, path: &str, eco: &str) -> Result<()> {
        self.c.execute("DELETE FROM project_dirs WHERE path=?1 AND eco=?2", params![path, eco])?;
        self.c.execute("DELETE FROM refs WHERE path=?1 AND eco=?2", params![path, eco])?;
        self.c.execute("DELETE FROM projects WHERE path=?1 AND eco=?2", params![path, eco])?;
        Ok(())
    }

    /// All packages, least recently used first, with their reference counts
    /// among flowing projects.
    pub fn packages_lru(&self) -> Result<Vec<(String, String, u64, i64, i64)>> {
        let mut st = self.c.prepare(
            "SELECT p.eco, p.key, p.bytes, p.last_used,
                    (SELECT count(*) FROM refs r JOIN projects j ON j.path=r.path AND j.eco=r.eco
                      WHERE r.eco=p.eco AND r.key=p.key AND j.state='flowing')
             FROM packages p ORDER BY p.last_used ASC",
        )?;
        let rows = st.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64, r.get(3)?, r.get(4)?))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn drop_package(&self, eco: &str, key: &str) -> Result<()> {
        self.c.execute("DELETE FROM packages WHERE eco=?1 AND key=?2", params![eco, key])?;
        Ok(())
    }

    pub fn count_packages(&self) -> Result<(i64, i64)> {
        Ok(self.c.query_row("SELECT count(*), coalesce(sum(bytes),0) FROM packages", [], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }
}
