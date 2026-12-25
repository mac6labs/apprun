use apprun_db::repositories::SettingsRepository;
use apprun_proxy::cloudflare::{self, CloudflareClient, Zone};
use apprun_proxy::DEFAULT_ROUTE_KEY;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::app_state::SharedState;
use crate::auth::extract_user_id;
use crate::routes::domains::is_valid_hostname;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/", get(get_settings).put(update_settings))
        .route("/cloudflare/zones", get(list_cloudflare_zones))
}

/// Shared-IP wildcard DNS services. A dashboard on one of these is the
/// install-time default, not a domain the user chose.
fn is_shared_ip_dns(domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_lowercase();
    d.ends_with(".nip.io") || d.ends_with(".sslip.io")
}

#[derive(Debug, Serialize)]
struct SettingsResponse {
    allow_registration: bool,
    proxy_mode: String,
    gateway_host: String,
    /// Whether a Cloudflare API token is configured (the token itself is never
    /// returned).
    cf_api_token_set: bool,
    /// Whether the running Caddy has the Cloudflare DNS plugin. If false, HTTPS
    /// wildcard certs cannot be issued until a plugin build of Caddy is installed.
    cloudflare_plugin_available: bool,
    /// Hostname the dashboard is served on right now.
    dashboard_domain: String,
    /// Every hostname the dashboard answers on — a custom domain keeps the
    /// original `<ip>.nip.io` address as a fallback.
    dashboard_hosts: Vec<String>,
    /// False while the dashboard is still on the install-time nip.io default.
    dashboard_domain_custom: bool,
    /// Public IPv4 of this server — the target of the `A` record a custom
    /// dashboard domain needs. `null` when detection failed and no override is
    /// set.
    server_ip: Option<String>,
    /// App that receives every HTTPS hostname no route claims (e.g. customer
    /// domains proxied through Cloudflare). `null` when unset.
    default_app_id: Option<String>,
    /// Whether the default-app catch-all is live in Caddy. False while a
    /// default app is set but not running — it's routed on its next deploy.
    default_app_routed: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateSettingsRequest {
    #[serde(default)]
    allow_registration: Option<bool>,
    /// Set/replace the Cloudflare API token. An empty string clears it. Omit to
    /// leave it unchanged.
    #[serde(default)]
    cf_api_token: Option<String>,
    /// Override the detected public IP (NAT, multi-homed hosts, floating IPs).
    #[serde(default)]
    server_ip: Option<String>,
    /// Set the default app by id. An empty string clears it. Omit to leave it
    /// unchanged.
    #[serde(default)]
    default_app_id: Option<String>,
}

/// Resolve the hostname the dashboard is actually served on. The Caddyfile is
/// the source of truth — it is what Caddy loaded — with the boot-time config
/// as a fallback for dev runs that have no Caddyfile.
fn effective_dashboard_hosts(state: &SharedState) -> Vec<String> {
    if state.config.gateway.proxy_mode != "managed_caddy" {
        return vec![state.config.server.base_domain.clone()];
    }
    let hosts = state.caddy.dashboard_hosts();
    if hosts.is_empty() {
        vec![state.config.server.base_domain.clone()]
    } else {
        hosts
    }
}

async fn current_settings(state: &SharedState) -> Result<SettingsResponse, (StatusCode, String)> {
    let repo = SettingsRepository::new(state.db.clone());
    let server_ip = repo
        .server_public_ip()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let default_app_id = repo
        .default_app_id()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let hosts = effective_dashboard_hosts(state);
    let dashboard_domain = hosts.first().cloned().unwrap_or_default();

    Ok(SettingsResponse {
        allow_registration: false,
        proxy_mode: state.config.gateway.proxy_mode.clone(),
        gateway_host: state.config.gateway.advertised_host.clone(),
        cf_api_token_set: state.caddy.cf_token_is_set(),
        cloudflare_plugin_available: state.config.gateway.proxy_mode == "managed_caddy"
            && state.caddy.cloudflare_plugin_available(),
        dashboard_domain_custom: !is_shared_ip_dns(&dashboard_domain),
        dashboard_domain,
        dashboard_hosts: hosts,
        server_ip,
        default_app_routed: state.config.gateway.proxy_mode == "managed_caddy"
            && state.caddy.current_upstream(DEFAULT_ROUTE_KEY).is_some(),
        default_app_id,
    })
}

async fn get_settings(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Result<Json<SettingsResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;
    Ok(Json(current_settings(&state).await?))
}

async fn update_settings(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<UpdateSettingsRequest>,
) -> Result<Json<SettingsResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = SettingsRepository::new(state.db.clone());

