use super::processes::{find, internal, Error};
use crate::{
    app_state::SharedState,
    services::workers::{enqueue, next_run, Execution},
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/jobs", get(jobs))
        .route("/workers/:id/run", post(run))
        .route("/workers/:id/executions", get(list))
        .route("/executions/:id/cancel", post(cancel))
}
async fn run(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let p = find(&state, &id).await?;
    let execution = enqueue(&state, &p, None)
        .await
        .map_err(|e| (StatusCode::CONFLICT, e.to_string()))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"execution_id":execution})),
    ))
}
/// A worker that runs on a schedule or on demand, with its latest run.
#[derive(serde::Serialize, sqlx::FromRow)]
struct Job {
    process_id: String,
    application_id: String,
    application: String,
    name: String,
    mode: String,
    schedule: Option<String>,
    timezone: String,
    enabled: bool,
    deployed: bool,
    status: Option<String>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    attempt: Option<i64>,
    retry_at: Option<i64>,
    #[sqlx(skip)]
    next_at: Option<i64>,
}
const JOBS: &str = "SELECT p.id process_id,a.id application_id,a.name application,p.name,p.mode,p.schedule,p.timezone,p.enabled,
        p.active_release_id IS NOT NULL deployed,e.status,e.started_at,e.finished_at,e.attempt,e.retry_at
    FROM processes p JOIN applications a ON a.id=p.application_id
    LEFT JOIN worker_executions e ON e.id=(SELECT id FROM worker_executions WHERE process_id=p.id
        ORDER BY COALESCE(started_at,scheduled_at,finished_at) DESC,rowid DESC LIMIT 1)
    WHERE p.kind='worker' AND p.mode IN ('scheduled','on_demand') ORDER BY a.name,p.name";
async fn jobs(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let mut jobs: Vec<Job> = sqlx::query_as(JOBS).fetch_all(&state.db).await.map_err(internal)?;
    let now = chrono::Utc::now();
    for job in &mut jobs {
        if job.mode == "scheduled" && job.enabled && job.deployed {
            job.next_at = next_run(job.schedule.as_deref().unwrap_or_default(), &job.timezone, now);
        }
    }
    Ok(Json(json!({"jobs":jobs})))
}
async fn list(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let rows:Vec<Execution>=sqlx::query_as("SELECT * FROM worker_executions WHERE process_id=? ORDER BY COALESCE(started_at,scheduled_at,finished_at) DESC LIMIT 100").bind(id).fetch_all(&state.db).await.map_err(internal)?;
    Ok(Json(json!({"executions":rows})))
}
async fn cancel(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    // A failed run waiting for its retry is "cancelled" by dropping the retry.
    let dropped = sqlx::query("UPDATE worker_executions SET retry_at=NULL WHERE id=? AND retry_at IS NOT NULL")
        .bind(&id).execute(&state.db).await.map_err(internal)?;
    if dropped.rows_affected() > 0 {
        return Ok(StatusCode::ACCEPTED);
    }
    let r=sqlx::query("UPDATE worker_executions SET status='cancelling' WHERE id=? AND status IN ('queued','running')").bind(id).execute(&state.db).await.map_err(internal)?;
    if r.rows_affected() == 0 {
        return Err((StatusCode::CONFLICT, "Execution is not active".into()));
    }
    Ok(StatusCode::ACCEPTED)
}
