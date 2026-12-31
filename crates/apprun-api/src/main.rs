mod app_state;
mod auth;
mod middleware;
mod routes;
mod services;
mod websocket;

use anyhow::Result;
use std::net::SocketAddr;
use axum::{http::header, middleware as axum_middleware, routing::get, Extension, Router};
use clap::{Parser, Subcommand};
use apprun_core::config::AppConfig;
use apprun_docker::DockerClient;
use apprun_proxy::CaddyClient;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};
use axum::response::Html;
use tower_http::trace::TraceLayer;
use tracing::info;
use tracing_subscriber::{fmt, EnvFilter};

#[derive(Parser)]
#[command(name = "apprun", about = "Lightweight self-hosting PaaS")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the AppRun server
    Start,
    /// Run database migrations
    Migrate,

}

#[tokio::main]
async fn main() -> Result<()> {
    // Determine log format from env var (LOG_FORMAT=json for structured logging)
    let log_format = std::env::var("LOG_FORMAT").unwrap_or_default();

    if log_format == "json" {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .init();
    } else {
        fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .init();
    }

    let cli = Cli::parse();

    // Load config from env vars (falls back to defaults)
    let config = AppConfig::from_env();

    match cli.command.unwrap_or(Commands::Start) {
        Commands::Start => start_server(config).await,
        Commands::Migrate => run_migrations(config).await,

    }
}

async fn run_migrations(config: AppConfig) -> Result<()> {
    let pool = apprun_db::create_pool(&config.database.url).await?;
    apprun_db::run_migrations(&pool).await?;
    info!("Migrations complete");
    Ok(())
}

async fn register_local_server(pool: &sqlx::SqlitePool) -> Result<()> {
    use apprun_core::models::ServerStatus;
    use apprun_db::repositories::ServerRepository;

    let repo = ServerRepository::new(pool.clone());

    // Check if local server already exists
    if repo.find_local().await?.is_some() {
        return Ok(());
    }

    // Get hostname
    let hostname = sysinfo::System::host_name().unwrap_or_else(|| "local".to_string());

    // Create local server
    let server = repo
        .create(&hostname, "localhost", 22, "root", None, true)
        .await?;

    // Set initial status to online
    repo.update_status(&server.id, ServerStatus::Online, chrono::Utc::now())
        .await?;

    info!("Local server registered: {}", hostname);
    Ok(())
}

/// Store the server's public IPv4 in settings if it isn't recorded yet.
/// Best-effort: a probe failure just leaves the value unset, and the settings
/// UI asks the user for it.
async fn seed_public_ip(pool: sqlx::SqlitePool) {
    use apprun_db::repositories::SettingsRepository;

    let repo = SettingsRepository::new(pool);
    if matches!(repo.server_public_ip().await, Ok(Some(_))) {
        return;
    }
    if let Some(ip) = apprun_proxy::cloudflare::detect_public_ip().await {
        match repo.set_server_public_ip(&ip).await {
            Ok(()) => info!("Detected public IP: {}", ip),
            Err(e) => tracing::warn!("Failed to store detected public IP: {}", e),
        }
    } else {
        tracing::warn!("Could not detect this server's public IP");
    }
}

/// Build a CorsLayer from the configured allowed_origins string.
fn build_cors(allowed_origins: &str) -> CorsLayer {
    if allowed_origins == "*" {
        return CorsLayer::permissive();
    }

    let origins: Vec<axum::http::HeaderValue> = allowed_origins
        .split(',')
        .map(|s| s.trim())
        .filter_map(|s| s.parse().ok())
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true)
}