    if req.allow_registration == Some(true) {
        return Err((
            StatusCode::FORBIDDEN,
            "Additional administrators are disabled".into(),
        ));
    }
    if let Some(allow) = req.allow_registration {
        let value = if allow { "true" } else { "false" };
        repo.set("allow_registration", value)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }

    if let Some(token) = req.cf_api_token {
        let trimmed = token.trim().to_string();
        repo.set("cf_api_token", &trimmed)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // Apply immediately so new wildcard deploys pick it up without a restart.
        let token_opt = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        };
        state.caddy.set_cf_token(token_opt);
    }

    if let Some(ip) = req.server_ip {
        let trimmed = ip.trim();
        if !trimmed.is_empty() && !cloudflare::is_ipv4(trimmed) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("'{}' is not a valid IPv4 address.", trimmed),
            ));
        }
        repo.set_server_public_ip(trimmed)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }

    if req.default_app_id.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Configure catch-all routing in your reverse proxy".into(),
        ));
    }

    Ok(Json(current_settings(&state).await?))
}

#[derive(Debug, Deserialize)]
pub struct TlsAskQuery {
    #[serde(default)]
    domain: String,
}

/// Caddy's `on_demand_tls` ask endpoint. Caddy calls it (unauthenticated,
/// from localhost) before issuing a certificate for a hostname that hit the
/// default-app catch-all; anything but 200 refuses the certificate. Approve
/// real hostnames only while a default app is set, so the catch-all can't be
/// used to mint certificates for arbitrary names otherwise.
pub async fn tls_ask(State(state): State<SharedState>, Query(q): Query<TlsAskQuery>) -> StatusCode {
    if !is_on_demand_hostname(&q.domain) {
        return StatusCode::FORBIDDEN;
    }
    if state.config.gateway.proxy_mode != "managed_caddy" {
        return StatusCode::FORBIDDEN;
    }
    let domain = q.domain.trim_end_matches('.').to_lowercase();
    match sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM domains WHERE domain=? OR (wildcard=1 AND ? LIKE '%.'||domain))").bind(&domain).bind(&domain).fetch_one(&state.db).await {Ok(true)=>StatusCode::OK,Ok(false)=>StatusCode::FORBIDDEN,Err(_)=>StatusCode::INTERNAL_SERVER_ERROR}
}

/// A DNS name worth a certificate: a valid hostname that isn't an IP literal.
fn is_on_demand_hostname(domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_lowercase();
    is_valid_hostname(&d)
        && !d
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.chars().all(|c| c.is_ascii_digit()))
}

#[derive(Debug, Serialize)]
struct ZonesResponse {
    zones: Vec<Zone>,
}

/// Domains the configured Cloudflare token can write DNS for. Lets the UI offer
/// a picker and tells the user up front whether their token covers the domain
/// they're about to set.
async fn list_cloudflare_zones(
    State(state): State<SharedState>,
    headers: HeaderMap,
) -> Result<Json<ZonesResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let Some(token) = state.caddy.cf_token() else {
        return Ok(Json(ZonesResponse { zones: Vec::new() }));
    };

    let zones = CloudflareClient::new(token)
        .list_zones()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;

    Ok(Json(ZonesResponse { zones }))
}

#[cfg(test)]
mod tests {
    use super::is_shared_ip_dns;

    #[test]
    fn on_demand_hostname_filter() {
        assert!(super::is_on_demand_hostname("resodemo.com"));
        assert!(super::is_on_demand_hostname("www.ResoDemo.com."));
        assert!(!super::is_on_demand_hostname("3.144.143.144"));
        assert!(!super::is_on_demand_hostname("localhost"));
        assert!(!super::is_on_demand_hostname(""));
    }

    #[test]
    fn shared_ip_dns_detection() {
        assert!(is_shared_ip_dns("3.144.143.144.nip.io"));
        assert!(is_shared_ip_dns("1.2.3.4.sslip.io"));
        assert!(!is_shared_ip_dns("ployer.example.com"));
        assert!(!is_shared_ip_dns("nip.io.example.com"));
    }
}
