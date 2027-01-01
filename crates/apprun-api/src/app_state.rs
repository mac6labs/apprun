use apprun_core::config::AppConfig;
use apprun_core::models::WsEvent;
use apprun_docker::DockerClient;
use apprun_proxy::CaddyClient;
use apprun_templates::{Registry, RegistryConfig};
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

pub struct AppState {
    pub db: SqlitePool,
    pub restart_requested: tokio::sync::Notify,
    pub database_import: tokio::sync::Mutex<()>,
    /// Held while a backup is uploading.
    pub backups: tokio::sync::Mutex<()>,
    pub gateway: crate::services::gateway::Gateway,
    pub managed_proxy: crate::services::managed_proxy::Sync,
    pub caddy_daddy: crate::services::caddy_daddy::Sync,
    pub setup: crate::services::setup::Setup,
    pub login_limiter: crate::middleware::rate_limit::SharedRateLimiter,
    pub docker: Option<Arc<DockerClient>>,
    pub caddy: CaddyClient,
    pub config: AppConfig,
    pub ws_broadcast: broadcast::Sender<WsEvent>,
    pub templates: Arc<Registry>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    pub fn new(
        db: SqlitePool,
        docker: Option<DockerClient>,
        caddy: CaddyClient,
        config: AppConfig,
        trusted_proxies: crate::middleware::client_ip::TrustedProxies,
    ) -> SharedState {
        let (ws_broadcast, _) = broadcast::channel(256);
        let templates = Arc::new(Registry::new(RegistryConfig {
            registry_url: config.templates.registry_url.clone(),
            cache_dir: PathBuf::from(&config.templates.cache_dir),
            cache_ttl: Duration::from_secs(config.templates.index_ttl_seconds),
        }));
        let gateway = crate::services::gateway::Gateway::new(db.clone(), config.gateway.clone(), config.server.port, trusted_proxies.clone());
        Arc::new(Self {
            gateway,
            db,
            restart_requested: tokio::sync::Notify::new(),
            database_import: tokio::sync::Mutex::new(()),
            backups: Default::default(),
            managed_proxy: Default::default(),
            caddy_daddy: Default::default(),
            setup: Default::default(),
            login_limiter: crate::middleware::rate_limit::VisitorLimiter::per_minute(5, trusted_proxies),
            docker: docker.map(Arc::new),
            caddy,
            config,
            ws_broadcast,
            templates,
        })
    }
}
