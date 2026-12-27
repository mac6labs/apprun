use super::processes::{internal, Error};
use crate::app_state::SharedState;
use crate::services::backups::{self, Storage};
use axum::{extract::State, http::StatusCode, routing::{get, post}, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/backups", get(status).put(save).delete(remove))
        .route("/backups/run", post(run))
}

#[derive(Serialize, sqlx::FromRow)]
struct Run {
    trigger: String,
    status: String,
    object_key: Option<String>,
    size: Option<i64>,
    message: Option<String>,
    started_at: i64,
    finished_at: Option<i64>,
}

async fn status(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let runs: Vec<Run> = sqlx::query_as("SELECT trigger,status,object_key,size,message,started_at,finished_at FROM backup_runs ORDER BY started_at DESC LIMIT 5")
        .fetch_all(&state.db).await.map_err(internal)?;
    let (storage, error) = match backups::load(&state).await {
        Ok(storage) => (storage, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let next = match &storage {
        Some(storage) => Some(backups::next_due(&state, storage).await.map_err(internal)?),
        None => None,
    };
    // The secret key is never returned.
    Ok(Json(json!({
        "storage": storage.map(|s| json!({
            "endpoint": s.endpoint, "region": s.region, "bucket": s.bucket, "folder": s.folder,
            "access_key": s.access_key, "every_hours": s.every_hours, "keep": s.keep,
        })),
        "next_at": next,
        "runs": runs,
        "error": error,
    })))
}

#[derive(Deserialize)]
struct SaveRequest {
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    region: String,
    bucket: String,
    #[serde(default)]
    folder: String,
    access_key: String,
    /// Leave empty to keep the saved one.
    #[serde(default)]
    secret_key: String,
    every_hours: i64,
    keep: i64,
}
async fn save(State(state): State<SharedState>, Json(req): Json<SaveRequest>) -> Result<Json<Value>, Error> {
    let bad = |e: anyhow::Error| (StatusCode::BAD_REQUEST, e.to_string());
    let saved = backups::load(&state).await.ok().flatten();
    let instance = saved.as_ref().map(|s| s.instance.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..8].to_owned());
    let reuse = req.secret_key.trim().is_empty();
    let secret_key = match &saved {
        Some(s) if reuse => s.secret_key.clone(),
        _ => req.secret_key,
    };
    let storage = backups::normalize(Storage {
        endpoint: req.endpoint, region: req.region, bucket: req.bucket, folder: req.folder,
        access_key: req.access_key, secret_key, every_hours: req.every_hours, keep: req.keep, instance,
    }).map_err(bad)?;
    if reuse && saved.is_some_and(|s| s.endpoint != storage.endpoint || s.access_key != storage.access_key) {
        return Err((StatusCode::BAD_REQUEST, "Enter the secret key for the new address or access key".into()));
    }
    storage.test().await.map_err(|e| (StatusCode::BAD_GATEWAY, format!("Not saved. {e}")))?;
    backups::save(&state, &storage).await.map_err(internal)?;
    status(State(state)).await
}

async fn remove(State(state): State<SharedState>) -> Result<StatusCode, Error> {
    backups::remove(&state).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn run(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    // Keep going if the browser closes before the upload ends.
    let task = state.clone();
    tokio::spawn(async move { backups::run(&task, "manual").await })
        .await
        .map_err(internal)?
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    status(State(state)).await
}
