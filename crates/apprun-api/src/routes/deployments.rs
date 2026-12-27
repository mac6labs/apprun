use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::app_state::SharedState;
use crate::auth::extract_user_id;
use crate::services::DeploymentService;
use apprun_core::crypto;
use apprun_core::models::Deployment;
use apprun_db::repositories::{ApplicationRepository, DeployKeyRepository, DeploymentRepository};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/", get(list_deployments))
        .route("/:id", get(get_deployment))
        .route("/:id/cancel", post(cancel_deployment))
        .route("/:id/rollback", post(rollback))
}

/// Add deployment routes to application router
pub fn app_deploy_router() -> Router<SharedState> {
    Router::new().route("/applications/:id/deploy", post(trigger_deployment))
}

// ===== Request/Response Types =====

#[derive(Debug, Deserialize)]
struct ListDeploymentsQuery {
    application_id: Option<String>,
    /// Leave out build logs, for pages that refresh the whole list.
    #[serde(default)]
    summary: bool,
}

#[derive(Debug, Serialize)]
struct DeploymentResponse {
    deployment: Deployment,
}

#[derive(Debug, Serialize)]
struct ListDeploymentsResponse {
    deployments: Vec<Deployment>,
}

// ===== Handlers =====

async fn trigger_deployment(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
) -> Result<(StatusCode, Json<DeploymentResponse>), (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    // Get application
    let app_repo = ApplicationRepository::new(state.db.clone());
    let application = app_repo
        .find_by_id(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Application not found".to_string()))?;

    // Get deploy key (private key) if application has git_url
    let private_key = if application.git_url.is_some() {
        let key_repo = DeployKeyRepository::new(state.db.clone());
        if let Some(key) = key_repo
            .find_by_application(&app_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            // Decrypt private key
            let secret_key = state.config.get_secret_key();
            let decrypted =
                crypto::decrypt(&key.private_key_encrypted, &secret_key).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Decryption failed: {}", e),
                    )
                })?;
            Some(decrypted)
        } else {
            None
        }
    } else {
        None
    };

    // Create deployment service
    let docker = state
        .docker
        .as_ref()
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Docker not available".to_string(),
            )
        })?
        .clone();

    let deployment_service = DeploymentService::new(
        state.db.clone(),
        state.gateway.clone(),
        docker,
        (state.config.gateway.proxy_mode == "managed_caddy").then(|| Arc::new(state.caddy.clone())),
        state.config.server.base_domain.clone(),
        state.config.get_secret_key(),
        state.ws_broadcast.clone(),
    );

    // Trigger deployment
    let deployment = deployment_service
        .deploy(application, private_key, "manual")
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok((StatusCode::CREATED, Json(DeploymentResponse { deployment })))
}

async fn list_deployments(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<ListDeploymentsQuery>,
) -> Result<Json<ListDeploymentsResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DeploymentRepository::new(state.db.clone());
    let mut deployments = repo
        .list(query.application_id.as_deref())
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if query.summary {
        for deployment in &mut deployments {
            deployment.build_log = None;
        }
    }

    Ok(Json(ListDeploymentsResponse { deployments }))
}

async fn get_deployment(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<DeploymentResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DeploymentRepository::new(state.db.clone());
    let deployment = repo
        .find_by_id(&id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Deployment not found".to_string()))?;

    Ok(Json(DeploymentResponse { deployment }))
}

async fn cancel_deployment(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let docker = state
        .docker
        .as_ref()
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Docker not available".to_string(),
            )
        })?
        .clone();

    let deployment_service = DeploymentService::new(
        state.db.clone(),
        state.gateway.clone(),
        docker,
        (state.config.gateway.proxy_mode == "managed_caddy").then(|| Arc::new(state.caddy.clone())),
        state.config.server.base_domain.clone(),
        state.config.get_secret_key(),
        state.ws_broadcast.clone(),
    );

    let cancelled = deployment_service
        .cancel_deployment(&id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if cancelled {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            "Deployment cannot be cancelled".to_string(),
        ))
    }
}

async fn rollback(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let repo = DeploymentRepository::new(state.db.clone());
    let d = repo
        .find_by_id(&id)
        .await
        .map_err(super::processes::internal)?
        .ok_or((StatusCode::NOT_FOUND, "Release missing".into()))?;
    if !matches!(
        d.status,
        apprun_core::models::DeploymentStatus::Running
            | apprun_core::models::DeploymentStatus::RolledBack
    ) {
        return Err((StatusCode::BAD_REQUEST, "Release is not successful".into()));
    }
    let docker = state
        .docker
        .clone()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, "Docker unavailable".into()))?;
    docker
        .inner()
        .inspect_image(&d.image_tag)
        .await
        .map_err(|_| {
            (
                StatusCode::CONFLICT,
                "Release image is no longer retained".into(),
            )
        })?;
    if d.image_tag.ends_with(":compose") {
        return Err((StatusCode::BAD_REQUEST, "Compose releases cannot be rolled back".into()));
    }
    let tag = format!("apprun-{}:{}", d.application_id, uuid::Uuid::new_v4().simple());
    let (image_repo, version) = tag.rsplit_once(':').unwrap();
    docker.inner().tag_image(&d.image_tag, Some(bollard::image::TagImageOptions {
        repo: image_repo.to_owned(), tag: version.to_owned(),
    })).await.map_err(super::processes::internal)?;
    let release = match repo.create(&d.application_id, &d.server_id, d.commit_sha.as_deref(), Some("Rollback to retained release"), &tag).await {
        Ok(release) => release,
        Err(error) => {
            let _ = docker.inner().remove_image(&tag, None, None).await;
            return Err((StatusCode::CONFLICT, error.to_string()));
        }
    };
    sqlx::query("UPDATE deployments SET trigger='rollback',branch=?,commit_message=COALESCE(?,commit_message),commit_author=?,commit_login=?,commit_avatar=? WHERE id=?")
        .bind(&d.branch).bind(&d.commit_message).bind(&d.commit_author).bind(&d.commit_login).bind(&d.commit_avatar).bind(&release.id)
        .execute(&state.db).await.map_err(super::processes::internal)?;
    tokio::spawn(async move {
        let result = async {
            repo.update_status(&release.id, apprun_core::models::DeploymentStatus::Deploying).await?;
            repo.append_log(&release.id, "Rolling back to retained release").await?;
            crate::services::process_runtime::rollout(
                &state.db, &docker, &state.gateway, &release.application_id, &release.id,
                &release.image_tag, &state.config.get_secret_key(),
            ).await
        }.await;
        if let Err(error) = result {
            crate::services::deployment::record_failure(&repo, &release.id, &error).await;
            let _ = repo.update_status(&release.id, apprun_core::models::DeploymentStatus::Failed).await;
        } else {
            let _ = repo.append_log(&release.id, "Rollback completed").await;
        }
    });
    Ok(StatusCode::ACCEPTED)
}
