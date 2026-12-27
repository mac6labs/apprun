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
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/applications/:id/runtime-logs", get(application_logs))
        .route("/applications/:id/log-search", get(search))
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

/// Every container whose output is still available, running ones first.
async fn log_sources(state: &SharedState, id: &str) -> Result<(Vec<RuntimeLogSource>, Option<String>), Error> {
    let app = ApplicationRepository::new(state.db.clone())
        .find_by_id(id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "Application not found".into()))?;
    let docker = state
        .docker
        .as_ref()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
    let (active, archives) = tokio::join!(
        docker.runtime_log_sources(id),
        docker.archived_runtime_sources(id)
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
    ).bind(id).bind(id).fetch_all(&state.db).await.map_err(internal)?;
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
            .bind(id).fetch_optional(&state.db).await.map_err(internal)?;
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
        .bind(id)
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
    Ok((sources, warning))
}

async fn application_logs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<LogQuery>,
) -> Result<Json<LogsResponse>, Error> {
    let (sources, mut warning) = log_sources(&state, &id).await?;
    let docker = state
        .docker
        .as_ref()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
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

/// Lines read from each container before filtering.
const SEARCH_TAIL: usize = 2_000;
const MAX_SOURCES: usize = 24;

#[derive(Deserialize)]
struct SearchQuery {
    process: Option<String>,
    #[serde(default)]
    q: String,
    /// "error", or "warning" for warnings and errors.
    #[serde(default)]
    level: String,
    minutes: Option<i64>,
    limit: Option<usize>,
}
#[derive(Serialize)]
struct FoundLine {
    timestamp: String,
    stream: String,
    message: String,
    level: &'static str,
    name: String,
    source: String,
}

/// Lines from all of a service's containers, merged by time and filtered.
async fn search(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<serde_json::Value>, Error> {
    let (sources, mut warning) = log_sources(&state, &id).await?;
    let docker = state
        .docker
        .as_ref()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
    let since = query
        .minutes
        .filter(|v| *v > 0)
        .map(|v| (chrono::Utc::now() - chrono::Duration::minutes(v.min(100_000))).format("%Y-%m-%dT%H:%M:%S").to_string());
    let text = query.q.trim().to_lowercase();
    let wanted: Vec<_> = sources
        .iter()
        .filter(|s| query.process.as_deref().filter(|v| !v.is_empty()).is_none_or(|v| s.process_id.as_deref() == Some(v)))
        .cloned()
        .collect();
    if wanted.len() > MAX_SOURCES {
        warning = Some(format!("Showing the {MAX_SOURCES} most recent containers."));
    }
    let parts: Vec<Vec<FoundLine>> = stream::iter(wanted.into_iter().take(MAX_SOURCES))
        .map(|source| {
            let (id, since, text, level) = (&id, &since, &text, query.level.as_str());
            async move {
                let lines = if source.status == "archived" {
                    docker.archived_runtime_lines(id, &source.id, SEARCH_TAIL).await
                } else {
                    docker.runtime_log_lines(&source.id, SEARCH_TAIL).await
                };
                lines
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|line| since.as_ref().is_none_or(|v| line.timestamp.as_str() >= v.as_str()))
                    .map(|mut line| {
                        line.message = plain_text(&line.message);
                        line
                    })
                    .filter(|line| text.is_empty() || line.message.to_lowercase().contains(text.as_str()))
                    .map(|line| FoundLine {
                        level: line_level(&line.message),
                        timestamp: line.timestamp,
                        stream: line.stream,
                        message: line.message,
                        name: source.name.clone(),
                        source: source.id.chars().take(12).collect(),
                    })
                    .filter(|line| match level {
                        "error" => line.level == "error",
                        "warning" => matches!(line.level, "error" | "warning"),
                        _ => true,
                    })
                    .collect()
            }
        })
        .buffered(6)
        .collect()
        .await;
    let mut lines: Vec<FoundLine> = parts.into_iter().flatten().collect();
    lines.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    let found = lines.len();
    let limit = query.limit.unwrap_or(500).clamp(1, SEARCH_TAIL * MAX_SOURCES);
    let lines = lines.split_off(found.saturating_sub(limit));
    Ok(Json(serde_json::json!({
        "lines": lines,
        "found": found,
        "containers": sources.len(),
        "retention_hours": docker.runtime_log_hours(),
        "warning": warning,
    })))
}

/// Drops terminal color codes, such as `ESC[32m`.
fn plain_text(message: &str) -> String {
    let mut plain = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
        } else if chars.next_if_eq(&'[').is_some() {
            // Parameters end at the first character from @ to ~.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    plain
}

/// Finds the level a log line states near its start, in the common formats:
/// `level=warn`, `"level":"error"`, `[ERROR]`, `WARN message`, `Error: …`.
fn line_level(message: &str) -> &'static str {
    let named = |word: &str| match word.to_ascii_lowercase().as_str() {
        "error" | "err" | "fatal" | "critical" | "crit" | "panic" | "emerg" | "alert" | "severe" => "error",
        "warn" | "warning" => "warning",
        "info" | "notice" | "debug" | "trace" => "info",
        _ => "",
    };
    if message.trim_start().starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(message) {
            let field = ["level", "severity", "lvl", "levelname"].iter().find_map(|k| value.get(k));
            return match field {
                Some(serde_json::Value::String(v)) => named(v),
                // Numbers used by pino and bunyan.
                Some(v) => match v.as_i64() {
                    Some(50..) => "error",
                    Some(40..) => "warning",
                    _ => "info",
                },
                None => "",
            };
        }
    }
    if message.starts_with("Traceback (most recent call last)") || message.starts_with("panic:") {
        return "error";
    }
    let head: String = message.chars().take(120).collect();
    if let Some((_, rest)) = head.split_once("level=") {
        let word: String = rest.trim_start_matches('"').chars().take_while(|c| c.is_ascii_alphabetic()).collect();
        return named(&word);
    }
    // Only the first words can be a level. Later ones are part of the text.
    for (position, raw) in head.split_whitespace().take(6).enumerate() {
        let marked = raw.starts_with('[') || raw.ends_with(':') || raw.ends_with(']') || raw.contains('|');
        let word = raw.trim_matches(|c: char| !c.is_ascii_alphabetic());
        let upper = word.len() > 2 && word.chars().all(|c| c.is_ascii_uppercase());
        // Exception names such as "TypeError:" start a stack trace.
        if position == 0 && raw.ends_with(':') && (word.ends_with("Error") || word.ends_with("Exception")) {
            return "error";
        }
        if (upper || marked) && !named(word).is_empty() {
            return named(word);
        }
    }
    ""
}

