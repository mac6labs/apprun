use crate::{
    app_state::SharedState,
    auth::password::{hash_password, verify_password},
};
use apprun_db::repositories::UserRepository;
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/registration-status", get(status))
        .route("/register", post(setup))
        .route("/login", post(login))
        .route("/logout", post(logout))
        .route("/password", post(change_password))
        .route("/me", get(me))
}

type Error = (StatusCode, String);
fn internal(error: impl std::fmt::Display) -> Error {
    tracing::error!("Administrator operation failed: {}", error);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Administrator operation failed".into(),
    )
}
fn denied() -> Error {
    (
        StatusCode::UNAUTHORIZED,
        "Invalid password or session".into(),
    )
}

async fn administrator(state: &SharedState) -> Result<Option<String>, Error> {
    sqlx::query_scalar("SELECT user_id FROM administrator WHERE singleton = 1")
        .fetch_optional(&state.db)
        .await
        .map_err(internal)
}

async fn status(State(state): State<SharedState>) -> Result<Json<Value>, Error> {
    let count = UserRepository::new(state.db.clone())
        .count()
        .await
        .map_err(internal)?;
    Ok(Json(
        json!({"allow_registration": count == 0, "recovery_required": count > 0 && administrator(&state).await?.is_none()}),
    ))
}

#[derive(Deserialize)]
struct Password {
    password: String,
}

async fn setup(
    State(state): State<SharedState>,
    Json(req): Json<Password>,
) -> Result<(HeaderMap, Json<Value>), Error> {
    if UserRepository::new(state.db.clone())
        .count()
        .await
        .map_err(internal)?
        != 0
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Administrator already initialized".into(),
        ));
    }
    crate::middleware::validation::password(&req.password)?;
    let hash = hash_password(&req.password).map_err(internal)?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = state.db.begin().await.map_err(internal)?;
    let result = sqlx::query("INSERT INTO users (id, email, password_hash, name, role, created_at, updated_at) SELECT ?, 'admin@apprun.local', ?, 'Administrator', 'admin', ?, ? WHERE NOT EXISTS (SELECT 1 FROM users)")
        .bind(&id).bind(hash).bind(&now).bind(&now).execute(&mut *tx).await.map_err(internal)?;
    if result.rows_affected() != 1 {
        return Err((
            StatusCode::FORBIDDEN,
            "Administrator already initialized".into(),
        ));
    }
    sqlx::query("INSERT INTO administrator (singleton, user_id) VALUES (1, ?)")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    session(&state).await
}

async fn login(
    State(state): State<SharedState>,
    Json(req): Json<Password>,
) -> Result<(HeaderMap, Json<Value>), Error> {
    state.login_limiter.check().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "Try again in a minute".into(),
        )
    })?;
    if req.password.len() > 128 {
        return Err(denied());
    }
    let id = administrator(&state).await?.ok_or_else(denied)?;
    let user = UserRepository::new(state.db.clone())
        .find_by_id(&id)
        .await
        .map_err(internal)?
        .ok_or_else(denied)?;
    if !verify_password(&req.password, &user.password_hash).map_err(internal)? {
        return Err(denied());
    }
    session(&state).await
}

pub fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| {
            v.split(';')
                .find_map(|part| part.trim().strip_prefix("apprun_session="))
        })
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        })
}
fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}
fn cookie(state: &SharedState, token: &str, age: u64) -> String {
    let secure = if state.config.server.public_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    format!("apprun_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{secure}")
}
async fn session(state: &SharedState) -> Result<(HeaderMap, Json<Value>), Error> {
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let age = state
        .config
        .auth
        .token_expiry_hours
        .saturating_mul(3600)
        .min(604800);
    let now = chrono::Utc::now().timestamp();
    sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    sqlx::query("INSERT INTO sessions (token_hash, expires_at) VALUES (?, ?)")
        .bind(token_hash(&token))
        .bind(now + age as i64)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        cookie(state, &token, age).parse().map_err(internal)?,
    );
    Ok((headers, Json(json!({"authenticated": true}))))
}

pub async fn authorize(state: &SharedState, token: &str) -> Result<String, Error> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE token_hash = ? AND expires_at > ?)",
    )
    .bind(token_hash(token))
    .bind(chrono::Utc::now().timestamp())
    .fetch_one(&state.db)
    .await
    .map_err(internal)?;
    if !valid {
        return Err(denied());
    }
    administrator(state).await?.ok_or_else(denied)
}
async fn me(State(state): State<SharedState>, headers: HeaderMap) -> Result<Json<Value>, Error> {
    authorize(&state, session_token(&headers).ok_or_else(denied)?).await?;
    Ok(Json(json!({"user": {"name": "Administrator"}})))
}
async fn logout(State(state): State<SharedState>, headers: HeaderMap) -> Result<HeaderMap, Error> {
    if let Some(token) = session_token(&headers) {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash(token))
            .execute(&state.db)
            .await
            .map_err(internal)?;
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        cookie(&state, "", 0).parse().map_err(internal)?,
    );
    Ok(headers)
}
#[derive(Deserialize)]
struct ChangePassword {
    current_password: String,
    password: String,
}
async fn change_password(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<ChangePassword>,
) -> Result<(HeaderMap, Json<Value>), Error> {
    let id = authorize(&state, session_token(&headers).ok_or_else(denied)?).await?;
    let user = UserRepository::new(state.db.clone())
        .find_by_id(&id)
        .await
        .map_err(internal)?
        .ok_or_else(denied)?;
    if !verify_password(&req.current_password, &user.password_hash).map_err(internal)? {
        return Err(denied());
    }
    crate::middleware::validation::password(&req.password)?;
    let hash = hash_password(&req.password).map_err(internal)?;
    let mut tx = state.db.begin().await.map_err(internal)?;
    let updated = sqlx::query(
        "UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ? AND password_hash = ?",
    )
    .bind(hash)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(id)
    .bind(user.password_hash)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if updated.rows_affected() != 1 {
        return Err(denied());
    }
    sqlx::query("DELETE FROM sessions")
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    session(&state).await
}
