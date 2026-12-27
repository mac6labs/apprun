use anyhow::{anyhow, Result};
use apprun_core::config::GatewayConfig;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo},
};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};

#[derive(Clone)]
pub struct Gateway {
    db: SqlitePool,
    pub config: GatewayConfig,
    pub traffic: super::traffic::Traffic,
    management_port: u16,
    pub operations: Arc<Mutex<()>>,
    listeners: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    client: Client<HttpConnector, Body>,
}
impl Gateway {
    pub fn new(db: SqlitePool, config: GatewayConfig, management_port: u16) -> Self {
        let traffic = super::traffic::Traffic::new(db.clone());
        Self {
            db,
            config,
            traffic,
            management_port,
            operations: Arc::new(Mutex::new(())),
            listeners: Arc::new(Mutex::new(HashMap::new())),
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }
    pub async fn restore(&self) -> Result<()> {
        let reservations: Vec<(String, i64)> =
            sqlx::query_as("SELECT process_id, port FROM port_reservations")
                .fetch_all(&self.db)
                .await?;
        for (id, port) in reservations {
            if let Err(e) = self.reserve(&id, Some(port as u16)).await {
                tracing::error!("Cannot restore gateway port {}: {}", port, e);
            }
        }
        Ok(())
    }
    pub async fn reserve(&self, process_id: &str, requested: Option<u16>) -> Result<u16> {
        let mut listeners = self.listeners.lock().await;
        let server: String = sqlx::query_scalar("SELECT a.server_id FROM processes p JOIN applications a ON a.id=p.application_id JOIN servers s ON s.id=a.server_id WHERE p.id=? AND p.kind='http' AND s.is_local=1").bind(process_id).fetch_optional(&self.db).await?.ok_or_else(|| anyhow!("Gateway requires a local HTTP process"))?;
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT port FROM port_reservations WHERE process_id=?")
                .bind(process_id)
                .fetch_optional(&self.db)
                .await?;
        if let Some(port) = existing {
            if requested.is_some_and(|p| p as i64 != port) {
                return Err(anyhow!("Release the existing reservation first"));
            }
            if listeners.contains_key(process_id) {
                return Ok(port as u16);
            }
        }
        let requested = existing.map(|v| v as u16).or(requested);
        let start = requested.unwrap_or(self.config.range_start);
        let end = requested.unwrap_or(self.config.range_end);
        for port in start..=end {
            if port == 0 || port == self.management_port {
                continue;
            }
            let listener = match TcpListener::bind((self.config.bind.as_str(), port)).await {
                Ok(v) => v,
                Err(_) => continue,
            };
            if existing.is_none() {
                let result=sqlx::query("INSERT OR IGNORE INTO port_reservations(process_id,server_id,port) VALUES(?,?,?)").bind(process_id).bind(&server).bind(port as i64).execute(&self.db).await?;
                if result.rows_affected() == 0 {
                    continue;
                }
            }
            let state = Arc::new(ListenerState {
                gateway: self.clone(),
                process: process_id.into(),
                next: AtomicUsize::new(0),
            });
            let task = tokio::spawn(async move {
                if let Err(e) =
                    axum::serve(listener, Router::new().fallback(proxy).with_state(state)).await
                {
                    tracing::error!("Gateway listener failed: {}", e);
                }
            });
            listeners.insert(process_id.into(), task);
            return Ok(port);
        }
        match requested {
            Some(port) => Err(anyhow!("Gateway port {port} is unavailable or reserved")),
            None => Err(anyhow!("No available gateway port")),
        }
    }
    pub async fn release(&self, process_id: &str) -> Result<()> {
        let mut listeners = self.listeners.lock().await;
        sqlx::query("DELETE FROM port_reservations WHERE process_id=?")
            .bind(process_id)
            .execute(&self.db)
            .await?;
        if let Some(task) = listeners.remove(process_id) {
            task.abort();
        }
        Ok(())
    }
}
impl Gateway {
    /// Opens the port shared by every app. An external proxy on any host can
    /// forward all domains here, instead of needing one open port per app.
    pub async fn listen_ingress(&self) {
        let port = self.config.ingress_port;
        if port == 0 {
            return;
        }
        let listener = match TcpListener::bind((self.config.bind.as_str(), port)).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("Shared app port {} is unavailable: {}", port, e);
                return;
            }
        };
        let state = Arc::new(Ingress {
            gateway: self.clone(),
            targets: Default::default(),
        });
        tokio::spawn(async move {
            if let Err(e) =
                axum::serve(listener, Router::new().fallback(ingress).with_state(state)).await
            {
                tracing::error!("Shared app port failed: {}", e);
            }
        });
    }
}
struct Ingress {
    gateway: Gateway,
    /// Keeps each app's round-robin position between requests.
    targets: std::sync::Mutex<HashMap<String, Arc<ListenerState>>>,
}
fn request_host(req: &Request) -> String {
    req.headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_lowercase()
}
async fn ingress(State(state): State<Arc<Ingress>>, req: Request) -> Response {
    let host = request_host(&req);
    // An exact domain wins, then the most specific wildcard.
    let process: Option<String> = match sqlx::query_scalar("SELECT p.id FROM domains d JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id) WHERE p.kind='http' AND (d.domain=?1 OR (d.wildcard=1 AND substr(?1,-length(d.domain)-1)='.'||d.domain)) ORDER BY d.domain=?1 DESC,length(d.domain) DESC LIMIT 1")
        .bind(&host).fetch_optional(&state.gateway.db).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("Ingress lookup: {}", e);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let Some(process) = process else {
        return (StatusCode::NOT_FOUND, "No app uses this domain").into_response();
    };
    let target = state
        .targets
        .lock()
        .unwrap()
        .entry(process.clone())
        .or_insert_with(|| {
            Arc::new(ListenerState {
                gateway: state.gateway.clone(),
                process,
                next: AtomicUsize::new(0),
            })
        })
        .clone();
    proxy(State(target), req).await
}
struct ListenerState {
    gateway: Gateway,
    process: String,
    next: AtomicUsize,
}
fn strip_headers(headers: &mut HeaderMap, upgrade: bool) {
    let fields: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(',').map(|h| h.trim().to_owned()))
        .collect();
    for field in fields {
        if !(upgrade && field.eq_ignore_ascii_case("upgrade")) {
            headers.remove(field.as_str());
        }
    }
    for field in [
        "proxy-authorization",
        "proxy-authenticate",
        "keep-alive",
        "te",
        "trailer",
        "transfer-encoding",
    ] {
        headers.remove(field);
    }
    if !upgrade {
        headers.remove(header::CONNECTION);
        headers.remove(header::UPGRADE);
    }
}
/// Answered by AppRun itself, so it can tell whether a domain really leads here.
pub const CHECK_PATH: &str = "/.well-known/apprun-check";
pub fn check_answer(process: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(format!("apprun-check:{process}"))[..16])
}

