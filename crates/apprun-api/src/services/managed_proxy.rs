use crate::app_state::SharedState;
use anyhow::{anyhow, Context, Result};
use futures_util::{stream, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

/// How often local routes are compared with what was last sent.
const CHANGE_CHECK: Duration = Duration::from_secs(2);
/// How often Caddy itself is checked when nothing changed here.
const FULL_CHECK: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Sync {
    running: tokio::sync::Mutex<()>,
    last: StdMutex<LastSync>,
    domains: StdMutex<HashMap<String, Reach>>,
}
#[derive(Default, Clone, Serialize)]
pub struct LastSync {
    /// Unix time of the last sync that reached Caddy.
    pub succeeded_at: Option<i64>,
    pub error: Option<String>,
}
/// Whether a domain, asked for like a visitor would, leads to its app.
#[derive(Clone, Serialize, PartialEq, Debug)]
pub struct Reach {
    pub status: &'static str,
    pub message: Option<String>,
}
impl Sync {
    pub fn last(&self) -> LastSync {
        self.last.lock().unwrap().clone()
    }
    pub fn domains(&self) -> HashMap<String, Reach> {
        self.domains.lock().unwrap().clone()
    }
}
pub fn active(state: &SharedState) -> bool {
    state.config.gateway.proxy_mode == "managed_caddy"
}

#[derive(Clone, PartialEq, sqlx::FromRow)]
struct Route {
    id: String,
    domain: String,
    process: String,
    port: i64,
    wildcard: bool,
}
/// Routes Caddy should have: domains of web processes that aren't stopped.
async fn wanted(state: &SharedState) -> Result<Vec<Route>> {
    Ok(sqlx::query_as("SELECT d.id,d.domain,p.id AS process,r.port,d.wildcard FROM domains d JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id) JOIN port_reservations r ON r.process_id=p.id WHERE p.enabled=1 ORDER BY d.domain")
        .fetch_all(&state.db).await?)
}

/// Reconcile only routes bearing AppRun's stable route IDs, using Caddy's
/// private admin endpoint. The rest of the configured server is left intact.
async fn reconcile(state: &SharedState, routes: Vec<Route>) -> Result<()> {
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
        .await
        .map_err(|_| anyhow!("Can't reach Caddy at {base}"))?
        .error_for_status()
        .with_context(|| format!("Caddy has no HTTP server named {server}. Set APPRUN_CADDY_SERVER"))?
        .json::<Option<Vec<Value>>>()
        .await
        .context("Caddy sent routes AppRun can't read")?
        .unwrap_or_default();
    let mut desired = std::collections::HashMap::new();
    for Route { id, domain, port, wildcard, .. } in routes {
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
/// Runs one full sync, then checks each domain in the background.
pub async fn sync(state: &SharedState) -> Result<()> {
    let _running = state.managed_proxy.running.lock().await;
    let result = match wanted(state).await {
        Ok(routes) => reconcile(state, routes).await,
        Err(e) => Err(e),
    };
    let mut last = state.managed_proxy.last.lock().unwrap();
    match &result {
        Ok(()) => {
            last.succeeded_at = Some(chrono::Utc::now().timestamp());
            last.error = None;
        }
        Err(e) => last.error = Some(e.to_string()),
    }
    result
}

fn reach(status: &'static str, message: &str) -> Reach {
    Reach { status, message: (!message.is_empty()).then(|| message.into()) }
}

/// Asks for a domain over HTTPS, then HTTP, and looks for AppRun's own answer.
async fn probe(client: &reqwest::Client, domain: &str, process: &str) -> Reach {
    let expected = super::gateway::check_answer(process);
    let mut answered = false;
    for scheme in ["https", "http"] {
        let url = format!("{scheme}://{domain}{}", super::gateway::CHECK_PATH);
        let Ok(response) = client.get(url).send().await else { continue };
        answered = true;
        // The answer is 32 characters. Don't read a page from another site.
        if response.status().is_success() && response.content_length() == Some(expected.len() as u64)
            && response.text().await.is_ok_and(|v| v == expected)
        {
            return if scheme == "https" {
                reach("connected", "")
            } else {
                reach("connected", "Works over HTTP. HTTPS isn't ready yet.")
            };
        }
    }
    if answered {
        reach("error", "The domain answers, but from somewhere else. Point its DNS at this Caddy server.")
    } else {
        reach("error", "The domain can't be reached. Check its DNS and that ports 80 and 443 are open.")
    }
}
async fn check_domains(state: &SharedState) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let healthy: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT DISTINCT r.process_id FROM replicas r JOIN processes p ON p.id=r.process_id WHERE r.status='healthy' AND r.release_id=p.active_release_id",
    ).fetch_all(&state.db).await?.into_iter().collect();
    let found = stream::iter(wanted(state).await?)
        .map(|route| {
            let (client, healthy) = (&client, &healthy);
            async move {
                let mut result = probe(client, &route.domain, &route.process).await;
                if result.status == "connected" && !healthy.contains(&route.process) {
                    result = reach("error", "The domain reaches AppRun, but the app has no healthy replica.");
                }
                (route.domain, result)
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    *state.managed_proxy.domains.lock().unwrap() = found;
    Ok(())
}

/// Syncs within seconds of a change here, and once a minute regardless.
pub fn spawn(state: SharedState) {
    if !active(&state) {
        return;
    }
    let checker = state.clone();
    tokio::spawn(async move {
        loop {
            // After the first sync, and then as often as Caddy is checked.
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Err(e) = check_domains(&checker).await {
                tracing::warn!("Domain check: {e}");
            }
            tokio::time::sleep(FULL_CHECK).await;
        }
    });
    tokio::spawn(async move {
        let mut seen: Option<Vec<Route>> = None;
        let mut checked: Option<Instant> = None;
        let mut logged = None;
        loop {
            match wanted(&state).await {
                Ok(current) => {
                    let due = checked.is_none_or(|at| at.elapsed() >= FULL_CHECK);
                    if due || seen.as_ref() != Some(&current) {
                        checked = Some(Instant::now());
                        // Log a problem once, not every minute.
                        let problem = sync(&state).await.err().map(|e| e.to_string());
                        // After a failure, try again on the next round.
                        seen = problem.is_none().then_some(current);
                        if problem != logged {
                            match &problem {
                                Some(e) => tracing::warn!("Caddy sync: {e}"),
                                None => tracing::info!("Caddy sync recovered"),
                            }
                            logged = problem;
                        }
                    }
                }
                Err(e) => tracing::error!("Caddy route list: {e}"),
            }
            tokio::time::sleep(CHANGE_CHECK).await;
        }
    });
}
