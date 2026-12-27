use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use apprun_core::models::{WebhookProvider, WebhookDeliveryStatus};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

use crate::app_state::SharedState;
use crate::auth::extract_user_id;
use crate::services::webhook::{
    parse_github_push, parse_gitlab_push, verify_github_signature, verify_gitlab_signature,
};
use crate::services::DeploymentService;
use apprun_core::crypto;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route(
            "/applications/:app_id/webhooks",
            get(get_webhook).post(create_webhook).delete(delete_webhook),
        )
        .route(
            "/applications/:app_id/webhooks/deliveries",
            get(list_deliveries),
        )
        .route("/webhooks/github", post(handle_github_webhook))
        .route("/webhooks/gitlab", post(handle_gitlab_webhook))
}

#[derive(Debug, Deserialize)]
struct CreateWebhookRequest {
    provider: WebhookProvider,
}

#[derive(Debug, Deserialize)]
struct WebhookQuery {
    app_id: String,
}

#[derive(Debug, Serialize)]
struct WebhookResponse {
    id: String,
    application_id: String,
    provider: WebhookProvider,
    webhook_url: String,
    secret: String,
    enabled: bool,
}

#[derive(Debug, Serialize)]
struct DeliveryResponse {
    id: String,
    provider: WebhookProvider,
    event_type: String,
    branch: Option<String>,
    commit_sha: Option<String>,
    commit_message: Option<String>,
    author: Option<String>,
    status: WebhookDeliveryStatus,
    deployment_id: Option<String>,
    delivered_at: String,
}

