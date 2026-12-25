use crate::app_state::SharedState;
use anyhow::{anyhow, Result};
use apprun_core::models::Process;
use apprun_db::repositories::{DeploymentRepository, ProcessRepository};
use chrono::{DateTime, Utc};
use std::{collections::HashMap, str::FromStr, time::Duration};

pub fn schedule(expression: &str, zone: &str) -> Result<(cron::Schedule, chrono_tz::Tz)> {
    if expression.split_whitespace().count() != 5 {
        return Err(anyhow!("Cron requires five fields"));
    }
    let expression = format!("0 {expression}");
    Ok((
        cron::Schedule::from_str(&expression)?,
        zone.parse().map_err(|_| anyhow!("Invalid time zone"))?,
    ))
}
#[derive(Clone, serde::Serialize, sqlx::FromRow)]
pub struct Execution {
    pub id: String,
    pub process_id: String,
    pub release_id: String,
    pub trigger: String,
    pub scheduled_at: Option<i64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub status: String,
    pub container_id: Option<String>,
    pub exit_code: Option<i64>,
    pub logs: String,
}

pub async fn enqueue(state: &SharedState, p: &Process, scheduled: Option<i64>) -> Result<String> {
    if !p.enabled || p.kind != "worker" || p.mode == "continuous" {
        return Err(anyhow!("Worker is not enabled for executions"));
    }
    let release = p
        .active_release_id
        .as_deref()
        .ok_or_else(|| anyhow!("Deploy the worker first"))?;
    let id = uuid::Uuid::new_v4().to_string();
    let trigger = if scheduled.is_some() {
        "scheduled"
    } else {
        "manual"
    };
    // Re-check the current process inside INSERT so a stale scheduler snapshot
    // cannot enqueue work after the process has been disabled or offboarded.
    let result = sqlx::query("INSERT OR IGNORE INTO worker_executions(id,process_id,release_id,trigger,scheduled_at,status)
        SELECT ?,id,active_release_id,?,?,'queued' FROM processes
        WHERE id=? AND enabled=1 AND kind='worker' AND mode<>'continuous' AND active_release_id=?")
        .bind(&id).bind(trigger).bind(scheduled).bind(&p.id).bind(release)
        .execute(&state.db).await?;
    if result.rows_affected() == 0 {
        if let Some(slot) = scheduled {
            sqlx::query("INSERT OR IGNORE INTO worker_executions(id,process_id,release_id,trigger,scheduled_at,finished_at,status)
                SELECT ?,id,active_release_id,?,?,unixepoch(),'skipped' FROM processes
                WHERE id=? AND enabled=1 AND kind='worker' AND mode<>'continuous' AND active_release_id=?")
                .bind(&id).bind(trigger).bind(slot).bind(&p.id).bind(release).execute(&state.db).await?;
        }
        return Err(anyhow!(
            "Execution already active or schedule already recorded"
        ));
    }
    let state = state.clone();
    let id_copy = id.clone();
    tokio::spawn(async move {
        run(state, id_copy).await;
    });
    Ok(id)
}
async fn run(state: SharedState, id: String) {
    if let Err(e) = execute(&state, &id).await {
        tracing::warn!("Worker execution {}: {}", id, e);
        let _=sqlx::query("UPDATE worker_executions SET status='failed',finished_at=unixepoch(),logs=? WHERE id=? AND status IN ('queued','running','cancelling')").bind(e.to_string()).bind(id).execute(&state.db).await;
    }
}
async fn execute(state: &SharedState, id: &str) -> Result<()> {
    let e: Execution = sqlx::query_as("SELECT * FROM worker_executions WHERE id=?")
        .bind(id)
        .fetch_one(&state.db)
        .await?;
    let p = ProcessRepository::new(state.db.clone())
        .find(&e.process_id)
        .await?
        .ok_or_else(|| anyhow!("Worker removed"))?;
    let docker = state
        .docker
        .as_ref()
        .ok_or_else(|| anyhow!("Docker unavailable"))?;
    let release = DeploymentRepository::new(state.db.clone())
        .find_by_id(&e.release_id)
        .await?
        .ok_or_else(|| anyhow!("Release removed"))?;
    let container = if let Some(container) = e.container_id {
        container
    } else {
        if e.status == "cancelling" {
            sqlx::query("UPDATE worker_executions SET status='cancelled',finished_at=unixepoch() WHERE id=?").bind(id).execute(&state.db).await?;
            return Ok(());
        }
        docker.ensure_network(&state.gateway.config.network).await?;
        let config = super::process_runtime::config(
            &state.db,
            &p,
            &release.image_tag,
            &state.config.get_secret_key(),
            &state.gateway.config.network,
            format!("apprun-run-{id}"),
            true,
        )
        .await?;
        let container = docker
            .create_labeled_container(
                config,
                HashMap::from([
                    ("apprun.execution".into(), id.into()),
                    ("apprun.application".into(), p.application_id.clone()),
                    ("apprun.process".into(), p.id.clone()),
                ]),
            )
            .await?;
        sqlx::query("UPDATE worker_executions SET container_id=?,started_at=unixepoch(),status=CASE WHEN status='cancelling' THEN status ELSE 'running' END WHERE id=?").bind(&container).bind(id).execute(&state.db).await?;
        if let Err(e) = docker.start_container(&container).await {
            let _ = docker.remove_application_container(&container, true, &p.application_id, Some(&p.id)).await;
            return Err(e);
        }
        container
    };
    let started = e.started_at.unwrap_or_else(|| Utc::now().timestamp());
    let (status, exit) = loop {
        let s: String = sqlx::query_scalar("SELECT status FROM worker_executions WHERE id=?")
            .bind(id)
            .fetch_one(&state.db)
            .await?;
        if s == "cancelling" {
            let _ = docker
                .stop_container(&container, Some(p.stop_grace_seconds))
                .await;
            break ("cancelled", None);
        }
        if Utc::now().timestamp() - started >= p.timeout_seconds {
            let _ = docker
                .stop_container(&container, Some(p.stop_grace_seconds))
                .await;
            break ("timed_out", None);
        }
        let inspected = docker.inspect_container(&container).await?;
        if let Some(s) = inspected.state {
            if !s.running.unwrap_or(false) {
                let code = s.exit_code;
                break (if code == Some(0) { "success" } else { "failed" }, code);
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    // Preserve stdout/stderr in the short-lived runtime archive before Docker removes it.
    // Execution history stays in SQLite without duplicating the captured output.
    sqlx::query("UPDATE worker_executions SET status=?,exit_code=?,logs='',finished_at=unixepoch() WHERE id=?")
        .bind(status).bind(exit).bind(id).execute(&state.db).await?;
    let _ = docker.remove_application_container(&container, true, &p.application_id, Some(&p.id)).await;
    Ok(())
}

pub fn spawn_scheduler(state: SharedState) {
    tokio::spawn(async move {
        let active: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM worker_executions WHERE status IN ('queued','running','cancelling')",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        for id in active {
            let state = state.clone();
            tokio::spawn(run(state, id));
        }
        let mut timer = tokio::time::interval(Duration::from_secs(15));
        loop {
            timer.tick().await;
            let now = Utc::now().timestamp() / 60 * 60;
            let at = DateTime::from_timestamp(now, 0).unwrap();
            let rows:Vec<Process>=sqlx::query_as("SELECT * FROM processes WHERE kind='worker' AND mode='scheduled' AND enabled=1 AND active_release_id IS NOT NULL").fetch_all(&state.db).await.unwrap_or_default();
            for p in rows {
                if let Some(expr) = &p.schedule {
                    if let Ok((schedule, zone)) = schedule(expr, &p.timezone) {
                        let local = at.with_timezone(&zone);
                        if schedule
                            .after(&(local - chrono::Duration::seconds(1)))
                            .next()
                            == Some(local)
                        {
                            let _ = enqueue(&state, &p, Some(now)).await;
                        }
                    }
                }
            }
            let _ = sqlx::query(
                "DELETE FROM worker_executions WHERE finished_at < unixepoch()-2592000",
            )
            .execute(&state.db)
            .await;
        }
    });
}
