use anyhow::Result;
use apprun_core::models::{Deployment, DeploymentStatus};
use chrono::Utc;
use sqlx::{sqlite::SqliteRow, Row, SqlitePool};
use uuid::Uuid;

const COLUMNS: &str = "id, application_id, server_id, commit_sha, commit_message, status, build_log, container_id, image_tag, started_at, finished_at, trigger, branch, commit_author, commit_login, commit_avatar, failure";

fn from_row(r: SqliteRow) -> Deployment {
    let started: String = r.get("started_at");
    let finished: Option<String> = r.get("finished_at");
    let status: String = r.get("status");
    Deployment {
        id: r.get("id"),
        application_id: r.get("application_id"),
        server_id: r.get("server_id"),
        commit_sha: r.get("commit_sha"),
        commit_message: r.get("commit_message"),
        status: DeploymentStatus::from_db_str(&status),
        build_log: r.get("build_log"),
        container_id: r.get("container_id"),
        image_tag: r.get("image_tag"),
        started_at: started.parse().unwrap_or_default(),
        finished_at: finished.and_then(|f| f.parse().ok()),
        trigger: r.get("trigger"),
        branch: r.get("branch"),
        commit_author: r.get("commit_author"),
        commit_login: r.get("commit_login"),
        commit_avatar: r.get("commit_avatar"),
        failure: r.get("failure"),
    }
}

pub struct DeploymentRepository {
    pool: SqlitePool,
}

impl DeploymentRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Create a new deployment
    pub async fn create(
        &self,
        application_id: &str,
        server_id: &str,
        commit_sha: Option<&str>,
        commit_message: Option<&str>,
        image_tag: &str,
    ) -> Result<Deployment> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let status = DeploymentStatus::Queued;
        let status_str = status.as_str();
        let now_str = now.to_rfc3339();

        let inserted = sqlx::query(
            "INSERT INTO deployments (id, application_id, server_id, commit_sha, commit_message, status, image_tag, started_at)
             SELECT ?,?,?,?,?,?,?,? WHERE NOT EXISTS(
                SELECT 1 FROM deployments WHERE application_id=? AND status IN ('queued','cloning','building','deploying')
             )",
        )
        .bind(&id).bind(application_id).bind(server_id).bind(commit_sha).bind(commit_message)
        .bind(status_str).bind(image_tag).bind(&now_str).bind(application_id)
        .execute(&self.pool).await?;
        if inserted.rows_affected() == 0 {
            anyhow::bail!("Deployment already in progress");
        }

        Ok(Deployment {
            id,
            application_id: application_id.to_string(),
            server_id: server_id.to_string(),
            commit_sha: commit_sha.map(|s| s.to_string()),
            commit_message: commit_message.map(|s| s.to_string()),
            status,
            build_log: None,
            container_id: None,
            image_tag: image_tag.to_string(),
            started_at: now,
            finished_at: None,
            trigger: None,
            branch: None,
            commit_author: None,
            commit_login: None,
            commit_avatar: None,
            failure: None,
        })
    }

    /// Find deployment by ID
    pub async fn find_by_id(&self, id: &str) -> Result<Option<Deployment>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {COLUMNS} FROM deployments WHERE id = ?")))
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(from_row))
    }

    /// List all deployments (optionally filtered by application)
    pub async fn list(&self, application_id: Option<&str>) -> Result<Vec<Deployment>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM deployments WHERE (?1 IS NULL OR application_id = ?1) ORDER BY started_at DESC"
        )))
        .bind(application_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(from_row).collect())
    }

    /// Update deployment status
    pub async fn update_status(&self, id: &str, status: DeploymentStatus) -> Result<()> {
        let status_str = status.as_str();
        let finished_at = if matches!(
            status,
            DeploymentStatus::Running | DeploymentStatus::Failed | DeploymentStatus::Cancelled
        ) {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };

        let changed = if let Some(finished) = &finished_at {
            sqlx::query("UPDATE deployments SET status = ?, finished_at = ? WHERE id = ? AND status <> 'cancelled'")
                .bind(status_str).bind(finished).bind(id).execute(&self.pool).await?.rows_affected()
        } else {
            sqlx::query("UPDATE deployments SET status = ? WHERE id = ? AND status <> 'cancelled'")
                .bind(status_str)
                .bind(id)
                .execute(&self.pool)
                .await?
                .rows_affected()
        };
        if changed == 0 {
            anyhow::bail!("Deployment has been cancelled or removed");
        }
        Ok(())
    }

    /// Append to build log
    pub async fn append_log(&self, id: &str, log_line: &str) -> Result<()> {
        let line_with_newline = format!("{}\n", log_line);
        sqlx::query!(
            r#"
            UPDATE deployments
            SET build_log = COALESCE(build_log || ?, ?)
            WHERE id = ?
            "#,
            line_with_newline,
            line_with_newline,
            id
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Set container ID for deployment
    pub async fn set_container_id(&self, id: &str, container_id: &str) -> Result<()> {
        sqlx::query!(
            "UPDATE deployments SET container_id = ? WHERE id = ?",
            container_id,
            id
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Get the latest successful deployment for an application
    pub async fn get_latest_running(&self, application_id: &str) -> Result<Option<Deployment>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM deployments WHERE application_id = ? AND status = 'running' ORDER BY started_at DESC LIMIT 1"
        )))
        .bind(application_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(from_row))
    }

    /// Record what started a deployment and from which branch.
    pub async fn set_origin(&self, id: &str, trigger: &str, branch: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE deployments SET trigger=?,branch=? WHERE id=?")
            .bind(trigger).bind(branch).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    /// Record why a deployment failed, in words a person can act on.
    pub async fn set_failure(&self, id: &str, reason: &str) -> Result<()> {
        sqlx::query("UPDATE deployments SET failure=? WHERE id=?")
            .bind(reason).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    /// Close deployments cut off by a restart, and move their services off
    /// "building" so they can be deployed again. Returns how many were closed.
    pub async fn close_interrupted(&self) -> Result<u64> {
        const REASON: &str = "AppRun restarted during this deploy. Deploy again to continue.";
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE applications SET updated_at=?,status=CASE WHEN EXISTS(SELECT 1 FROM deployments d WHERE d.application_id=applications.id AND d.status='running') THEN 'running' ELSE 'failed' END
            WHERE status='building' OR id IN (SELECT application_id FROM deployments WHERE status IN ('queued','cloning','building','deploying'))")
            .bind(Utc::now().to_rfc3339()).execute(&mut *tx).await?;
        let closed = sqlx::query("UPDATE deployments SET status='failed',finished_at=?,failure=?,build_log=COALESCE(build_log,'')||? WHERE status IN ('queued','cloning','building','deploying')")
            .bind(Utc::now().to_rfc3339()).bind(REASON).bind(format!("ERROR: {REASON}\n"))
            .execute(&mut *tx).await?.rows_affected();
        tx.commit().await?;
        Ok(closed)
    }

    /// Cancel a deployment (if it's still in progress)
    pub async fn cancel(&self, id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let result = sqlx::query!(
            r#"
            UPDATE deployments
            SET status = 'cancelled', finished_at = ?
            WHERE id = ? AND status NOT IN ('running', 'failed', 'cancelled', 'rolled_back')
            "#,
            now,
            id
        )
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}
