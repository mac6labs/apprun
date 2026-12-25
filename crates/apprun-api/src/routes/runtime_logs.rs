use super::processes::{internal, Error};
use crate::app_state::SharedState;
use apprun_db::repositories::ApplicationRepository;
use apprun_docker::{RuntimeLogLine, RuntimeLogSource};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/applications/:id/runtime-logs", get(application_logs))
        .route("/executions/:id/logs", get(execution_logs))
}

#[derive(Deserialize)]
struct LogQuery {
    source: Option<String>,
    tail: Option<usize>,
}

#[derive(Serialize)]
struct LogsResponse {
    sources: Vec<RuntimeLogSource>,
    selected: Option<String>,
    lines: Vec<RuntimeLogLine>,
    retention_hours: u64,
    warning: Option<String>,
}

async fn application_logs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<LogQuery>,
) -> Result<Json<LogsResponse>, Error> {
    let app = ApplicationRepository::new(state.db.clone())
        .find_by_id(&id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "Application not found".into()))?;
    let docker = state
        .docker
        .as_ref()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
    let (active, archives) = tokio::join!(
        docker.runtime_log_sources(&id),
        docker.archived_runtime_sources(&id)
    );
    let mut warning = None;
    let mut sources = match active {
        Ok(sources) => sources,
        Err(_) => {
            warning = Some("Live container logs are unavailable.".into());
            Vec::new()
        }
    };
    // Existing replicas and worker executions may predate the application label.
    let tracked: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT r.container_id,p.name,p.id,r.status FROM replicas r JOIN processes p ON p.id=r.process_id WHERE p.application_id=?
         UNION ALL SELECT e.container_id,p.name,p.id,e.status FROM worker_executions e JOIN processes p ON p.id=e.process_id
           WHERE p.application_id=? AND e.container_id IS NOT NULL AND e.status IN ('queued','running','cancelling')"
    ).bind(&id).bind(&id).fetch_all(&state.db).await.map_err(internal)?;
    for (container, name, process_id, status) in tracked {
        if !sources.iter().any(|source| source.id == container) {
            sources.push(RuntimeLogSource {
                id: container,
                name,
                process_id: Some(process_id),
                status,
            });
        }
    }
    if app.build_strategy.as_str() == "docker_compose" && sources.is_empty() {
        let previous: Option<String> = sqlx::query_scalar("SELECT container_id FROM deployments WHERE application_id=? AND container_id IS NOT NULL ORDER BY started_at DESC LIMIT 1")
            .bind(&id).fetch_optional(&state.db).await.map_err(internal)?;
        if let Some(container) = previous {
            if docker.inspect_container(&container).await.is_ok() {
                sources.push(RuntimeLogSource {
                    id: container,
                    name: app.name.clone(),
                    process_id: None,
                    status: "running".into(),
                });
            }
        }
    }
    for archive in archives.map_err(internal)? {
        if !sources.iter().any(|source| source.id == archive.id) {
            sources.push(archive);
        }
    }
    let process_names: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(
            "SELECT id,name FROM processes WHERE application_id=?",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await
        .map_err(internal)?
        .into_iter()
        .collect();
    for source in &mut sources {
        if let Some(name) = source
            .process_id
            .as_ref()
            .and_then(|process| process_names.get(process))
        {
            source.name = name.clone();
        }
    }
    sources.sort_by(|a, b| {
        (a.status == "archived", &a.name, &a.id).cmp(&(b.status == "archived", &b.name, &b.id))
    });
    let selected = query
        .source
        .as_ref()
        .and_then(|id| sources.iter().find(|source| &source.id == id))
        .or_else(|| sources.first());
    let tail = query.tail.unwrap_or(250).clamp(1, 1_000);
    let mut lines = Vec::new();
    if let Some(source) = selected {
        if source.status == "archived" {
            lines = docker
                .archived_runtime_lines(&id, &source.id, tail)
                .await
                .map_err(internal)?;
        } else {
            match docker.runtime_log_lines(&source.id, tail).await {
                Ok(result) => lines = result,
                Err(_) => {
                    lines = docker
                        .archived_runtime_lines(&id, &source.id, tail)
                        .await
                        .map_err(internal)?;
                    if lines.is_empty() {
                        warning =
                            Some("This container's logs are unavailable or have expired.".into());
                    }
                }
            }
        }
    }
    let selected = selected.map(|source| source.id.clone());
    Ok(Json(LogsResponse {
        sources,
        selected,
        lines,
        retention_hours: docker.runtime_log_hours(),
        warning,
    }))
}

async fn execution_logs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<RuntimeLogLine>>, Error> {
    let row: Option<(String, Option<String>, String, Option<i64>, String)> =
        sqlx::query_as("SELECT p.application_id,e.container_id,e.status,e.finished_at,e.logs FROM worker_executions e JOIN processes p ON p.id=e.process_id WHERE e.id=?")
            .bind(&id).fetch_optional(&state.db).await.map_err(internal)?;
    let (application, container, status, finished_at, legacy_logs) =
        row.ok_or((StatusCode::NOT_FOUND, "Execution not found".into()))?;
    let docker = state
        .docker
        .as_ref()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
    let cutoff = chrono::Utc::now().timestamp() - (docker.runtime_log_hours() * 3600) as i64;
    if finished_at.is_some_and(|finished| finished < cutoff) {
        return Ok(Json(Vec::new()));
    }
    if let Some(container) = container {
        if matches!(status.as_str(), "queued" | "running" | "cancelling") {
            if let Ok(lines) = docker.runtime_log_lines(&container, 1_000).await {
                return Ok(Json(lines));
            }
        }
        let archived = docker
            .archived_runtime_lines(&application, &container, 1_000)
            .await
            .map_err(internal)?;
        if !archived.is_empty() {
            return Ok(Json(archived));
        }
        if let Ok(lines) = docker.runtime_log_lines(&container, 1_000).await {
            if !lines.is_empty() {
                return Ok(Json(lines));
            }
        }
    }
    Ok(Json(
        legacy_logs
            .lines()
            .map(|message| RuntimeLogLine {
                timestamp: String::new(),
                stream: "console".into(),
                message: message.to_owned(),
            })
            .collect(),
    ))
}

/// Expire archived runtime logs and legacy worker output without removing execution history.
pub fn spawn_cleanup(state: SharedState) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            timer.tick().await;
            let Some(docker) = &state.docker else {
                continue;
            };
            if let Err(error) = docker.prune_runtime_logs().await {
                tracing::warn!("Runtime log cleanup: {}", error);
            }
            let cutoff =
                chrono::Utc::now().timestamp() - (docker.runtime_log_hours() * 3600) as i64;
            if let Err(error) = sqlx::query("UPDATE worker_executions SET logs='' WHERE logs<>'' AND finished_at IS NOT NULL AND finished_at<?")
                .bind(cutoff).execute(&state.db).await {
                tracing::warn!("Worker log cleanup: {}", error);
            }
        }
    });
}
