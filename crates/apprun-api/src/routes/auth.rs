use crate::{
    app_state::SharedState,
    auth::password::{hash_password, verify_password},
    middleware::rate_limit,
};
use apprun_db::repositories::UserRepository;
use axum::{
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Extension, Json, Router,
};
use std::net::SocketAddr;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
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

#[derive(Deserialize)]
struct Password {
    password: String,
}

/// The configured environment password is the only administrator password.
/// Preserve the selected administrator ID and avoid rehashing or revoking sessions
/// on ordinary restarts when the password has not changed.
pub async fn initialize(
    pool: &sqlx::SqlitePool,
    password: &str,
    restored: bool,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let selected: Option<(String, String)> = sqlx::query_as("SELECT u.id, u.password_hash FROM administrator a JOIN users u ON u.id = a.user_id WHERE a.singleton=1")
        .fetch_optional(&mut *tx).await?;
    match selected {
        Some((id, hash)) => {
            if !verify_password(password, &hash).unwrap_or(false) {
                let hash = hash_password(password)?;
                sqlx::query("UPDATE users SET password_hash=?,updated_at=? WHERE id=?")
                    .bind(hash)
                    .bind(chrono::Utc::now().to_rfc3339())
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("DELETE FROM sessions")
                    .execute(&mut *tx)
                    .await?;
            }
        }
        None => {
            let hash = hash_password(password)?;
            let id = uuid::Uuid::new_v4().to_string();
            let now = chrono::Utc::now().to_rfc3339();
            sqlx::query("INSERT INTO users (id,email,password_hash,name,role,created_at,updated_at) VALUES(?,'admin@apprun.local',?,'Administrator','admin',?,?) ON CONFLICT(email) DO UPDATE SET password_hash=excluded.password_hash, name=excluded.name,role='admin',updated_at=excluded.updated_at")
                .bind(id).bind(hash).bind(&now).bind(&now).execute(&mut *tx).await?;
            let id: String =
                sqlx::query_scalar("SELECT id FROM users WHERE email='admin@apprun.local'")
                    .fetch_one(&mut *tx)
                    .await?;
            sqlx::query("INSERT INTO administrator (singleton,user_id) VALUES(1,?)")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM sessions")
                .execute(&mut *tx)
                .await?;
        }
    }
    if restored {
        sqlx::query("DELETE FROM sessions")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn login(
    State(state): State<SharedState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Json(req): Json<Password>,
) -> Result<(HeaderMap, Json<Value>), Error> {
    let visitor = rate_limit::visitor(peer.map(|p| p.0 .0), &headers);
    if !state.login_limiter.allow(visitor) {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in a minute".into(),
        ));
    }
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
    Ok(Json(json!({
        "user": {"name": "Administrator"},
        "version": env!("CARGO_PKG_VERSION"),
        "remote_servers": state.config.server.remote_servers,
    })))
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
