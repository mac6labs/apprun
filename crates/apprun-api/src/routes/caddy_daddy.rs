use super::processes::{internal, Error};
use crate::app_state::SharedState;
use crate::services::{
    caddy_daddy::{self, Client, Connection},
    managed_proxy,
};
use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route(
            "/proxy/caddy-daddy",
            get(status).put(connect).delete(disconnect),
        )
        .route("/proxy/caddy-daddy/sync", axum::routing::post(sync))
        .route("/proxy/managed-caddy", get(managed_status))
        .route("/proxy/managed-caddy/sync", axum::routing::post(managed_sync))
}

#[derive(Serialize, sqlx::FromRow)]
struct RouteStatus {
    domain: String,
    status: String,
    message: Option<String>,
    health: Option<String>,
    certificate: Option<String>,
    dns: Option<String>,
    dns_message: Option<String>,
}

async fn status(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let addresses = caddy_daddy::addresses(&state).await.map_err(internal)?;
    let routes: Vec<RouteStatus> = if addresses.is_some() {
        sqlx::query_as("SELECT domain,status,message,health,certificate,dns,dns_message FROM caddy_daddy_routes ORDER BY domain")
            .fetch_all(&state.db)
            .await
            .map_err(internal)?
    } else {
        Vec::new()
    };
    let (url, upstream) = addresses.unzip();
    // The key itself is never returned.
    Ok(Json(json!({
        "connected": url.is_some(),
        "url": url,
        "upstream": upstream,
        "dns": caddy_daddy::dns_enabled(&state).await.map_err(internal)?,
        "ingress_port": state.config.gateway.ingress_port,
        "last_sync": state.caddy_daddy.last(),
        "routes": routes,
    })))
}

#[derive(Deserialize)]
struct ConnectRequest {
    url: String,
    /// Leave empty to keep the saved key.
    #[serde(default)]
    key: String,
    upstream: String,
    #[serde(default)]
    dns: bool,
}

async fn connect(
    State(state): State<SharedState>,
    Json(req): Json<ConnectRequest>,
) -> Result<Json<Value>, Error> {
    let bad = |message: String| (StatusCode::BAD_REQUEST, message);
    if state.config.gateway.proxy_mode == "managed_caddy" {
        return Err((
            StatusCode::CONFLICT,
            "AppRun already manages a Caddy server. Set APPRUN_PROXY_MODE=external first.".into(),
        ));
    }
    if state.config.gateway.ingress_port == 0 {
        return Err((
            StatusCode::CONFLICT,
            "The shared app port is off. Set APPRUN_INGRESS_PORT first.".into(),
        ));
    }
    let url = caddy_daddy::normalize_url(&req.url).map_err(|e| bad(e.to_string()))?;
    let upstream = caddy_daddy::normalize_upstream(&req.upstream).map_err(|e| bad(e.to_string()))?;
    let mut key = req.key.trim().to_string();
    if key.is_empty() {
        let saved = caddy_daddy::connection(&state)
            .await
            .map_err(|e| bad(e.to_string()))?;
        key = match saved {
            Some(saved) if saved.url == url => saved.key,
            Some(_) => return Err(bad("Enter the API key for the new address".into())),
            None => return Err(bad("Enter an API key from caddy.daddy".into())),
        };
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err(bad("That doesn't look like an API key".into()));
    }
    let connection = Connection { url, key, upstream, dns: req.dns };
    Client::new(connection.clone())
        .map_err(internal)?
        .test()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Not saved. {e}")))?;
    caddy_daddy::save(&state, &connection)
        .await
        .map_err(internal)?;
    state.caddy_daddy.wake();
    status(State(state)).await
}

async fn disconnect(State(state): State<SharedState>) -> Result<StatusCode, Error> {
    caddy_daddy::disconnect(&state).await.map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn sync(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    caddy_daddy::sync(&state)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    status(State(state)).await
}

/// State of the Caddy server AppRun manages itself (APPRUN_PROXY_MODE=managed_caddy).
async fn managed_status(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({
        "active": managed_proxy::active(&state),
        "url": state.config.caddy.admin_url,
        "last_sync": state.managed_proxy.last(),
        "domains": state.managed_proxy.domains(),
    }))
}
async fn managed_sync(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    if !managed_proxy::active(&state) {
        return Err((StatusCode::CONFLICT, "AppRun doesn't manage a Caddy server here".into()));
    }
    managed_proxy::sync(&state)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(managed_status(State(state)).await)
}
