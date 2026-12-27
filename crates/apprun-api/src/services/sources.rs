use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Source {
    pub image: Option<String>,
    pub build_context: String,
    pub credential_id: Option<String>,
    pub compose_path: Option<String>,
    /// JSON argument list, run once per deploy before traffic moves.
    pub release_command: Option<String>,
}
impl Default for Source {
    fn default() -> Self {
        Self {
            image: None,
            build_context: ".".into(),
            credential_id: None,
            compose_path: None,
            release_command: None,
        }
    }
}
impl Source {
    pub async fn load(db: &SqlitePool, id: &str) -> Result<Self> {
        Ok(sqlx::query_as("SELECT image,build_context,credential_id,compose_path,release_command FROM application_sources WHERE application_id=?").bind(id).fetch_optional(db).await?.unwrap_or_default())
    }
    pub async fn save(&self, db: &SqlitePool, id: &str) -> Result<()> {
        sqlx::query("INSERT INTO application_sources(application_id,image,build_context,credential_id,compose_path,release_command) VALUES(?,?,?,?,?,?) ON CONFLICT(application_id) DO UPDATE SET image=excluded.image,build_context=excluded.build_context,credential_id=excluded.credential_id,compose_path=excluded.compose_path,release_command=excluded.release_command")
        .bind(id).bind(&self.image).bind(&self.build_context).bind(&self.credential_id).bind(&self.compose_path).bind(&self.release_command).execute(db).await?;
        Ok(())
    }
    pub async fn credential(
        &self,
        db: &SqlitePool,
        secret: &[u8; 32],
    ) -> Result<Option<Credential>> {
        let Some(id) = &self.credential_id else {
            return Ok(None);
        };
        let row: Option<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
            "SELECT kind,username,server,secret_encrypted FROM credentials WHERE id=?",
        )
        .bind(id)
        .fetch_optional(db)
        .await?;
        let (kind, username, server, encrypted) =
            row.ok_or_else(|| anyhow!("Credential unavailable"))?;
        Ok(Some(Credential {
            kind,
            username,
            server,
            secret: apprun_core::crypto::decrypt(&encrypted, secret)?,
        }))
    }
}
pub struct Credential {
    pub kind: String,
    pub username: Option<String>,
    pub server: Option<String>,
    pub secret: String,
}
pub fn safe_path(root: &Path, path: &str) -> Result<PathBuf> {
    let root = root.canonicalize()?;
    let p = root.join(path).canonicalize()?;
    if !p.starts_with(&root) {
        return Err(anyhow!("Source path escapes repository"));
    }
    Ok(p)
}
