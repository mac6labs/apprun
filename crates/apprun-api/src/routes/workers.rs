use super::processes::{find, internal, Error};
use crate::{
    app_state::SharedState,
    services::workers::{enqueue, Execution},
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