/// Create or update webhook for an application
async fn create_webhook(
    headers: HeaderMap,
    State(state): State<SharedState>,
    Path(app_id): Path<String>,
    Json(req): Json<CreateWebhookRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());
    let app_repo = apprun_db::repositories::ApplicationRepository::new(state.db.clone());

    // Verify application exists
    app_repo
        .find_by_id(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Application not found".to_string()))?;

    // Generate webhook secret
    let secret = Uuid::new_v4().to_string();

    // Check if webhook already exists
    let existing = webhook_repo
        .find_by_application(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let webhook = if let Some(_existing) = existing {
        // Update existing webhook
        sqlx::query("UPDATE webhooks SET secret=?,provider=?,enabled=1,updated_at=? WHERE application_id=?")
            .bind(&secret).bind(req.provider.as_str()).bind(chrono::Utc::now().to_rfc3339()).bind(&app_id)
            .execute(&state.db).await.map_err(super::processes::internal)?;

        webhook_repo
            .find_by_application(&app_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch webhook".to_string()))?
    } else {
        // Create new webhook
        webhook_repo
            .create(&app_id, req.provider.clone(), &secret)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };

    // Construct webhook URL based on provider
    let webhook_url = match req.provider {
        WebhookProvider::GitHub => format!("{}/api/v1/webhooks/github?app_id={}",
            state.config.server.public_url.trim_end_matches('/'), app_id),
        WebhookProvider::GitLab => format!("{}/api/v1/webhooks/gitlab?app_id={}",
            state.config.server.public_url.trim_end_matches('/'), app_id),
    };

    Ok(Json(WebhookResponse {
        id: webhook.id,
        application_id: webhook.application_id,
        provider: webhook.provider,
        webhook_url,
        secret: webhook.secret,
        enabled: webhook.enabled,
    }))
}

/// Get webhook details for an application
async fn get_webhook(
    headers: HeaderMap,
    State(state): State<SharedState>,
    Path(app_id): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());

    let webhook = webhook_repo
        .find_by_application(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Webhook not found".to_string()))?;

    let webhook_url = match webhook.provider {
        WebhookProvider::GitHub => format!("{}/api/v1/webhooks/github?app_id={}",
            state.config.server.public_url.trim_end_matches('/'), app_id),
        WebhookProvider::GitLab => format!("{}/api/v1/webhooks/gitlab?app_id={}",
            state.config.server.public_url.trim_end_matches('/'), app_id),
    };

    Ok(Json(WebhookResponse {
        id: webhook.id,
        application_id: webhook.application_id,
        provider: webhook.provider,
        webhook_url,
        secret: webhook.secret,
        enabled: webhook.enabled,
    }))
}

/// Delete webhook for an application
async fn delete_webhook(
    headers: HeaderMap,
    State(state): State<SharedState>,
    Path(app_id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());

    webhook_repo
        .delete(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

/// List webhook deliveries for an application
async fn list_deliveries(
    headers: HeaderMap,
    State(state): State<SharedState>,
    Path(app_id): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());

    let deliveries = webhook_repo
        .list_deliveries(&app_id, 50)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let response: Vec<DeliveryResponse> = deliveries
        .into_iter()
        .map(|d| DeliveryResponse {
            id: d.id,
            provider: d.provider,
            event_type: d.event_type,
            branch: d.branch,
            commit_sha: d.commit_sha,
            commit_message: d.commit_message,
            author: d.author,
            status: d.status,
            deployment_id: d.deployment_id,
            delivered_at: d.delivered_at.to_rfc3339(),
        })
        .collect();

    Ok(Json(response))
}

/// Handle GitHub webhook
async fn handle_github_webhook(
    State(state): State<SharedState>,
    Query(query): Query<WebhookQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    let app_id = &query.app_id;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());
    let app_repo = apprun_db::repositories::ApplicationRepository::new(state.db.clone());

    // Get webhook configuration
    let webhook = webhook_repo
        .find_by_application(app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Webhook not configured".to_string()))?;

    if !webhook.enabled {
        return Err((StatusCode::FORBIDDEN, "Webhook is disabled".to_string()));
    }

    // Verify signature
    let signature = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "Missing signature header".to_string()))?;

    verify_github_signature(&webhook.secret, &body, signature)
        .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;

    if webhook.provider != WebhookProvider::GitHub {
        return Err((StatusCode::FORBIDDEN, "GitHub webhook not configured".into()));
    }
    let event = headers.get("x-github-event").and_then(|value| value.to_str().ok());
    if event != Some("push") { return Ok(StatusCode::OK); }
    let raw: serde_json::Value = serde_json::from_slice(&body).map_err(super::processes::internal)?;
    if raw.get("deleted").and_then(|value| value.as_bool()) == Some(true)
        || !raw.get("ref").and_then(|value| value.as_str()).is_some_and(|value| value.starts_with("refs/heads/")) {
        return Ok(StatusCode::OK);
    }
    let payload = parse_github_push(&body).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let application = app_repo.find_by_id(app_id).await.map_err(super::processes::internal)?
        .ok_or((StatusCode::NOT_FOUND, "Application not found".into()))?;
    let configured_repo = application.git_url.as_deref().and_then(crate::services::webhook::github_repository);
    let incoming_repo = crate::services::webhook::github_repository(&payload.repository_url);
    let duplicate: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM webhook_deliveries WHERE webhook_id=? AND branch=? AND commit_sha=? AND status='success')")
        .bind(&webhook.id).bind(&payload.branch).bind(&payload.commit_sha).fetch_one(&state.db).await.map_err(super::processes::internal)?;
    // The GitHub App may already have announced this push.
    let duplicate = duplicate || sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM github_pushes WHERE application_id=? AND commit_sha=? AND status<>'skipped' AND received_at>unixepoch()-3600)")
        .bind(app_id).bind(&payload.commit_sha).fetch_one(&state.db).await.map_err(super::processes::internal)?;
    let should_deploy = application.auto_deploy && application.git_branch == payload.branch
        && configured_repo.is_some() && configured_repo == incoming_repo && !duplicate;
    let (status, deployment_id): (_, Option<String>) = if should_deploy {
        sqlx::query("INSERT INTO auto_deploy_pending(application_id,webhook_id,branch,repository_url,commit_sha) VALUES(?,?,?,?,?)
            ON CONFLICT(application_id) DO UPDATE SET webhook_id=excluded.webhook_id,branch=excluded.branch,repository_url=excluded.repository_url,commit_sha=excluded.commit_sha,updated_at=unixepoch()")
            .bind(app_id).bind(&webhook.id).bind(&payload.branch).bind(&payload.repository_url).bind(&payload.commit_sha)
            .execute(&state.db).await.map_err(super::processes::internal)?;
        (WebhookDeliveryStatus::Success, None)
    } else { (WebhookDeliveryStatus::Skipped, None) };

    // Record delivery
    webhook_repo
        .create_delivery(
            &webhook.id,
            app_id,
            WebhookProvider::GitHub,
            "push",
            Some(&payload.branch),
            Some(&payload.commit_sha),
            Some(&payload.commit_message),
            Some(&payload.author),
            status,
            Some(200),
            None,
            deployment_id.as_deref(),
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::OK)
}

