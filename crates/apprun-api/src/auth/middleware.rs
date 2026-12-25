use axum::{extract::{Request, State}, http::{header, StatusCode}, middleware::Next, response::Response};
use crate::app_state::SharedState;

pub async fn auth_middleware(State(state): State<SharedState>, mut req: Request, next: Next) -> Result<Response, (StatusCode, String)> {
    let path = req.uri().path();
    if !path.starts_with("/api/v1/") || matches!(path, "/api/v1/health" | "/api/v1/health/" | "/api/v1/auth/login" | "/api/v1/auth/register" | "/api/v1/auth/registration-status" | "/api/v1/webhooks/github" | "/api/v1/webhooks/gitlab" | "/api/v1/internal/tls-ask") {
        return Ok(next.run(req).await);
    }
    if path == "/api/v1/routes" && req.method() == axum::http::Method::GET {
        if let Ok(secret) = std::env::var("APPRUN_ROUTE_TOKEN") {
            if !secret.is_empty() && req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) == Some(secret.as_str()) {
                return Ok(next.run(req).await);
            }
        }
    }
    let token = crate::routes::auth::session_token(req.headers()).ok_or((StatusCode::UNAUTHORIZED, "Authentication required".into()))?;
    let id = crate::routes::auth::authorize(&state, token).await?;
    // Existing route handlers use JWT claims internally. Only the validated session
    // may supply those claims, so legacy bearer tokens cannot bypass revocation.
    if !path.starts_with("/api/v1/auth/") {
        let jwt = super::jwt::generate_token(&id, "admin@apprun.local", "admin", &state.config.auth.jwt_secret, 1)
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Authentication unavailable".into()))?;
        req.headers_mut().insert(header::AUTHORIZATION, format!("Bearer {jwt}").parse().unwrap());
    }
    Ok(next.run(req).await)
}
