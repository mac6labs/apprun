use crate::app_state::SharedState;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::time::Duration;

/// Reconcile only routes bearing AppRun's stable route IDs, using Caddy's
/// private admin endpoint. The rest of the configured server is left intact.
async fn reconcile(state: &SharedState) -> Result<()> {
    let server = std::env::var("APPRUN_CADDY_SERVER").unwrap_or_else(|_| "srv0".into());
    if !server
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(anyhow!("Invalid Caddy server name"));
    }
    let base = state.config.caddy.admin_url.trim_end_matches('/');
    let url = format!("{base}/config/apps/http/servers/{server}/routes");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let existing: Vec<Value> = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let routes:Vec<(String,String,i64,bool)>=sqlx::query_as("SELECT d.id,d.domain,r.port,d.wildcard FROM domains d JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id) JOIN port_reservations r ON r.process_id=p.id WHERE p.enabled=1").fetch_all(&state.db).await?;
    let mut desired = std::collections::HashMap::new();
    for (id, domain, port, wildcard) in routes {
        let id = format!("apprun-{id}");
        let mut hosts = vec![domain.clone()];
        if wildcard {
            hosts.push(format!("*.{domain}"));
        }
        let route = json!({"@id":id,"match":[{"host":hosts}],"handle":[{"handler":"reverse_proxy","upstreams":[{"dial":format!("{}:{port}",state.config.gateway.advertised_host)}]}],"terminal":true});
        desired.insert(id, route);
    }
    for route in existing {
        let Some(id) = route
            .get("@id")
            .and_then(Value::as_str)
            .filter(|v| v.starts_with("apprun-"))
        else {
            continue;
        };
        let path = format!("{base}/id/{id}");
        match desired.remove(id) {
            Some(next) if next != route => {
                client
                    .patch(path)
                    .json(&next)
                    .send()
                    .await?
                    .error_for_status()?;
            }
            Some(_) => {}
            None => {
                client.delete(path).send().await?.error_for_status()?;
            }
        }
    }
    for (_, route) in desired {
        client
            .post(&url)
            .json(&route)
            .send()
            .await?
            .error_for_status()?;
    }
    Ok(())
}
pub fn spawn(state: SharedState) {
    if state.config.gateway.proxy_mode != "managed_caddy" {
        return;
    }
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(10));
        loop {
            timer.tick().await;
            if let Err(e) = reconcile(&state).await {
                tracing::warn!("Managed proxy reconciliation: {}", e);
            }
        }
    });
}
