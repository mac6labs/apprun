use super::processes::{internal, Error};
use crate::app_state::SharedState;
use crate::services::{
    github::{self, App},
    webhook::{github_repository, parse_github_push, verify_github_signature},
};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/github", get(status).delete(disconnect))
        .route("/github/setup", post(begin))
        .route("/github/app", post(finish))
        .route("/github/repositories", get(repositories))
        .route("/github/branches", get(branches))
        .route("/applications/:id/github", get(application))
        .route("/webhooks/github-app", post(webhook))
}

fn bad_gateway(e: anyhow::Error) -> Error {
    (StatusCode::BAD_GATEWAY, e.to_string())
}
async fn load(state: &SharedState) -> Result<Option<App>, Error> {
    github::load(&state.db, &state.config.get_secret_key()).await.map_err(internal)
}
async fn connected(state: &SharedState) -> Result<App, Error> {
    load(state).await?.ok_or((StatusCode::CONFLICT, "Connect GitHub in Settings first".into()))
}

async fn status(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let will_receive = github::is_public(&state.config.server.public_url);
    let (app, unreadable) = match github::load(&state.db, &state.config.get_secret_key()).await {
        Ok(app) => (app, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let Some(app) = app else {
        return Ok(Json(json!({"connected": false, "web_url": github::web_url(), "webhook": will_receive, "error": unreadable})));
    };
    let (installations, error) = match github::installations(&app).await {
        Ok(list) => (list, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    Ok(Json(json!({
        "connected": true,
        "web_url": github::web_url(),
        "name": app.name,
        "owner": app.owner,
        "webhook": app.webhook,
        "install_url": app.install_url(),
        "installations": installations,
        "error": error,
    })))
}

#[derive(Deserialize)]
struct Begin {
    origin: String,
    #[serde(default)]
    organization: String,
}
async fn begin(State(state): State<SharedState>, Json(req): Json<Begin>) -> Result<Json<Value>, Error> {
    github::begin(&state, &req.origin, &req.organization)
        .await
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

#[derive(Deserialize)]
struct Finish {
    code: String,
    state: String,
}
async fn finish(State(state): State<SharedState>, Json(req): Json<Finish>) -> Result<Json<Value>, Error> {
    let app = github::finish(&state, &req.code, &req.state)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({"name": app.name, "install_url": app.install_url()})))
}

async fn disconnect(State(state): State<SharedState>) -> Result<StatusCode, Error> {
    github::disconnect(&state.db).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn repositories(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let app = connected(&state).await?;
    let list = github::repositories(&app).await.map_err(bad_gateway)?;
    Ok(Json(json!({"repositories": list, "install_url": app.install_url()})))
}

#[derive(Deserialize)]
struct BranchQuery {
    repository: String,
}
async fn branches(State(state): State<SharedState>, Query(q): Query<BranchQuery>) -> Result<Json<Value>, Error> {
    let app = connected(&state).await?;
    let list = github::branches(&app, &q.repository).await.map_err(bad_gateway)?;
    Ok(Json(json!({"branches": list})))
}

#[derive(Serialize, sqlx::FromRow)]
struct Push {
    source: String,
    branch: Option<String>,
    commit_sha: Option<String>,
    commit_message: Option<String>,
    author: Option<String>,
    status: String,
    deployment_id: Option<String>,
    received_at: i64,
}

/// How a service is connected to GitHub, and its last push.
async fn application(State(state): State<SharedState>, Path(id): Path<String>) -> Result<Json<Value>, Error> {
    let row: Option<(Option<String>, String, bool)> =
        sqlx::query_as("SELECT git_url,git_branch,auto_deploy FROM applications WHERE id=?")
            .bind(&id).fetch_optional(&state.db).await.map_err(internal)?;
    let (url, branch, auto_deploy) = row.ok_or((StatusCode::NOT_FOUND, "Application not found".into()))?;
    let Some(repository) = url.as_deref().and_then(github_repository) else {
        return Ok(Json(json!({"repository": null})));
    };
    let mut error = None;
    let mut connection = "none";
    let app = load(&state).await.unwrap_or_else(|(_, e)| {
        error = Some(e);
        None
    });
    if let Some(app) = &app {
        match app.installation(&repository).await {
            Ok(Some(_)) => connection = if app.webhook { "app" } else { "check" },
            Ok(None) => {}
            Err(e) => error = Some(e.to_string()),
        }
    }
    if connection == "none" {
        let webhook: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM webhooks WHERE application_id=? AND provider='github' AND enabled=1)")
            .bind(&id).fetch_one(&state.db).await.map_err(internal)?;
        if webhook {
            connection = "webhook";
        }
    }
    let last: Option<Push> = sqlx::query_as("SELECT * FROM (
            SELECT source,branch,commit_sha,commit_message,author,status,deployment_id,received_at FROM github_pushes WHERE application_id=?1
            UNION ALL SELECT 'webhook',branch,commit_sha,commit_message,author,status,deployment_id,CAST(strftime('%s',delivered_at) AS INTEGER) FROM webhook_deliveries WHERE application_id=?1 AND provider='github'
        ) ORDER BY received_at DESC LIMIT 1")
        .bind(&id).fetch_optional(&state.db).await.map_err(internal)?;
    Ok(Json(json!({
        "repository": repository,
        "url": format!("{}/{repository}", github::web_url()),
        "branch": branch,
        "auto_deploy": auto_deploy,
        "connection": connection,
        "app_connected": app.is_some(),
        "install_url": app.map(|a| a.install_url()),
        "last_push": last,
        "error": error,
    })))
}

/// One webhook for every repository the GitHub App can read.
async fn webhook(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Result<StatusCode, Error> {
    let app = load(&state).await?.ok_or((StatusCode::NOT_FOUND, "GitHub is not connected".into()))?;
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default();
    verify_github_signature(&app.webhook_secret, &body, header("x-hub-signature-256"))
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid signature".into()))?;
    match header("x-github-event") {
        "push" => {}
        "installation" | "installation_repositories" => {
            github::forget();
            return Ok(StatusCode::OK);
        }
        _ => return Ok(StatusCode::OK),
    }
    let raw: Value = serde_json::from_slice(&body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let branch_push = raw["ref"].as_str().is_some_and(|v| v.starts_with("refs/heads/"));
    if raw["deleted"] == true || !branch_push || raw["head_commit"].is_null() {
        return Ok(StatusCode::OK);
    }
    let push = parse_github_push(&body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let Some(repository) = github_repository(&push.repository_url) else {
        return Ok(StatusCode::OK);
    };
    for (id, watched, branch) in github::watching(&state.db).await.map_err(internal)? {
        if watched == repository && branch == push.branch {
            github::queue(&state.db, &id, "app", &push).await.map_err(internal)?;
        }
    }
    Ok(StatusCode::OK)
}
