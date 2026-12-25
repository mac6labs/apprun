use super::processes::{internal, Error};
use crate::app_state::SharedState;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/credentials", get(list).post(create))
        .route(
            "/credentials/:id",
            axum::routing::put(update).delete(delete),
        )
}
#[derive(Serialize, sqlx::FromRow)]
struct Credential {
    id: String,
    name: String,
    kind: String,
    username: Option<String>,
    server: Option<String>,
}
#[derive(Deserialize)]
struct Input {
    name: String,
    kind: String,
    username: Option<String>,
    server: Option<String>,
    secret: Option<String>,
}
fn validate(req: &Input) -> Result<(), Error> {
    if req.name.trim().is_empty()
        || !matches!(req.kind.as_str(), "git_token" | "ssh_key" | "registry")
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Credential name and valid type required".into(),
        ));
    }
    if req.kind == "registry"
        && (req.username.as_deref().unwrap_or_default().is_empty()
            || req.server.as_deref().unwrap_or_default().is_empty())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Registry server and username required".into(),
        ));
    }
    Ok(())
}
async fn list(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let rows: Vec<Credential> =
        sqlx::query_as("SELECT id,name,kind,username,server FROM credentials ORDER BY name")
            .fetch_all(&state.db)
            .await
            .map_err(internal)?;
    Ok(Json(json!({"credentials":rows})))
}
async fn create(
    State(state): State<SharedState>,
    Json(req): Json<Input>,
) -> Result<Json<Value>, Error> {
    validate(&req)?;
    let secret = req
        .secret
        .filter(|v| !v.is_empty())
        .ok_or((StatusCode::BAD_REQUEST, "Secret required".into()))?;
    let encrypted =
        apprun_core::crypto::encrypt(&secret, &state.config.get_secret_key()).map_err(internal)?;
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO credentials VALUES(?,?,?,?,?,?)")
        .bind(&id)
        .bind(req.name)
        .bind(req.kind)
        .bind(req.username)
        .bind(req.server)
        .bind(encrypted)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"id":id})))
}
async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<Input>,
) -> Result<StatusCode, Error> {
    validate(&req)?;
    let secret = req
        .secret
        .filter(|v| !v.is_empty())
        .map(|v| apprun_core::crypto::encrypt(&v, &state.config.get_secret_key()))
        .transpose()
        .map_err(internal)?;
    let result=sqlx::query("UPDATE credentials SET name=?,kind=?,username=?,server=?,secret_encrypted=COALESCE(?,secret_encrypted) WHERE id=?").bind(req.name).bind(req.kind).bind(req.username).bind(req.server).bind(secret).bind(id).execute(&state.db).await.map_err(internal)?;
    if result.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "Credential missing".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn delete(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<StatusCode, Error> {
    sqlx::query("DELETE FROM credentials WHERE id=?")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}