/// Application, container, status, finish time and logs kept by older versions.
type ExecutionRow = (String, Option<String>, String, Option<i64>, String);

async fn execution_logs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<RuntimeLogLine>>, Error> {
    let row: Option<ExecutionRow> =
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

#[cfg(test)]
mod tests {
    use super::{line_level, plain_text};

    #[test]
    fn drops_color_codes() {
        assert_eq!(plain_text("\u{1b}[2m12:00\u{1b}[0m \u{1b}[33m WARN\u{1b}[0m slow"), "12:00  WARN slow");
        assert_eq!(plain_text("plain [x]"), "plain [x]");
    }

    #[test]
    fn reads_levels_from_common_formats() {
        for (line, level) in [
            ("2026-01-02 03:04:05 ERROR db: connection lost", "error"),
            ("[error] 12#12: open() failed", "error"),
            ("Error: listen EADDRINUSE", "error"),
            ("TypeError: x is not a function", "error"),
            ("Traceback (most recent call last):", "error"),
            ("time=2026 level=warning msg=\"slow\"", "warning"),
            ("WARN retrying", "warning"),
            (r#"{"level":"error","msg":"x"}"#, "error"),
            (r#"{"level":40,"msg":"x"}"#, "warning"),
            (r#"{"level":30,"msg":"error"}"#, "info"),
            (r#"{"msg":"no level"}"#, ""),
            ("INFO: started, 0 error found", "info"),
            ("GET /errors 200", ""),
            ("handled an error in the parser", ""),
            ("", ""),
        ] {
            assert_eq!(line_level(line), level, "{line}");
        }
    }
}
