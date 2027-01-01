//! Makes sure nothing critical is missing before AppRun is used.
//!
//! Settings that AppRun can't even start without are checked first: if one is
//! wrong, only a page explaining the fix is served. The rest are checked after
//! the first sign-in, and the API stays closed until they are right.
use crate::app_state::SharedState;
use apprun_core::{config::AppConfig, crypto};
use apprun_db::repositories::SettingsRepository;
use apprun_docker::DockerClient;
use axum::{
    http::{header, StatusCode},
    response::{Html, IntoResponse},
    routing::{any, get},
    Json, Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    net::IpAddr,
    sync::atomic::{AtomicBool, Ordering},
};

const DONE: &str = "setup_done";
const PROXY: &str = "setup_proxy";
/// A known text encrypted with the secret key, to notice when the key changes.
const KEY_CHECK: &str = "secret_check";
const KEY_TEXT: &str = "apprun";

/// Whether the API is open.
#[derive(Default)]
pub struct Setup(AtomicBool);
impl Setup {
    pub fn ready(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set_ready(&self, ready: bool) {
        self.0.store(ready, Ordering::Relaxed)
    }
}

/// An environment variable to fix. Shown before sign-in, so never its value.
#[derive(Debug, Serialize, PartialEq)]
pub struct Problem {
    pub name: &'static str,
    pub message: String,
}

fn url_host(address: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(address.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some()).then_some(url)
}

/// What stops AppRun from starting.
pub fn environment_problems(config: &AppConfig, password: Option<&str>) -> Vec<Problem> {
    let mut problems = vec![];
    let mut problem = |name, message: &str| problems.push(Problem { name, message: message.into() });
    let secret = config.auth.jwt_secret.trim();
    if secret.is_empty() || secret == "change-me-in-production" {
        problem("APPRUN_JWT_SECRET", "Missing. It encrypts your apps' variables and saved credentials.");
    }
    match password {
        None | Some("") => problem("APPRUN_ADMIN_PASSWORD", "Missing. You sign in to the console with it."),
        Some(value) => {
            if let Err((_, message)) = crate::middleware::validation::password(value) {
                problem("APPRUN_ADMIN_PASSWORD", &format!("{message}."));
            }
        }
    }
    if url_host(&config.server.public_url).is_none() {
        problem("APPRUN_PUBLIC_URL", "Must be a full address, such as https://apprun.example.com.");
    }
    let gateway = &config.gateway;
    if crate::middleware::client_ip::TrustedProxies::parse(&gateway.trusted_proxies).is_err() {
        problem("APPRUN_TRUSTED_PROXIES", "Must be IP addresses or ranges separated by commas, such as 203.0.113.10.");
    }
    if !matches!(gateway.proxy_mode.as_str(), "external" | "none" | "managed_caddy") {
        problem("APPRUN_PROXY_MODE", "Must be external, managed_caddy or none.");
    }
    let range = gateway.range_start..=gateway.range_end;
    if range.is_empty() || gateway.range_start == 0 {
        problem("APPRUN_PORT_RANGE_START", "Must be above 0 and no higher than APPRUN_PORT_RANGE_END.");
    }
    if gateway.ingress_port != 0 && (gateway.ingress_port == config.server.port || range.contains(&gateway.ingress_port)) {
        problem("APPRUN_INGRESS_PORT", "Must differ from the console's port and stay outside the app port range.");
    }
    problems
}

/// Served instead of AppRun while the environment needs fixing.
pub fn problem_site(problems: &[Problem]) -> Router {
    let list = serde_json::to_string(problems).unwrap_or_default().replace('<', "\\u003c");
    let page = include_str!("../../../../frontend/setup.html").replace("/*PROBLEMS*/[]", &list);
    let answer = json!({"status": "setup", "version": env!("CARGO_PKG_VERSION"), "problems": problems});
    crate::routes::docs::router()
        .route(
            "/favicon.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], include_str!("../../../../frontend/favicon.svg")) }),
        )
        .route("/api/*path", any(move || async move { (StatusCode::SERVICE_UNAVAILABLE, Json(answer)) }))
        .fallback(move || async move { ([(header::CACHE_CONTROL, "no-store")], Html(page)).into_response() })
}

#[derive(Serialize)]
struct Check {
    id: &'static str,
    title: &'static str,
    ok: bool,
    detail: String,
}

fn settings(state: &SharedState) -> SettingsRepository {
    SettingsRepository::new(state.db.clone())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Key {
    /// Nothing is encrypted yet, so any key will do.
    Unused,
    Matches,
    Changed,
}

/// Whether the secret key is the one saved data was encrypted with.
async fn key(state: &SharedState) -> anyhow::Result<Key> {
    let secret = state.config.get_secret_key();
    let readable = |text: &str| crypto::decrypt(text, &secret).is_ok();
    if let Some(check) = settings(state).get(KEY_CHECK).await?.filter(|v| !v.is_empty()) {
        return Ok(if readable(&check) { Key::Matches } else { Key::Changed });
    }
    // Data from before this check existed.
    let saved: Vec<String> = sqlx::query_scalar(
        "SELECT * FROM (SELECT value_encrypted FROM environment_variables LIMIT 20) \
         UNION ALL SELECT * FROM (SELECT value_encrypted FROM process_environment LIMIT 20) \
         UNION ALL SELECT * FROM (SELECT secret_encrypted FROM credentials LIMIT 20) \
         UNION ALL SELECT * FROM (SELECT private_key_encrypted FROM deploy_keys LIMIT 20) \
         UNION ALL SELECT value FROM settings WHERE key IN ('caddy_daddy_key','backup_storage','github_app') AND value<>''",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(match saved.iter().any(|v| readable(v)) {
        true => Key::Matches,
        false if saved.is_empty() => Key::Unused,
        false => Key::Changed,
    })
}

async fn remember_key(state: &SharedState) -> anyhow::Result<()> {
    let check = crypto::encrypt(KEY_TEXT, &state.config.get_secret_key())?;
    settings(state).set(KEY_CHECK, &check).await
}

async fn docker_problem(state: &SharedState) -> Option<String> {
    if let Some(docker) = &state.docker {
        if docker.ping().await.unwrap_or(false) {
            return None;
        }
    }
    let socket = &state.config.docker.socket_path;
    if state.docker.is_none() {
        if let Ok(docker) = DockerClient::new(socket) {
            if docker.ping().await.unwrap_or(false) {
                return Some("Docker can be reached now. Restart AppRun to use it.".into());
            }
        }
    }
    Some(format!("AppRun can't reach Docker at {socket}. Make sure Docker is running and that AppRun has access to this socket."))
}

fn is_local(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host == "localhost" || host.ends_with(".localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The console's own address, compared with the one it was just opened at.
fn address(public_url: &str, opened_at: &str) -> (bool, String) {
    let Some(url) = url_host(public_url) else {
        return (false, "APPRUN_PUBLIC_URL must be a full address.".into());
    };
    let host = url.host_str().unwrap_or_default();
    let opened_host = url_host(&format!("http://{opened_at}")).and_then(|u| u.host_str().map(str::to_owned));
    if is_local(host) {
        if let Some(opened) = opened_host.filter(|h| !is_local(h)) {
            return (false, format!("You opened this page at {opened}, but APPRUN_PUBLIC_URL is {public_url}. Set it in .env to the address you use, then run docker compose up -d."));
        }
        return (true, format!("{public_url}. Only this machine can open it, so GitHub can't announce pushes and AppRun checks every minute instead."));
    }
    if url.scheme() == "http" {
        return (true, format!("{public_url}. Use https:// unless this is a private network, because your password is sent unencrypted."));
    }
    (true, public_url.into())
}

/// Opens the API if setup was finished earlier and the secret key still fits.
pub async fn load(state: &SharedState) -> anyhow::Result<()> {
    let done = settings(state).get(DONE).await?.as_deref() == Some("1");
    let changed = key(state).await? == Key::Changed;
    if changed {
        tracing::error!("APPRUN_JWT_SECRET is not the one saved data was encrypted with. Sign in to the console for help.");
    }
    state.setup.set_ready(done && !changed);
    Ok(())
}

async fn checks(state: &SharedState, opened_at: &str) -> anyhow::Result<Vec<Check>> {
    let done = settings(state).get(DONE).await?.as_deref() == Some("1");
    let (ok, detail) = match key(state).await? {
        Key::Changed => (false, "APPRUN_JWT_SECRET isn't the one your saved variables and credentials were encrypted with. Put the earlier value back in .env, then run docker compose up -d."),
        Key::Unused if !done && state.config.auth.jwt_secret.trim().len() < 32 => {
            (false, "APPRUN_JWT_SECRET is too short. Use at least 32 characters, such as the output of openssl rand -hex 32.")
        }
        _ => (true, "Keep a copy of APPRUN_JWT_SECRET somewhere safe. Backups can't be fully restored without it."),
    };
    let mut checks = vec![Check { id: "key", title: "Secret key", ok, detail: detail.into() }];
    let docker = docker_problem(state).await;
    checks.push(Check { id: "docker", title: "Docker", ok: docker.is_none(), detail: docker.unwrap_or_else(|| "Connected.".into()) });
    let (ok, detail) = address(&state.config.server.public_url, opened_at);
    checks.push(Check { id: "address", title: "Console address", ok, detail });
    Ok(checks)
}

pub async fn status(state: &SharedState, opened_at: &str) -> anyhow::Result<Value> {
    let repo = settings(state);
    let proxy = match state.config.gateway.proxy_mode.as_str() {
        "managed_caddy" => Some("managed_caddy".to_owned()),
        _ => repo.get(PROXY).await?,
    };
    Ok(json!({
        "complete": state.setup.ready(),
        "checks": checks(state, opened_at).await?,
        "key_changed": key(state).await? == Key::Changed,
        "proxy": proxy,
        "caddy_daddy": super::caddy_daddy::addresses(state).await?.is_some(),
        "server_ip": repo.server_public_ip().await?,
        "ingress_port": state.config.gateway.ingress_port,
    }))
}

/// Opens the API, unless something still needs fixing. Says what, if so.
pub async fn finish(state: &SharedState, opened_at: &str, proxy: &str) -> anyhow::Result<Result<(), String>> {
    if let Some(check) = checks(state, opened_at).await?.into_iter().find(|c| !c.ok) {
        return Ok(Err(format!("{}: {}", check.title, check.detail)));
    }
    if state.config.gateway.proxy_mode != "managed_caddy" {
        match proxy {
            "caddy_daddy" if super::caddy_daddy::addresses(state).await?.is_none() => {
                return Ok(Err("Connect caddy.daddy first, or choose another option".into()));
            }
            "caddy_daddy" | "other" | "later" => settings(state).set(PROXY, proxy).await?,
            _ => return Ok(Err("Choose how visitors reach your apps".into())),
        }
    }
    remember_key(state).await?;
    settings(state).set(DONE, "1").await?;
    state.setup.set_ready(true);
    Ok(Ok(()))
}

/// For when the earlier key is lost. What it encrypted stays unreadable.
pub async fn accept_key(state: &SharedState) -> anyhow::Result<()> {
    if key(state).await? == Key::Changed {
        remember_key(state).await?;
        load(state).await?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
