mod app_state;
mod auth;
mod middleware;
mod routes;
mod services;
mod websocket;

use anyhow::Result;
use axum::{middleware as axum_middleware, Extension, Router};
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
    /// Reset the administrator password
    ResetPassword {
        /// User email address
        #[arg(long)]
        email: Option<String>,
        /// New password (min 8 chars)
        #[arg(long)]
        password: String,
    },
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
        Commands::ResetPassword { email, password } => {
            reset_password(config, email.as_deref(), &password).await
        }
    }
}

async fn run_migrations(config: AppConfig) -> Result<()> {
    let pool = apprun_db::create_pool(&config.database.url).await?;
    apprun_db::run_migrations(&pool).await?;
    info!("Migrations complete");
    Ok(())
}

async fn reset_password(config: AppConfig, email: Option<&str>, password: &str) -> Result<()> {
    if password.len() < 8 {
        anyhow::bail!("Password must be at least 8 characters");
    }

    let pool = apprun_db::create_pool(&config.database.url).await?;
    apprun_db::run_migrations(&pool).await?;
    let id: String = match email {
        Some(email) => sqlx::query_scalar("SELECT id FROM users WHERE email = ? AND role = 'admin'")
            .bind(email).fetch_optional(&pool).await?,
        None => sqlx::query_scalar("SELECT user_id FROM administrator WHERE singleton = 1")
            .fetch_optional(&pool).await?,
    }.ok_or_else(|| anyhow::anyhow!("Administrator not selected. Use --email for legacy administrator recovery."))?;
    let hash = auth::password::hash_password(password)?;
    let mut tx = pool.begin().await?;
    sqlx::query("INSERT INTO administrator (singleton, user_id) VALUES (1, ?) ON CONFLICT(singleton) DO UPDATE SET user_id = excluded.user_id").bind(&id).execute(&mut *tx).await?;
    sqlx::query("UPDATE users SET password_hash = ?, updated_at = ? WHERE id = ?")
        .bind(hash).bind(chrono::Utc::now().to_rfc3339()).bind(id).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM sessions").execute(&mut *tx).await?;
    tx.commit().await?;
    info!("Administrator password reset");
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
    // Database
    let pool = apprun_db::create_pool(&config.database.url).await?;
    apprun_db::run_migrations(&pool).await?;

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

    // Self-heal Caddy upstreams: after a reboot, managed containers restart on
    // new ephemeral host ports while apps.caddy still points at the old port —
    // every request 502s. Re-point each app's routes at its live port so
    // routing survives reboots/restarts (INC-2026-08-20-slw-homes-502).
    if config.gateway.proxy_mode == "managed_caddy" {
    if let Some(ref docker_client) = docker {
        match services::caddy_reconcile::reconcile_caddy_upstreams(
            &pool,
            docker_client,
            &caddy,
            &config.server.base_domain,
        )
        .await
        {
            Ok(n) if n > 0 => {
                info!("Caddy upstream reconcile: repointed {} route(s) to live ports", n)
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Caddy upstream reconcile failed: {}", e),
        }
    }

    }
    // Detect this server's public IP once, in the background, so the settings
    // UI can show what a custom dashboard domain's A record must point at (and
    // so Ployer can write that record itself via Cloudflare). A user-supplied
    // override already in the DB always wins.
    tokio::spawn(seed_public_ip(pool.clone()));

    let addr = format!("{}:{}", config.server.host, config.server.port);
    let cors = build_cors(&config.server.allowed_origins);

    // Rate limiter: 300 req/min globally
    let rate_limiter = middleware::rate_limit::new_rate_limiter(300);

    // Build shared state
    let state = app_state::AppState::new(pool.clone(), docker, caddy, config);

    state.gateway.restore().await?;
    services::process_runtime::spawn_reconciler(state.clone());
    services::workers::spawn_scheduler(state.clone());

    // Start health monitors
    services::health_monitor::spawn_health_monitor(pool.clone(), state.ws_broadcast.clone());
    services::app_health_monitor::spawn_app_health_monitor(
        pool.clone(),
        state.docker.clone(),
        state.ws_broadcast.clone(),
    );

    // Start stats aggregator
    services::stats_aggregator::spawn_stats_aggregator(pool, state.docker.clone());

    let app = Router::new()
        .nest("/api/v1", routes::api_router())
        .fallback(|| async { Html(include_str!("../../../frontend/index.html")) })
        .layer(axum_middleware::from_fn_with_state(state.clone(), auth::middleware::auth_middleware));

    let app = app
        .layer(axum_middleware::from_fn(
            middleware::rate_limit::rate_limit_middleware,
        ))
        .layer(Extension(rate_limiter))
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state);

    info!("AppRun server starting on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Graceful shutdown on SIGTERM or Ctrl-C
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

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