async fn start_server(config: AppConfig) -> Result<()> {
    if config.auth.jwt_secret == "change-me-in-production" || config.auth.jwt_secret.trim().is_empty() {
        anyhow::bail!("Set APPRUN_JWT_SECRET to a persistent random secret (or the existing legacy encryption secret)");
    }
    if !matches!(config.gateway.proxy_mode.as_str(),"external"|"none"|"managed_caddy") || config.gateway.range_start>config.gateway.range_end || config.gateway.range_start==0 {anyhow::bail!("Invalid gateway configuration");}
    if config.gateway.ingress_port != 0 && (config.gateway.ingress_port == config.server.port || (config.gateway.range_start..=config.gateway.range_end).contains(&config.gateway.ingress_port)) {anyhow::bail!("APPRUN_INGRESS_PORT must differ from the console port and stay outside the gateway port range");}
    let trusted_proxies = middleware::client_ip::TrustedProxies::parse(&config.gateway.trusted_proxies).map_err(|e| anyhow::anyhow!("APPRUN_TRUSTED_PROXIES: {e}"))?;
    let administrator_password = std::env::var("APPRUN_ADMIN_PASSWORD").map_err(|_| anyhow::anyhow!("Set APPRUN_ADMIN_PASSWORD in the environment"))?;
    middleware::validation::password(&administrator_password).map_err(|(_,message)| anyhow::anyhow!("APPRUN_ADMIN_PASSWORD: {message}"))?;
    let restored = apprun_db::backup::apply_pending(&config.database.url).await?;
    // Database
    let pool = apprun_db::create_pool(&config.database.url).await?;
    apprun_db::run_migrations(&pool).await?;
    routes::auth::initialize(&pool, &administrator_password, restored).await?;
    drop(administrator_password);

    // Auto-register local server if not exists
    register_local_server(&pool).await?;

    // Docker (optional — don't fail if Docker isn't available)
    let docker = match DockerClient::new(&config.docker.socket_path) {
        Ok(client) => {
            if client.ping().await.unwrap_or(false) {
                info!("Docker connected");
                // Self-heal: upgrade any Ployer-managed container still on
                // Docker's `no` restart policy (created by older Ployer
                // versions) to `unless-stopped` so they survive host reboots.
                if let Err(e) = client.reconcile_restart_policies().await {
                    tracing::warn!("Restart-policy reconcile failed: {}", e);
                }
                Some(client)
            } else {
                tracing::warn!("Docker socket found but ping failed");
                Some(client)
            }
        }
        Err(e) => {
            tracing::warn!("Docker not available: {}", e);
            None
        }
    };

    // Caddy client. The Cloudflare token is seeded from the settings DB (set via
    // the UI), falling back to the CF_API_TOKEN env var for install-time config.
    let caddy = CaddyClient::new(&config.caddy.admin_url, &config.caddy.caddyfile_path)
        .with_cf_token(config.caddy.cf_api_token.clone());
    if let Ok(Some(token)) = apprun_db::repositories::SettingsRepository::new(pool.clone())
        .cf_api_token()
        .await
    {
        caddy.set_cf_token(Some(token));
    }

    // Detect this server's public IP once, in the background, so the settings
    // UI can show what a custom dashboard domain's A record must point at (and
    // so Ployer can write that record itself via Cloudflare). A user-supplied
    // override already in the DB always wins.
    tokio::spawn(seed_public_ip(pool.clone()));

    let addr = format!("{}:{}", config.server.host, config.server.port);
    let cors = build_cors(&config.server.allowed_origins);

    // For each visitor. The console alone makes a few hundred while a deploy runs.
    let rate_limiter = middleware::rate_limit::VisitorLimiter::per_minute(1200, trusted_proxies.clone());

    // Build shared state
    let state = app_state::AppState::new(pool.clone(), docker, caddy, config, trusted_proxies);

    sqlx::query("UPDATE replicas SET status='starting' WHERE status='healthy'").execute(&state.db).await?;
    services::deployment::recover(&state).await?;
    state.gateway.restore().await?;
    state.gateway.listen_ingress().await;
    services::process_runtime::spawn_reconciler(state.clone());
    services::workers::spawn_scheduler(state.clone());
    services::managed_proxy::spawn(state.clone());
    services::caddy_daddy::spawn(state.clone());
    services::github::spawn(state.clone());
    services::backups::spawn(state.clone());
    services::resource_metrics::spawn(state.clone());
    routes::runtime_logs::spawn_cleanup(state.clone());
    routes::webhooks::spawn_auto_deploy(state.clone());

    // Start health monitors
    services::health_monitor::spawn_health_monitor(pool.clone(), state.ws_broadcast.clone(), state.config.get_secret_key(), state.config.server.remote_servers);
    services::app_health_monitor::spawn_app_health_monitor(
        pool.clone(),
        state.docker.clone(),
        state.ws_broadcast.clone(),
    );

    let app = Router::new()
        .nest("/api/v1", routes::api_router())
        .route(
            "/favicon.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../../../frontend/favicon.svg"),
                )
            }),
        )
        .route(
            "/logo.svg",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../../../frontend/logo.svg"),
                )
            }),
        )
        .fallback(|| async { Html(include_str!("../../../frontend/index.html")) })
        .layer(axum_middleware::from_fn_with_state(state.clone(), auth::middleware::auth_middleware));

    let app = app
        .layer(axum_middleware::from_fn(
            middleware::rate_limit::rate_limit_middleware,
        ))
        .layer(Extension(rate_limiter))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state.clone());

    info!("AppRun server starting on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Graceful shutdown on SIGTERM or Ctrl-C
    tokio::select! {
        result = async { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(shutdown_signal()).await } => result?,
        _ = state.restart_requested.notified() => {
            info!("Restarting to apply database import");
        }
    }

    state.gateway.traffic.save().await;
    info!("Server shut down gracefully");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received Ctrl-C, shutting down"),
        _ = terminate => info!("Received SIGTERM, shutting down"),
    }
}
