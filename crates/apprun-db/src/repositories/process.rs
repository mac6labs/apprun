use anyhow::Result;
use apprun_core::models::{Process, Replica};
use sqlx::SqlitePool;

pub struct ProcessRepository {
    pool: SqlitePool,
}
impl ProcessRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
    pub async fn list(&self, application_id: &str) -> Result<Vec<Process>> {
        Ok(
            sqlx::query_as("SELECT * FROM processes WHERE application_id = ? ORDER BY name")
                .bind(application_id)
                .fetch_all(&self.pool)
                .await?,
        )
    }
    pub async fn find(&self, id: &str) -> Result<Option<Process>> {
        Ok(sqlx::query_as("SELECT * FROM processes WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }
    pub async fn replicas(&self, id: &str) -> Result<Vec<Replica>> {
        Ok(
            sqlx::query_as("SELECT * FROM replicas WHERE process_id = ? ORDER BY started_at")
                .bind(id)
                .fetch_all(&self.pool)
                .await?,
        )
    }
    pub async fn save(&self, p: &Process) -> Result<()> {
        sqlx::query("INSERT INTO processes (id, application_id, name, kind, mode, command, container_port, desired_replicas, enabled, health_path, cpu_limit, memory_limit, schedule, timezone, timeout_seconds, restart_policy, stop_grace_seconds, max_retries, retry_delay_seconds) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, mode=excluded.mode, command=excluded.command, container_port=excluded.container_port, desired_replicas=excluded.desired_replicas, enabled=excluded.enabled, health_path=excluded.health_path, cpu_limit=excluded.cpu_limit, memory_limit=excluded.memory_limit, schedule=excluded.schedule, timezone=excluded.timezone, timeout_seconds=excluded.timeout_seconds,restart_policy=excluded.restart_policy,stop_grace_seconds=excluded.stop_grace_seconds,max_retries=excluded.max_retries,retry_delay_seconds=excluded.retry_delay_seconds")
            .bind(&p.id).bind(&p.application_id).bind(&p.name).bind(&p.kind).bind(&p.mode).bind(&p.command).bind(p.container_port).bind(p.desired_replicas).bind(p.enabled).bind(&p.health_path).bind(p.cpu_limit).bind(p.memory_limit).bind(&p.schedule).bind(&p.timezone).bind(p.timeout_seconds).bind(&p.restart_policy).bind(p.stop_grace_seconds).bind(p.max_retries).bind(p.retry_delay_seconds).execute(&self.pool).await?;
        Ok(())
    }
}
