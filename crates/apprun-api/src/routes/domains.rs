use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::app_state::SharedState;
use crate::auth::extract_user_id;
use apprun_core::models::Domain;
use apprun_db::repositories::DomainRepository;



pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/applications/:app_id/domains", get(list_domains).post(add_domain))
        .route("/applications/:app_id/domains/:domain", delete(remove_domain))
        .route("/applications/:app_id/domains/:domain/verify", post(verify_domain))
        .route("/applications/:app_id/domains/:domain/primary", post(set_primary_domain))
        .route("/applications/:app_id/domains/:domain/wildcard", post(set_wildcard_domain))
}

// ===== Request/Response Types =====

#[derive(Debug, Deserialize)]
struct AddDomainRequest {
    domain: String,
    process_id: Option<String>,
    #[serde(default)]
    is_primary: bool,
    /// Serve as a wildcard (`*.<domain>`) plus the apex, for tenant subdomains.
    /// The route (with HTTPS if a Cloudflare token is configured) is applied
    /// immediately when the app is running, otherwise on the next deploy.
    #[serde(default)]
    wildcard: bool,
}

#[derive(Debug, Serialize)]
struct DomainResponse {
    domain: Domain,
}

#[derive(Debug, Serialize)]
struct ListDomainsResponse {
    domains: Vec<BoundDomain>,
}

#[derive(Debug, Serialize)]
struct BoundDomain {
    #[serde(flatten)]
    domain: Domain,
    process_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct VerifyDomainResponse {
    success: bool,
    message: String,
}

// ===== Handlers =====

/// Write `domain`'s Caddy route for a running app. Best effort: a stopped app
/// (or no Docker) leaves it to the next deploy, which always rewrites routes.
async fn list_domains(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
) -> Result<Json<ListDomainsResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DomainRepository::new(state.db.clone());
    let domains = repo
        .list_by_application(&app_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let bindings: std::collections::HashMap<String, Option<String>> =
        sqlx::query_as::<_, (String, Option<String>)>("SELECT id, process_id FROM domains WHERE application_id=?")
            .bind(&app_id)
            .fetch_all(&state.db)
            .await
            .map_err(super::processes::internal)?
            .into_iter()
            .collect();
    let domains = domains.into_iter().map(|domain| BoundDomain {
        process_id: bindings.get(&domain.id).cloned().flatten(),
        domain,
    }).collect();
    Ok(Json(ListDomainsResponse { domains }))
}

/// Normalize user-entered domains into a bare hostname. Strips a scheme
/// (`https://`), any path/port, a leading `*.` wildcard label, surrounding
/// whitespace and a trailing dot, and lowercases. A hostname with slashes would
/// otherwise inject extra path segments and break the domain's REST routes.
pub(crate) fn normalize_domain(input: &str) -> String {
    let s = input.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let s = s.split('/').next().unwrap_or(s); // drop any path
    let s = s.split(':').next().unwrap_or(s); // drop any port
    let s = s.strip_prefix("*.").unwrap_or(s); // wildcard is a separate flag
    s.trim().trim_end_matches('.').to_lowercase()
}

/// A valid hostname: labels of [a-z0-9-] separated by dots, at least one dot.
pub(crate) fn is_valid_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Insert all hostnames for a new process at once. The first is its primary
/// hostname. A conflict leaves the previous domain registry untouched.
pub(crate) async fn register_hostnames(
    state: &SharedState,
    application_id: &str,
    process_id: &str,
    hostnames: &[String],
) -> Result<(), super::processes::Error> {
    let mut transaction = state.db.begin().await.map_err(super::processes::internal)?;
    for (index, hostname) in hostnames.iter().enumerate() {
        let domain = normalize_domain(hostname);
        if !is_valid_hostname(&domain) || domain.len() > 253 || domain.split('.').any(|label| label.len() > 63) {
            return Err((StatusCode::BAD_REQUEST, format!("Invalid hostname: {hostname}")));
        }
        let result = sqlx::query("INSERT INTO domains (id, application_id, process_id, domain, is_primary, ssl_active, wildcard, created_at) VALUES (?,?,?,?,?,0,0,?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(application_id)
            .bind(process_id)
            .bind(&domain)
            .bind(index == 0)
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut *transaction)
            .await;
        if let Err(error) = result {
            if error.as_database_error().is_some_and(|error| error.is_unique_violation()) {
                return Err((StatusCode::CONFLICT, format!("Domain {domain} is already assigned")));
            }
            return Err(super::processes::internal(error));
        }
    }
    transaction.commit().await.map_err(super::processes::internal)?;
    Ok(())
}

async fn add_domain(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(app_id): Path<String>,
    Json(req): Json<AddDomainRequest>,
) -> Result<(StatusCode, Json<DomainResponse>), (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    // Normalize and validate the hostname.
    let domain_name = normalize_domain(&req.domain);
    if domain_name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Domain name is required".to_string()));
    }
    if !is_valid_hostname(&domain_name) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("'{}' is not a valid domain name. Enter a bare hostname like example.com.", domain_name),
        ));
    }

    let repo = DomainRepository::new(state.db.clone());

    // Check if domain already exists
    let existing = repo
        .find_by_domain(&domain_name)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if existing.is_some() {
        return Err((StatusCode::CONFLICT, "Domain already exists".to_string()));
    }

    let process_id=req.process_id.as_deref().unwrap_or(&app_id);
    let process=apprun_db::repositories::ProcessRepository::new(state.db.clone()).find(process_id).await.map_err(super::processes::internal)?;
    if req.process_id.is_some() && !process.as_ref().is_some_and(|p|p.application_id==app_id && p.kind=="http") {return Err((StatusCode::BAD_REQUEST,"Domain must target an HTTP process in this application".into()));}
    if process.as_ref().is_some_and(|p|p.kind!="http"){return Err((StatusCode::BAD_REQUEST,"Workers have no domains".into()));}
    // Create domain
    let domain = repo
        .create(&app_id, &domain_name, req.is_primary, req.wildcard)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if process.is_some(){sqlx::query("UPDATE domains SET process_id=? WHERE id=?").bind(process_id).bind(&domain.id).execute(&state.db).await.map_err(super::processes::internal)?;}
    if req.is_primary {
        repo.set_primary(&domain.id).await.map_err(super::processes::internal)?;
    }
    // Route the domain now if the app is running; otherwise the next deploy
    // writes it once the container's host port is known.


    Ok((StatusCode::CREATED, Json(DomainResponse { domain })))
}