/// Handle GitLab webhook
async fn handle_gitlab_webhook(
    State(state): State<SharedState>,
    Query(query): Query<WebhookQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<StatusCode, (StatusCode, String)> {
    let app_id = &query.app_id;

    let webhook_repo = apprun_db::repositories::WebhookRepository::new(state.db.clone());
    let app_repo = apprun_db::repositories::ApplicationRepository::new(state.db.clone());

    // Get webhook configuration
    let webhook = webhook_repo
        .find_by_application(app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Webhook not configured".to_string()))?;

    if !webhook.enabled {
        return Err((StatusCode::FORBIDDEN, "Webhook is disabled".to_string()));
    }

    // Verify token
    let token = headers
        .get("x-gitlab-token")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "Missing GitLab token header".to_string()))?;

    verify_gitlab_signature(&webhook.secret, token)
        .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;

    // Parse payload
    let payload = parse_gitlab_push(&body)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    // Get application to check auto-deploy branch
    let application = app_repo
        .find_by_id(app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Application not found".to_string()))?;

    // Check if this is the branch we should auto-deploy
    let should_deploy = application.auto_deploy && application.git_branch == payload.branch;

    let (status, deployment_id) = if should_deploy {
        // Ensure Docker client is available
        let docker = match &state.docker {
            Some(docker) => docker.clone(),
            None => {
                tracing::error!("Docker client not available for auto-deploy");
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "Docker not available".to_string()));
            }
        };

        // Get deploy key if exists
        let deploy_key_repo = apprun_db::repositories::DeployKeyRepository::new(state.db.clone());
        let private_key = if let Ok(Some(key)) = deploy_key_repo.find_by_application(&application.id).await {
            let secret_key = state.config.get_secret_key();
            crypto::decrypt(&key.private_key_encrypted, &secret_key).ok()
        } else {
            None
        };

        // Trigger deployment
        let deploy_service = DeploymentService::new(
            state.db.clone(),
        state.gateway.clone(),
            docker,
            (state.config.gateway.proxy_mode == "managed_caddy").then(|| Arc::new(state.caddy.clone())),
            state.config.server.base_domain.clone(),
            state.config.get_secret_key(),
            state.ws_broadcast.clone(),
        );

        match deploy_service.deploy(application.clone(), private_key, "push").await {
            Ok(deployment) => {
                tracing::info!("Auto-deploy triggered for app {} via GitLab webhook", app_id);
                (WebhookDeliveryStatus::Success, Some(deployment.id))
            }
            Err(e) => {
                tracing::error!("Auto-deploy failed for app {}: {}", app_id, e);
                (WebhookDeliveryStatus::Failed, None)
            }
        }
    } else {
        (WebhookDeliveryStatus::Skipped, None)
    };

    // Record delivery
    webhook_repo
        .create_delivery(
            &webhook.id,
            app_id,
            WebhookProvider::GitLab,
            "push",
            Some(&payload.branch),
            Some(&payload.commit_sha),
            Some(&payload.commit_message),
            Some(&payload.author),
            status,
            Some(200),
            None,
            deployment_id.as_deref(),
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::OK)
}


