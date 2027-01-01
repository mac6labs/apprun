use crate::{app_state::SharedState, services::setup};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::Value;

type Error = (StatusCode, String);

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/setup", get(status).post(finish))
        .route("/setup/accept-key", post(accept_key))
}

fn internal(error: anyhow::Error) -> Error {
    tracing::error!("Setup: {}", error);
    (StatusCode::INTERNAL_SERVER_ERROR, "Setup could not be checked".into())
}

fn opened_at(headers: &HeaderMap) -> &str {
    headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

async fn status(State(state): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, Error> {
    setup::status(&state, opened_at(&headers)).await.map(Json).map_err(internal)
}

#[derive(Deserialize)]
struct Finish {
    #[serde(default)]
    proxy: String,
}

async fn finish(State(state): State<SharedState>, headers: HeaderMap, Json(req): Json<Finish>) -> Result<StatusCode, Error> {
    setup::finish(&state, opened_at(&headers), &req.proxy)
        .await
        .map_err(internal)?
        .map_err(|message| (StatusCode::CONFLICT, message))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn accept_key(State(state): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, Error> {
    setup::accept_key(&state).await.map_err(internal)?;
    status(State(state), headers).await
}
