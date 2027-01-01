use crate::app_state::SharedState;
use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::Response,
};

#[derive(Clone)]
pub struct AuthenticatedSession(pub String);

pub async fn auth_middleware(
    State(state): State<SharedState>,
    mut req: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    let path = req.uri().path().to_owned();
    if !path.starts_with("/api/v1/")
        || matches!(
            path.as_str(),
            "/api/v1/health"
                | "/api/v1/health/"
                | "/api/v1/auth/login"
                | "/api/v1/webhooks/github"
                | "/api/v1/webhooks/gitlab"
                | "/api/v1/webhooks/github-app"
                | "/api/v1/internal/tls-ask"
        )
    {
        return Ok(next.run(req).await);
    }
    if path == "/api/v1/routes" && req.method() == axum::http::Method::GET {
        if let Ok(secret) = std::env::var("APPRUN_ROUTE_TOKEN") {
            if !secret.is_empty()
                && req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
                    == Some(secret.as_str())
            {
                return Ok(next.run(req).await);
            }
        }
    }
    let token = crate::routes::auth::session_token(req.headers())
        .ok_or((StatusCode::UNAUTHORIZED, "Authentication required".into()))?;
    let id = crate::routes::auth::authorize(&state, token).await?;
    // Setup needs its own checks, signing out, and connecting a proxy.
    if !state.setup.ready()
        && !path.starts_with("/api/v1/auth/")
        && !matches!(path.as_str(), "/api/v1/setup" | "/api/v1/setup/accept-key" | "/api/v1/proxy/caddy-daddy")
    {
        return Err((StatusCode::CONFLICT, "Finish setting up AppRun first".into()));
    }
    let session = AuthenticatedSession(token.to_owned());
    req.extensions_mut().insert(session);
    // Existing route handlers use JWT claims internally. Only the validated session
    // may supply those claims, so legacy bearer tokens cannot bypass revocation.
    if !path.starts_with("/api/v1/auth/") {
        let jwt = super::jwt::generate_token(
            &id,
            "admin@apprun.local",
            "admin",
            &state.config.auth.jwt_secret,
            1,
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Authentication unavailable".into(),
            )
        })?;
        req.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {jwt}").parse().unwrap(),
        );
    }
    Ok(next.run(req).await)
}

pub async fn session_revoked(state: &SharedState, session: &AuthenticatedSession) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        if crate::routes::auth::authorize(state, &session.0)
            .await
            .is_err()
        {
            return;
        }
    }
}
