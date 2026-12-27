use crate::app_state::SharedState;
use apprun_core::models::Process;
use apprun_db::repositories::ProcessRepository;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/applications/:id/processes", get(list).post(create))
        .route("/processes/:id", patch(update).delete(delete_process))
        .route("/processes/:id/scale", post(scale))
        .route("/processes/:id/start", post(start))
        .route("/processes/:id/stop", post(stop))
        .route("/processes/:id/envs", get(env_keys).post(set_env))
        .route(
            "/processes/:id/envs/:key",
            axum::routing::delete(delete_env),
        )
}
pub type Error = (StatusCode, String);
pub fn internal(e: impl std::fmt::Display) -> Error {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
fn invalid(e: &str) -> Error {
    (StatusCode::BAD_REQUEST, e.into())
}
pub async fn find(state: &SharedState, id: &str) -> Result<Process, Error> {
    ProcessRepository::new(state.db.clone())
        .find(id)
        .await
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, "Process not found".into()))
}
async fn list(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Error> {
    let repo = ProcessRepository::new(state.db.clone());
    let mut rows = Vec::new();
    for process in repo.list(&id).await.map_err(internal)? {
        let replicas = repo.replicas(&process.id).await.map_err(internal)?;
        let port: Option<i64> =
            sqlx::query_scalar("SELECT port FROM port_reservations WHERE process_id=?")
                .bind(&process.id)
                .fetch_optional(&state.db)
                .await
                .map_err(internal)?;
        rows.push(json!({"process": process, "replicas": replicas,"port":port,"upstream":port.map(|p|format!("{}:{}",state.config.gateway.advertised_host,p))}));
    }
    Ok(Json(json!({"processes": rows})))
}
#[derive(Deserialize, Default)]
struct Input {
    name: Option<String>,
    kind: Option<String>,
    mode: Option<String>,
    command: Option<Vec<String>>,
    container_port: Option<i64>,
    desired_replicas: Option<i64>,
    health_path: Option<String>,
    cpu_limit: Option<f64>,
    memory_limit: Option<i64>,
    schedule: Option<String>,
    timezone: Option<String>,
    timeout_seconds: Option<i64>,
    restart_policy: Option<String>,
    stop_grace_seconds: Option<i64>,
    max_retries: Option<i64>,
    retry_delay_seconds: Option<i64>,
    env_vars: Option<HashMap<String, String>>,
    published_port: Option<u16>,
    hostnames: Option<Vec<String>>,
}
fn apply(p: &mut Process, input: Input) -> Result<(), Error> {
    if let Some(v) = input.name {
        p.name = v;
    }
    if let Some(v) = input.kind {
        p.kind = v;
    }
    if let Some(v) = input.mode {
        p.mode = v;
    }
    if let Some(v) = input.command {
        p.command = if v.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&v).map_err(internal)?)
        };
    }
    if let Some(v) = input.container_port {
        p.container_port = Some(v);
    }
    if let Some(v) = input.desired_replicas {
        p.desired_replicas = v;
    }
    if let Some(v) = input.health_path {
        p.health_path = v;
    }
    if let Some(v) = input.cpu_limit {
        p.cpu_limit = Some(v);
    }
    if let Some(v) = input.memory_limit {
        p.memory_limit = Some(v);
    }
    if let Some(v) = input.schedule {
        p.schedule = Some(v);
    }
    if let Some(v) = input.timezone {
        p.timezone = v;
    }
    if let Some(v) = input.timeout_seconds {
        p.timeout_seconds = v;
    }
    if let Some(v) = input.restart_policy {
        p.restart_policy = v;
    }
    if let Some(v) = input.stop_grace_seconds {
        p.stop_grace_seconds = v;
    }
    if let Some(v) = input.max_retries {
        p.max_retries = v;
    }
    if let Some(v) = input.retry_delay_seconds {
        p.retry_delay_seconds = v;
    }
    if !(0..=20).contains(&p.max_retries) || !(1..=86_400).contains(&p.retry_delay_seconds) {
        return Err(invalid("Retry up to 20 times, waiting between 1 second and 24 hours"));
    }
    if !matches!(
        p.restart_policy.as_str(),
        "no" | "always" | "unless-stopped" | "on-failure"
    ) || !(1..=300).contains(&p.stop_grace_seconds)
    {
        return Err(invalid("Invalid restart or stop policy"));
    }
    if p.name.trim().is_empty() || p.name.len() > 100 {
        return Err(invalid("Process name required"));
    }
    if !matches!(p.kind.as_str(), "http" | "worker")
        || !matches!(p.mode.as_str(), "continuous" | "scheduled" | "on_demand")
    {
        return Err(invalid("Invalid process type or mode"));
    }
    if p.kind == "http" {
        p.mode = "continuous".into();
    } else {
        p.container_port = None;
    }
    if !(1..=32).contains(&p.desired_replicas)
        || p.container_port.is_some_and(|v| !(1..=65535).contains(&v))
        || p.timeout_seconds <= 0
        || !p.health_path.starts_with('/')
    {
        return Err(invalid("Invalid process limits or health path"));
    }
    if p.mode == "scheduled" && p.schedule.as_deref().unwrap_or_default().trim().is_empty() {
        return Err(invalid("Schedule required"));
    }
    if p.mode == "scheduled" {
        crate::services::workers::schedule(p.schedule.as_deref().unwrap_or_default(), &p.timezone)
            .map_err(|e| invalid(&e.to_string()))?;
    }
    Ok(())
}
async fn create(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(mut input): Json<Input>,
) -> Result<Json<Process>, Error> {
    let compose: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM applications WHERE id=? AND build_strategy='docker_compose')",
    )
    .bind(&id)
    .fetch_one(&state.db)
    .await
    .map_err(internal)?;
    if compose {
        return Err(invalid("Compose stacks define their own services"));
    }
    let mut p = Process {
        id: uuid::Uuid::new_v4().to_string(),
        application_id: id,
        name: String::new(),
        kind: "http".into(),
        mode: "continuous".into(),
        command: None,
        container_port: None,
        desired_replicas: 1,
        enabled: true,
        health_path: "/".into(),
        cpu_limit: None,
        memory_limit: None,
        schedule: None,
        timezone: "UTC".into(),
        timeout_seconds: 1800,
        restart_policy: "unless-stopped".into(),
        stop_grace_seconds: 10,
        max_retries: 0,
        retry_delay_seconds: 60,
        active_release_id: None,
    };
    let env_vars = input.env_vars.take().unwrap_or_default();
    let published_port = input.published_port.take();
    let hostnames = input.hostnames.take().unwrap_or_default();
    apply(&mut p, input)?;
    if p.kind != "http" && (published_port.is_some() || !hostnames.is_empty()) {
        return Err(invalid("Workers have no published port"));
    }
    let mut encrypted_env = Vec::with_capacity(env_vars.len());
    for (key, value) in env_vars {
        crate::middleware::validation::env_key(&key)?;
        let encrypted = apprun_core::crypto::encrypt(&value, &state.config.get_secret_key())
            .map_err(internal)?;
        encrypted_env.push((key, encrypted));
    }
    // Save process overrides and reserve an explicit port before the reconciler starts replicas.
    let guard = state.gateway.operations.lock().await;
    ProcessRepository::new(state.db.clone())
        .save(&p)
        .await
        .map_err(internal)?;
    let setup: Result<(), Error> = async {
        let mut transaction = state.db.begin().await.map_err(internal)?;
        for (key, value) in encrypted_env {
            sqlx::query("INSERT INTO process_environment VALUES(?,?,?)")
                .bind(&p.id)
                .bind(key)
                .bind(value)
                .execute(&mut *transaction)
                .await
                .map_err(internal)?;
        }
        transaction.commit().await.map_err(internal)?;
        if !hostnames.is_empty() {
            super::domains::register_hostnames(&state, &p.application_id, &p.id, &hostnames).await?;
        }
        if published_port.is_some() || !hostnames.is_empty() {
            state.gateway.reserve(&p.id, published_port).await
                .map_err(|error| (StatusCode::CONFLICT, error.to_string()))?;
        }
        Ok(())
    }.await;
    if let Err(error) = setup {
        sqlx::query("DELETE FROM processes WHERE id=?")
            .bind(&p.id)
            .execute(&state.db)
            .await
            .map_err(internal)?;
        return Err(error);
    }
    let latest:Option<String>=sqlx::query_scalar("SELECT id FROM deployments WHERE application_id=? AND status='running' ORDER BY started_at DESC LIMIT 1").bind(&p.application_id).fetch_optional(&state.db).await.map_err(internal)?;
    if let Some(release) = latest {
        sqlx::query("UPDATE processes SET active_release_id=? WHERE id=?")
            .bind(&release)
            .bind(&p.id)
            .execute(&state.db)
            .await
            .map_err(internal)?;
        p.active_release_id = Some(release);
    }
    let result = save_and_reconcile(state.clone(), p).await;
    drop(guard);
    result
}
async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(input): Json<Input>,
) -> Result<Json<Process>, Error> {
    let _guard = state.gateway.operations.lock().await;
    let mut p = find(&state, &id).await?;
    if input.kind.as_ref().is_some_and(|kind| kind != &p.kind) {
        return Err(invalid("Create a new process to use a different type"));
    }
    apply(&mut p, input)?;
    ProcessRepository::new(state.db.clone())
        .save(&p)
        .await
        .map_err(internal)?;
    Ok(Json(p))
}

