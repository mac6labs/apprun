use anyhow::{anyhow, bail, Result};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions},
    SqlitePool,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    str::FromStr,
};
use tempfile::NamedTempFile;

fn suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().into();
    name.push(suffix);
    name.into()
}

pub fn database_path(url: &str) -> Result<PathBuf> {
    let path = SqliteConnectOptions::from_str(url)?
        .get_filename()
        .to_path_buf();
    if path.as_os_str().is_empty() || path == Path::new(":memory:") {
        bail!("Database import requires a persistent SQLite database file");
    }
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

pub fn pending_path(url: &str) -> Result<PathBuf> {
    Ok(suffix(&database_path(url)?, ".restore"))
}

/// VACUUM INTO creates a consistent SQLite snapshot including committed WAL data.
/// The output path must be new or an empty temporary file.
pub async fn snapshot(pool: &SqlitePool, directory: &Path) -> Result<NamedTempFile> {
    let temp = NamedTempFile::new_in(directory)?;
    sqlx::query("VACUUM INTO ?")
        .bind(temp.path().to_string_lossy().as_ref())
        .execute(pool)
        .await?;
    Ok(temp)
}

/// Validate and migrate an uploaded file independently of the live database,
/// then convert it into an independent, clean SQLite snapshot for restart.
pub async fn stage_import(live: &SqlitePool, url: &str, upload: &Path) -> Result<()> {
    let pending = pending_path(url)?;
    if pending.exists() {
        bail!("An import is already pending; restart AppRun first");
    }
    let candidate = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(upload)
                .create_if_missing(false)
                .journal_mode(SqliteJournalMode::Delete)
                .foreign_keys(true),
        )
        .await?;
    let integrity: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&candidate)
        .await?;
    if integrity.as_slice() != ["ok"] {
        bail!("The uploaded SQLite database failed its integrity check");
    }
    let expected: Vec<String> = sqlx::query_scalar("SELECT name FROM _migrations")
        .fetch_all(live)
        .await?;
    let applied: Vec<String> = sqlx::query_scalar("SELECT name FROM _migrations")
        .fetch_all(&candidate)
        .await
        .map_err(|_| anyhow!("The uploaded file is not an AppRun database backup"))?;
    if applied.is_empty() || applied.iter().any(|name| !expected.contains(name)) {
        bail!("The backup uses an unsupported AppRun database version");
    }
    crate::run_migrations(&candidate).await?;
    for table in [
        "users",
        "administrator",
        "sessions",
        "servers",
        "applications",
        "settings",
        "processes",
        "deployments",
        "port_reservations",
        "credentials",
        "worker_executions",
        "http_traffic",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        )
        .bind(table)
        .fetch_one(&candidate)
        .await?;
        if !exists {
            bail!("Backup is missing an AppRun database table");
        }
    }
    if sqlx::query("PRAGMA foreign_key_check")
        .fetch_optional(&candidate)
        .await?
        .is_some()
    {
        bail!("Backup contains invalid relationships");
    }
    let directory = pending
        .parent()
        .ok_or_else(|| anyhow!("Invalid database path"))?;
    let snapshot = snapshot(&candidate, directory).await?;
    candidate.close().await;
    snapshot.as_file().sync_all()?;
    snapshot.persist_noclobber(&pending)?;
    Ok(())
}

/// Called before any live connections or services are started. Retain the
/// prior database as a consistent snapshot and only then atomically swap files.
pub async fn apply_pending(url: &str) -> Result<bool> {
    if url.contains(":memory:") {
        return Ok(false);
    }
    let path = database_path(url)?;
    let pending = suffix(&path, ".restore");
    if !pending.exists() {
        return Ok(false);
    }
    if path.exists() {
        let current = crate::create_pool(url).await?;
        let directory = path
            .parent()
            .ok_or_else(|| anyhow!("Invalid database path"))?;
        let backup = snapshot(&current, directory).await?;
        let backup_path = suffix(
            &path,
            &format!(".before-restore-{}.sqlite", uuid::Uuid::new_v4()),
        );
        backup.as_file().sync_all()?;
        backup.persist_noclobber(&backup_path)?;
        let checkpoint: (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(&current)
            .await?;
        current.close().await;
        if checkpoint.0 != 0 {
            bail!("Database is busy; stop other AppRun instances before applying import");
        }
        for ending in ["-wal", "-shm"] {
            let sidecar = suffix(&path, ending);
            match std::fs::remove_file(sidecar) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        tracing::info!(
            "Previous database snapshot retained at {}",
            backup_path.display()
        );
    }
    std::fs::rename(pending, path)?;
    Ok(true)
}