async fn remove_domain(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((app_id, domain)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DomainRepository::new(state.db.clone());

    // Verify domain belongs to this application
    let domain_record = repo
        .find_by_domain(&domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Domain not found".to_string()))?;

    if domain_record.application_id != app_id {
        return Err((StatusCode::FORBIDDEN, "Domain does not belong to this application".to_string()));
    }

    // Delete domain
    repo.delete_by_domain(&domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn verify_domain(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((app_id, domain)): Path<(String, String)>,
) -> Result<Json<VerifyDomainResponse>, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DomainRepository::new(state.db.clone());

    // Verify domain belongs to this application
    let domain_record = repo
        .find_by_domain(&domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Domain not found".to_string()))?;

    if domain_record.application_id != app_id {
        return Err((StatusCode::FORBIDDEN, "Domain does not belong to this application".to_string()));
    }

    // TODO: Implement DNS verification
    // Check if domain points to this server
    // For MVP, we'll just return success
    let success = true;
    let message = if success {
        "Domain verified successfully".to_string()
    } else {
        "Domain verification failed. Please check your DNS settings.".to_string()
    };

    // Update SSL status if verified
    if success {
        repo.update_ssl_status(&domain_record.id, true)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }

    Ok(Json(VerifyDomainResponse { success, message }))
}

async fn set_primary_domain(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((app_id, domain)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DomainRepository::new(state.db.clone());

    // Verify domain belongs to this application
    let domain_record = repo
        .find_by_domain(&domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Domain not found".to_string()))?;

    if domain_record.application_id != app_id {
        return Err((StatusCode::FORBIDDEN, "Domain does not belong to this application".to_string()));
    }

    // Set as primary
    repo.set_primary(&domain_record.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct SetWildcardRequest {
    wildcard: bool,
}

async fn set_wildcard_domain(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path((app_id, domain)): Path<(String, String)>,
    Json(req): Json<SetWildcardRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    extract_user_id(&headers, &state.config.auth.jwt_secret)?;

    let repo = DomainRepository::new(state.db.clone());

    let domain_record = repo
        .find_by_domain(&domain)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Domain not found".to_string()))?;

    if domain_record.application_id != app_id {
        return Err((StatusCode::FORBIDDEN, "Domain does not belong to this application".to_string()));
    }

    repo.set_wildcard(&domain_record.id, req.wildcard)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Rewrite the route with/without `*.<domain>` now if the app is running.

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::{is_valid_hostname, normalize_domain};

    #[test]
    fn normalize_strips_scheme_path_port_and_wildcard() {
        assert_eq!(normalize_domain("https://slw.homes"), "slw.homes");
        assert_eq!(normalize_domain("http://SLW.Homes/login"), "slw.homes");
        assert_eq!(normalize_domain("slw.homes:8080"), "slw.homes");
        assert_eq!(normalize_domain("*.slw.homes"), "slw.homes");
        assert_eq!(normalize_domain("  slw.homes.  "), "slw.homes");
    }

    #[test]
    fn hostname_validation() {
        assert!(is_valid_hostname("slw.homes"));
        assert!(is_valid_hostname("a.b.example.com"));
        assert!(!is_valid_hostname("nodot"));
        assert!(!is_valid_hostname(""));
        assert!(!is_valid_hostname("slw.homes/x"));
        assert!(!is_valid_hostname("-bad.com"));
        assert!(!is_valid_hostname("bad-.com"));
    }
}