#[derive(Deserialize)]
struct Scale {
    replicas: i64,
}
async fn scale(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<Scale>,
) -> Result<Json<Process>, Error> {
    let _guard = state.gateway.operations.lock().await;
    let mut p = find(&state, &id).await?;
    if !(1..=32).contains(&req.replicas) || p.mode != "continuous" {
        return Err(invalid("Continuous processes support 1 to 32 replicas"));
    }
    p.desired_replicas = req.replicas;
    save_and_reconcile(state.clone(), p).await
}
async fn start(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Process>, Error> {
    let _guard = state.gateway.operations.lock().await;
    let mut p = find(&state, &id).await?;
    p.enabled = true;
    save_and_reconcile(state.clone(), p).await
}
async fn stop(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<Process>, Error> {
    let _guard = state.gateway.operations.lock().await;
    let mut p = find(&state, &id).await?;
    p.enabled = false;
    save_and_reconcile(state.clone(), p).await
}
async fn save_and_reconcile(state: SharedState, p: Process) -> Result<Json<Process>, Error> {
    ProcessRepository::new(state.db.clone())
        .save(&p)
        .await
        .map_err(internal)?;
    let id = p.id.clone();
    tokio::spawn(async move {
        if let Err(e) = crate::services::process_runtime::reconcile(&state, &id).await {
            tracing::warn!("Process lifecycle: {}", e);
        }
    });
    Ok(Json(p))
}

#[derive(Deserialize)]
struct Env {
    key: String,
    value: String,
}
#[derive(Deserialize)]
struct EnvQuery {
    #[serde(default)]
    include_values: bool,
}
async fn env_keys(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Query(query): Query<EnvQuery>,
) -> Result<Json<Value>, Error> {
    if !query.include_values {
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT key FROM process_environment WHERE process_id=? ORDER BY key")
                .bind(id)
                .fetch_all(&state.db)
                .await
                .map_err(internal)?;
        return Ok(Json(json!({"keys": keys})));
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value_encrypted FROM process_environment WHERE process_id=? ORDER BY key",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;
    let mut keys = Vec::with_capacity(rows.len());
    let mut values = Vec::with_capacity(rows.len());
    let secret = state.config.get_secret_key();
    for (key, encrypted) in rows {
        let value = apprun_core::crypto::decrypt(&encrypted, &secret).map_err(internal)?;
        keys.push(key.clone());
        values.push(json!({"key": key, "value": value}));
    }
    Ok(Json(json!({"keys": keys, "env_vars": values})))
}
async fn set_env(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(env): Json<Env>,
) -> Result<StatusCode, Error> {
    crate::middleware::validation::env_key(&env.key)?;
    let value = apprun_core::crypto::encrypt(&env.value, &state.config.get_secret_key())
        .map_err(internal)?;
    sqlx::query("INSERT INTO process_environment VALUES(?,?,?) ON CONFLICT(process_id,key) DO UPDATE SET value_encrypted=excluded.value_encrypted").bind(id).bind(env.key).bind(value).execute(&state.db).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn delete_env(
    State(state): State<SharedState>,
    Path((id, key)): Path<(String, String)>,
) -> Result<StatusCode, Error> {
    sqlx::query("DELETE FROM process_environment WHERE process_id=? AND key=?")
        .bind(id)
        .bind(key)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Offboard a process from the application. Disable ingress and scheduling
/// first, cancel executions, then remove owned containers and reservations.
async fn delete_process(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    let _guard = state.gateway.operations.lock().await;
    let p = find(&state, &id).await?;
    let mut transaction = state.db.begin().await.map_err(internal)?;
    sqlx::query("UPDATE processes SET enabled=0 WHERE id=?")
        .bind(&id)
        .execute(&mut *transaction)
        .await
        .map_err(internal)?;
    sqlx::query("UPDATE worker_executions SET status='cancelling' WHERE process_id=? AND status IN ('queued','running')")
        .bind(&id)
        .execute(&mut *transaction)
        .await
        .map_err(internal)?;
    transaction.commit().await.map_err(internal)?;

    if p.kind == "worker" {
        let wait_for_cancellation = async {
            loop {
                let active: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM worker_executions WHERE process_id=? AND status IN ('queued','running','cancelling'))",
                )
                .bind(&id)
                .fetch_one(&state.db)
                .await
                .map_err(internal)?;
                if !active {
                    return Ok::<(), Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(p.stop_grace_seconds as u64 + 30),
            wait_for_cancellation,
        )
        .await
        .map_err(|_| (StatusCode::CONFLICT, "Worker cancellation is in progress. Retry offboarding once it finishes.".into()))??;
    }

    // A process with no replicas can be deleted even when Docker is unavailable.
    // When replicas exist they must be removed before deleting their database records.
    crate::services::process_runtime::offboard_replicas(&state, &p)
        .await
        .map_err(internal)?;
    state.gateway.release(&id).await.map_err(internal)?;

    let mut transaction = state.db.begin().await.map_err(internal)?;
    if p.id == p.application_id {
        sqlx::query("DELETE FROM domains WHERE application_id=? AND process_id IS NULL")
            .bind(&p.application_id)
            .execute(&mut *transaction)
            .await
            .map_err(internal)?;
    }
    sqlx::query("DELETE FROM processes WHERE id=?")
        .bind(&id)
        .execute(&mut *transaction)
        .await
        .map_err(internal)?;
    // Keep the application and its other processes available.
    sqlx::query("UPDATE applications SET status='stopped',updated_at=? WHERE id=? AND NOT EXISTS(SELECT 1 FROM processes WHERE application_id=? AND enabled=1)")
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&p.application_id)
        .bind(&p.application_id)
        .execute(&mut *transaction)
        .await
        .map_err(internal)?;
    transaction.commit().await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
