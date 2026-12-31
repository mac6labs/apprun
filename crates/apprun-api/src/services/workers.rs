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

/// When a schedule fires next after `now`, as a Unix time.
pub fn next_run(expression: &str, zone: &str, now: DateTime<Utc>) -> Option<i64> {
    let (schedule, zone) = schedule(expression, zone).ok()?;
    let next = schedule.after(&now.with_timezone(&zone)).next()?;
    Some(next.timestamp())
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
    /// 1 for the first run, then one more for each retry.
    pub attempt: i64,
    /// When a failed run will be tried again.
    pub retry_at: Option<i64>,
}

/// Starts a run now, or records one for its schedule slot.
pub async fn enqueue(state: &SharedState, p: &Process, scheduled: Option<i64>) -> Result<String> {
    let trigger = if scheduled.is_some() { "scheduled" } else { "manual" };
    start(state, p, scheduled, trigger, 1).await
}

async fn start(state: &SharedState, p: &Process, scheduled: Option<i64>, trigger: &str, attempt: i64) -> Result<String> {
    if !p.enabled || p.kind != "worker" || p.mode == "continuous" {
        return Err(anyhow!("Worker is not enabled for executions"));
    }
    let release = p
        .active_release_id
        .as_deref()
        .ok_or_else(|| anyhow!("Deploy the worker first"))?;
    let id = uuid::Uuid::new_v4().to_string();
    // Re-check the current process inside INSERT so a stale scheduler snapshot
    // cannot enqueue work after the process has been disabled or offboarded.
    let result = sqlx::query("INSERT OR IGNORE INTO worker_executions(id,process_id,release_id,trigger,scheduled_at,attempt,status)
        SELECT ?,id,active_release_id,?,?,?,'queued' FROM processes
        WHERE id=? AND enabled=1 AND kind='worker' AND mode<>'continuous' AND active_release_id=?")
        .bind(&id).bind(trigger).bind(scheduled).bind(attempt).bind(&p.id).bind(release)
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
    // A new run replaces a retry that is still waiting.
    sqlx::query("UPDATE worker_executions SET retry_at=NULL WHERE process_id=? AND retry_at IS NOT NULL")
        .bind(&p.id).execute(&state.db).await?;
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
        let _=sqlx::query("UPDATE worker_executions SET status='failed',finished_at=unixepoch(),logs=? WHERE id=? AND status IN ('queued','running','cancelling')").bind(e.to_string()).bind(&id).execute(&state.db).await;
    }
    if let Err(e) = plan_retry(&state.db, &id).await {
        tracing::warn!("Worker retry {}: {}", id, e);
    }
}

/// Sets when a failed run is tried again. Cancelled runs are not.
async fn plan_retry(db: &sqlx::SqlitePool, id: &str) -> Result<()> {
    sqlx::query("UPDATE worker_executions SET retry_at=(SELECT unixepoch()+p.retry_delay_seconds FROM processes p WHERE p.id=worker_executions.process_id)
        WHERE id=? AND status IN ('failed','timed_out') AND attempt<=(SELECT p.max_retries FROM processes p WHERE p.id=worker_executions.process_id AND p.enabled=1)")
        .bind(id).execute(db).await?;
    Ok(())
}

async fn run_due_retries(state: &SharedState) -> Result<()> {
    let due: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT id,process_id,attempt FROM worker_executions WHERE retry_at<=unixepoch()",
    )
    .fetch_all(&state.db)
    .await?;
    for (id, process, attempt) in due {
        let claimed = sqlx::query("UPDATE worker_executions SET retry_at=NULL WHERE id=? AND retry_at IS NOT NULL")
            .bind(&id).execute(&state.db).await?.rows_affected();
        if claimed == 0 {
            continue;
        }
        if let Some(p) = ProcessRepository::new(state.db.clone()).find(&process).await? {
            // Fails when the worker was stopped or is already running again.
            if let Err(e) = start(state, &p, None, "retry", attempt + 1).await {
                tracing::info!("Retry of {id} dropped: {e}");
            }
        }
    }
    Ok(())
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
        let retries = state.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(2));
            loop {
                timer.tick().await;
                if let Err(e) = run_due_retries(&retries).await {
                    tracing::warn!("Worker retries: {e}");
                }
            }
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_run_uses_the_time_zone() {
        let now = DateTime::parse_from_rfc3339("2026-07-01T05:59:30Z").unwrap().with_timezone(&Utc);
        let at = |text: &str| Some(DateTime::parse_from_rfc3339(text).unwrap().timestamp());
        assert_eq!(next_run("*/15 * * * *", "UTC", now), at("2026-07-01T06:00:00Z"));
        assert_eq!(next_run("0 2 * * *", "America/New_York", now), at("2026-07-01T06:00:00Z"));
        assert_eq!(next_run("0 2 * * *", "UTC", now), at("2026-07-02T02:00:00Z"));
        assert_eq!(next_run("nonsense", "UTC", now), None);
    }

    #[tokio::test]
    async fn retries_failures_up_to_the_limit() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        for sql in [
            "CREATE TABLE processes(id TEXT,max_retries INTEGER,retry_delay_seconds INTEGER,enabled INTEGER)",
            "CREATE TABLE worker_executions(id TEXT,process_id TEXT,status TEXT,attempt INTEGER,retry_at INTEGER)",
            "INSERT INTO processes VALUES('p',2,90,1),('off',2,90,0),('none',0,90,1)",
            "INSERT INTO worker_executions VALUES
                ('first','p','failed',1,NULL),('second','p','timed_out',2,NULL),('last','p','failed',3,NULL),
                ('fine','p','success',1,NULL),('stopped','p','cancelled',1,NULL),
                ('disabled','off','failed',1,NULL),('unset','none','failed',1,NULL)",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
        }
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM worker_executions").fetch_all(&db).await.unwrap();
        for id in ids {
            plan_retry(&db, &id).await.unwrap();
        }
        let planned: Vec<(String, i64)> = sqlx::query_as("SELECT id,retry_at-unixepoch() FROM worker_executions WHERE retry_at IS NOT NULL ORDER BY id")
            .fetch_all(&db).await.unwrap();
        assert_eq!(planned.iter().map(|v| v.0.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        assert!(planned.iter().all(|v| (89..=90).contains(&v.1)));
    }
}
