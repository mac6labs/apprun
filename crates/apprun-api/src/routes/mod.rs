pub mod backups;
pub mod caddy_daddy;
pub mod credentials;
pub mod github;
pub mod database;
pub mod reports;
pub mod runtime_logs;
pub mod workers;
pub mod gateway;
pub mod processes;
pub mod health;
pub mod auth;
pub mod servers;
pub mod containers;
pub mod applications;
pub mod deployments;
pub mod docs;
pub mod domains;
pub mod webhooks;
pub mod monitoring;
pub mod settings;
pub mod setup;
pub mod templates;
pub mod terminal;

use axum::{routing::get, Router};
use crate::app_state::SharedState;
use crate::websocket;

pub fn api_router() -> Router<SharedState> {
    Router::new()
        .nest("/health", health::router())
        .nest("/auth", auth::router())
        .nest("/servers", servers::router())
        .nest("/containers", containers::router())
        .nest("/networks", containers::networks_router())
        .nest("/volumes", containers::volumes_router())
        .nest("/applications", applications::router())
        .merge(processes::router())
        .merge(workers::router())
        .merge(reports::router())
        .merge(runtime_logs::router())
        .merge(gateway::router())
        .merge(caddy_daddy::router())
        .merge(setup::router())
        .merge(credentials::router())
        .merge(github::router())
        .merge(backups::router())
        .merge(database::router())
        .merge(deployments::app_deploy_router())
        .merge(domains::router())
        .merge(webhooks::router())
        .merge(monitoring::router())
        .nest("/deployments", deployments::router())
        .nest("/settings", settings::router())
        .nest("/templates", templates::router())

        .route("/internal/tls-ask", get(settings::tls_ask))
        .route("/ws", get(websocket::websocket_handler))
        .route("/applications/:id/terminal", get(terminal::terminal_ws_handler))
}
