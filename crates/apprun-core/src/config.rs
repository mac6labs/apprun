use serde::{Deserialize, Serialize};
use sha2::{Sha256, Digest};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub auth: AuthConfig,
    pub docker: DockerConfig,
    pub caddy: CaddyConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub templates: TemplatesConfig,
}

impl AppConfig {
    /// Derive a 32-byte encryption key from the JWT secret using SHA-256
    pub fn get_secret_key(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(self.auth.jwt_secret.as_bytes());
        hasher.finalize().into()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub base_domain: String,
    pub public_url: String,
    /// Comma-separated list of allowed CORS origins, e.g. "http://localhost:5173,https://app.example.com"
    /// Use "*" to allow all origins (default, suitable for development).
    pub allowed_origins: String,
    /// Shows servers other than this one. Off, because services can't run on them yet.
    #[serde(default)]
    pub remote_servers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub token_expiry_hours: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerConfig {
    pub socket_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplatesConfig {
    pub registry_url: String,
    pub cache_dir: String,
    /// How long the catalog index can be served from the in-memory cache
    /// before refetching. Disk fallback still applies on network failure.
    #[serde(default = "default_index_ttl_seconds")]
    pub index_ttl_seconds: u64,
}

fn default_index_ttl_seconds() -> u64 {
    15
}

impl Default for TemplatesConfig {
    fn default() -> Self {
        Self {
            registry_url: "https://ployer.nusendra.com/templates".to_string(),
            cache_dir: "/opt/ployer/templates-cache".to_string(),
            index_ttl_seconds: default_index_ttl_seconds(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaddyConfig {
    pub admin_url: String,
    pub caddyfile_path: String,
    /// Cloudflare API token for DNS-01 wildcard certificates. When set, real
    /// custom domains are served over HTTPS instead of plain HTTP.
    #[serde(default)]
    pub cf_api_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub proxy_mode: String,
    pub bind: String,
    pub advertised_host: String,
    pub range_start: u16,
    pub range_end: u16,
    /// One HTTP port for every app, chosen by the Host header. 0 turns it off.
    pub ingress_port: u16,
    pub network: String,
    /// Public addresses or ranges of proxies whose X-Forwarded-For is believed.
    #[serde(default)]
    pub trusted_proxies: String,
}
impl Default for GatewayConfig {
    fn default() -> Self {
        Self { proxy_mode: "external".into(), bind: "127.0.0.1".into(), advertised_host: "localhost".into(), range_start: 20000, range_end: 29999, ingress_port: 3080, network: "apprun".into(), trusted_proxies: String::new() }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig {
                host: "0.0.0.0".to_string(),
                port: 3001,
                base_domain: "localhost".to_string(),
                public_url: "http://localhost:3001".to_string(),
                allowed_origins: "*".to_string(),
                remote_servers: false,
            },
            database: DatabaseConfig {
                url: "sqlite://ployer.db?mode=rwc".to_string(),
            },
            auth: AuthConfig {
                jwt_secret: "change-me-in-production".to_string(),
                token_expiry_hours: 24,
            },
            docker: DockerConfig {
                socket_path: "/var/run/docker.sock".to_string(),
            },
            caddy: CaddyConfig {
                admin_url: "http://localhost:2019".to_string(),
                caddyfile_path: "/opt/ployer/Caddyfile".to_string(),
                cf_api_token: None,
            },
            templates: TemplatesConfig::default(),
            gateway: GatewayConfig::default(),
        }
    }
}

impl AppConfig {
    /// Load config from environment variables, falling back to defaults.
    ///
    /// Supported env vars:
    ///   PLOYER_HOST, PLOYER_PORT, PLOYER_BASE_DOMAIN, PLOYER_PUBLIC_URL,
    ///   PLOYER_ALLOWED_ORIGINS, PLOYER_DATABASE_URL, PLOYER_JWT_SECRET,
    ///   PLOYER_TOKEN_EXPIRY_HOURS, PLOYER_DOCKER_SOCKET, PLOYER_CADDY_URL
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        cfg.database.url = if std::path::Path::new("/data").is_dir() {
            if std::path::Path::new("/data/ployer.db").exists() {"sqlite:///data/ployer.db?mode=rwc"} else {"sqlite:///data/apprun.db?mode=rwc"}
        } else if std::path::Path::new("ployer.db").exists() {"sqlite://ployer.db?mode=rwc"} else {"sqlite://apprun.db?mode=rwc"}.into();
        let env = |key: &str| std::env::var(format!("APPRUN_{key}")).or_else(|_| std::env::var(format!("PLOYER_{key}")));

        if let Ok(v) = env("HOST")            { cfg.server.host = v; }
        if let Ok(v) = env("PORT")            { if let Ok(p) = v.parse() { cfg.server.port = p; } }
        if let Ok(v) = env("BASE_DOMAIN")     { cfg.server.base_domain = v; }
        if let Ok(v) = env("PUBLIC_URL")      { cfg.server.public_url = v; }
        if let Ok(v) = env("ALLOWED_ORIGINS") { cfg.server.allowed_origins = v; }
        if let Ok(v) = env("REMOTE_SERVERS")  { cfg.server.remote_servers = matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"); }
        if let Ok(v) = env("DATABASE_URL")    { cfg.database.url = v; }
        if let Ok(v) = env("JWT_SECRET")      { cfg.auth.jwt_secret = v; }
        if let Ok(v) = env("TOKEN_EXPIRY_HOURS") { if let Ok(h) = v.parse() { cfg.auth.token_expiry_hours = h; } }
        if let Ok(v) = env("DOCKER_SOCKET")   { cfg.docker.socket_path = v; }
        if let Ok(v) = env("CADDY_URL")        { cfg.caddy.admin_url = v; }
        if let Ok(v) = env("CADDYFILE")        { cfg.caddy.caddyfile_path = v; }
        if let Ok(v) = std::env::var("CF_API_TOKEN")            { if !v.trim().is_empty() { cfg.caddy.cf_api_token = Some(v); } }
        if let Ok(v) = env("TEMPLATES_URL")    { cfg.templates.registry_url = v; }
        if let Ok(v) = env("TEMPLATES_CACHE_DIR") { cfg.templates.cache_dir = v; }
        if let Ok(v) = env("TEMPLATES_INDEX_TTL_SECONDS") { if let Ok(s) = v.parse() { cfg.templates.index_ttl_seconds = s; } }

        if let Ok(v) = env("PROXY_MODE") { cfg.gateway.proxy_mode = v; }
        if let Ok(v) = env("GATEWAY_BIND") { cfg.gateway.bind = v; }
        if let Ok(v) = env("GATEWAY_HOST") { cfg.gateway.advertised_host = v; }
        if let Ok(v) = env("PORT_RANGE_START") { if let Ok(p) = v.parse() { cfg.gateway.range_start = p; } }
        if let Ok(v) = env("PORT_RANGE_END") { if let Ok(p) = v.parse() { cfg.gateway.range_end = p; } }
        if let Ok(v) = env("INGRESS_PORT") { if let Ok(p) = v.parse() { cfg.gateway.ingress_port = p; } }
        if let Ok(v) = env("TRUSTED_PROXIES") { cfg.gateway.trusted_proxies = v; }
        if let Ok(v) = env("APP_NETWORK") { cfg.gateway.network = v; }
        cfg
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