async fn proxy(State(state): State<Arc<ListenerState>>, req: Request) -> Response {
    if req.uri().path() == CHECK_PATH {
        return check_answer(&state.process).into_response();
    }
    let start = std::time::Instant::now();
    let host = request_host(&req);
    let method = req.method().to_string();
    let response = forward(&state, req).await;
    state.gateway.traffic.record(super::traffic::Sample {
        process: state.process.clone(),
        host,
        method,
        status: response.status().as_u16(),
        duration_ms: start.elapsed().as_millis() as i64,
        timestamp: chrono::Utc::now().timestamp(),
    });
    response
}
async fn forward(state: &ListenerState, mut req: Request) -> Response {
    let addresses:Vec<String>=match sqlx::query_scalar("SELECT r.address FROM replicas r JOIN processes p ON p.id=r.process_id WHERE p.id=? AND p.enabled=1 AND r.release_id=p.active_release_id AND r.status='healthy' AND r.address IS NOT NULL ORDER BY r.id").bind(&state.process).fetch_all(&state.gateway.db).await { Ok(v)=>v,Err(e)=>{tracing::error!("Gateway lookup: {}",e);return StatusCode::SERVICE_UNAVAILABLE.into_response();} };
    if addresses.is_empty() {
        return (StatusCode::SERVICE_UNAVAILABLE, "No healthy replicas").into_response();
    }
    let address = &addresses[state.next.fetch_add(1, Ordering::Relaxed) % addresses.len()];
    let path = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or("/");
    let uri = match format!("http://{address}{path}").parse() {
        Ok(v) => v,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let upgrade = req.headers().contains_key(header::UPGRADE);
    let client_upgrade = if upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };
    let host = req.headers().get(header::HOST).cloned();
    strip_headers(req.headers_mut(), upgrade);
    if let Some(host) = host {
        req.headers_mut().insert("x-forwarded-host", host);
    }
    // Forwarded metadata supplied by the caller is untrusted at this hop.
    req.headers_mut().remove("x-forwarded-for");
    req.headers_mut().remove("forwarded");
    *req.uri_mut() = uri;
    let mut res = match tokio::time::timeout(
        Duration::from_secs(60),
        state.gateway.client.request(req),
    )
    .await
    {
        Ok(Ok(v)) => v,
        _ => return StatusCode::BAD_GATEWAY.into_response(),
    };
    if res.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(inbound) = client_upgrade {
            let outbound = hyper::upgrade::on(&mut res);
            tokio::spawn(async move {
                if let (Ok(a), Ok(b)) = tokio::join!(inbound, outbound) {
                    let _ =
                        tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b))
                            .await;
                }
            });
        }
    }
    let upgraded = res.status() == StatusCode::SWITCHING_PROTOCOLS;
    strip_headers(res.headers_mut(), upgraded);
    res.map(Body::new)
}