/// Drain one coalesced push per idle application. Pending pushes survive restarts.
pub fn spawn_auto_deploy(state: SharedState) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            timer.tick().await;
            if let Err(error) = drain_auto_deploy(&state).await {
                tracing::warn!("Auto-deploy queue: {error}");
            }
        }
    });
}
async fn drain_auto_deploy(state: &SharedState) -> anyhow::Result<()> {
    let Some(docker) = state.docker.clone() else { return Ok(()) };
    let pending: Vec<(String,Option<String>,String,String,String)> = sqlx::query_as(
        "SELECT application_id,webhook_id,branch,repository_url,commit_sha FROM auto_deploy_pending q
         WHERE NOT EXISTS(SELECT 1 FROM deployments d WHERE d.application_id=q.application_id AND d.status IN ('queued','cloning','building','deploying'))"
    ).fetch_all(&state.db).await?;
    for (application_id, webhook_id, branch, repository_url, commit) in pending {
        let app = apprun_db::repositories::ApplicationRepository::new(state.db.clone()).find_by_id(&application_id).await?;
        let webhook = apprun_db::repositories::WebhookRepository::new(state.db.clone()).find_by_application(&application_id).await?;
        let mut deployment_id = None;
        let mut failed = false;
        if let Some(app) = app {
            let repo = app.git_url.as_deref().and_then(crate::services::webhook::github_repository);
            if app.auto_deploy && app.git_branch == branch && repo.is_some()
                && repo == crate::services::webhook::github_repository(&repository_url)
                && webhook_id.as_ref().is_none_or(|id| webhook.is_some_and(|w| w.id == *id && w.enabled && w.provider == WebhookProvider::GitHub)) {
                let key = apprun_db::repositories::DeployKeyRepository::new(state.db.clone()).find_by_application(&application_id).await?
                    .map(|key| crypto::decrypt(&key.private_key_encrypted, &state.config.get_secret_key())).transpose()?;
                let service = DeploymentService::new(state.db.clone(), state.gateway.clone(), docker.clone(),
                    (state.config.gateway.proxy_mode == "managed_caddy").then(|| Arc::new(state.caddy.clone())),
                    state.config.server.base_domain.clone(), state.config.get_secret_key(), state.ws_broadcast.clone());
                match service.deploy(app, key, "push").await {
                    Ok(deployment) => deployment_id = Some(deployment.id),
                    Err(error) if error.to_string().contains("already in progress") => continue,
                    Err(error) => { tracing::warn!("Auto-deploy failed for {application_id}: {error}"); failed = true; }
                }
            }
        }
        if webhook_id.is_none() {
            sqlx::query("UPDATE github_pushes SET deployment_id=?,status=? WHERE application_id=? AND commit_sha=? AND status='queued'")
                .bind(&deployment_id).bind(if failed { "failed" } else if deployment_id.is_some() { "success" } else { "skipped" })
                .bind(&application_id).bind(&commit).execute(&state.db).await?;
        }
        sqlx::query("UPDATE webhook_deliveries SET deployment_id=?,status=? WHERE webhook_id=? AND commit_sha=? AND status='success' AND deployment_id IS NULL")
            .bind(&deployment_id).bind(if failed { "failed" } else if deployment_id.is_some() { "success" } else { "skipped" })
            .bind(&webhook_id).bind(&commit).execute(&state.db).await?;
        sqlx::query("DELETE FROM auto_deploy_pending WHERE application_id=? AND webhook_id IS ? AND commit_sha=?")
            .bind(&application_id).bind(&webhook_id).bind(&commit).execute(&state.db).await?;
    }
    Ok(())
}
