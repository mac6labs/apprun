use super::processes::{internal, Error};
use crate::app_state::SharedState;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, StatusCode},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{io, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_UPLOAD: u64 = 1024 * 1024 * 1024;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/database/export", get(export))
        .route("/database/import", post(import))
}

async fn export(State(state): State<SharedState>) -> Result<Response, Error> {
    let snapshot = apprun_db::backup::snapshot(&state.db, &std::env::temp_dir())
        .await
        .map_err(internal)?;
    let file = tokio::fs::File::open(snapshot.path())
        .await
        .map_err(internal)?;
    let size = file.metadata().await.map_err(internal)?.len();
    let stream =
        futures_util::stream::try_unfold((file, snapshot), |(mut file, snapshot)| async move {
            let mut chunk = vec![0u8; 64 * 1024];
            let count = file.read(&mut chunk).await?;
            if count == 0 {
                Ok::<_, io::Error>(None)
            } else {
                chunk.truncate(count);
                Ok(Some((chunk, (file, snapshot))))
            }
        });
    let filename = format!(
        "apprun-{}.sqlite",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "application/vnd.sqlite3")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .header(header::CONTENT_LENGTH, size)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .map_err(internal)
}

async fn import(
    State(state): State<SharedState>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), Error> {
    let _lock = state.database_import.try_lock().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "Database import already in progress".into(),
        )
    })?;
    if apprun_db::backup::pending_path(&state.config.database.url)
        .map_err(internal)?
        .exists()
    {
        return Err((
            StatusCode::CONFLICT,
            "Database import is already pending".into(),
        ));
    }
    let upload = tempfile::NamedTempFile::new().map_err(internal)?;
    let mut file = tokio::fs::File::from_std(upload.reopen().map_err(internal)?);
    let mut stream = request.into_body().into_data_stream();
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(internal)?;
        size = size.saturating_add(chunk.len() as u64);
        if size > MAX_UPLOAD {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "Backup exceeds 1 GiB".into()));
        }
        file.write_all(&chunk).await.map_err(internal)?;
    }
    file.sync_all().await.map_err(internal)?;
    drop(file);
    if size < 100 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Upload a valid AppRun SQLite backup".into(),
        ));
    }
    apprun_db::backup::stage_import(&state.db, &state.config.database.url, upload.path())
        .await
        .map_err(|e| {
            tracing::warn!("Database import rejected: {e}");
            (
                StatusCode::BAD_REQUEST,
                "Invalid or incompatible AppRun database backup".into(),
            )
        })?;
    // Let the response reach the browser before the Docker restart policy
    // restarts AppRun and applies the staged snapshot during boot.
    let restart = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        restart.restart_requested.notify_one();
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"status":"restart_pending"})),
    ))
}
