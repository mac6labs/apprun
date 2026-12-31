use super::route_table::{Route, Routes, Target};
use crate::middleware::client_ip::TrustedProxies;
use anyhow::{anyhow, Result};
use apprun_core::config::GatewayConfig;
use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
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
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};

#[derive(Clone)]
pub struct Gateway {
    db: SqlitePool,
    pub config: GatewayConfig,
    pub traffic: super::traffic::Traffic,
    pub routes: Routes,
    management_port: u16,
    trusted_proxies: TrustedProxies,
    pub operations: Arc<Mutex<()>>,
    listeners: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    client: Client<HttpConnector, Body>,
}
impl Gateway {
    pub fn new(db: SqlitePool, config: GatewayConfig, management_port: u16, trusted_proxies: TrustedProxies) -> Self {
        let traffic = super::traffic::Traffic::new(db.clone());
        let routes = Routes::new(db.clone());
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        Self {
            db,
            config,
            traffic,
            routes,
            management_port,
            trusted_proxies,
            operations: Arc::new(Mutex::new(())),
            listeners: Arc::new(Mutex::new(HashMap::new())),
            client: Client::builder(TokioExecutor::new()).build(connector),
        }
    }
    pub async fn restore(&self) -> Result<()> {
        self.routes.watch().await?;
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
            });
            let task = tokio::spawn(async move {
                if let Err(e) =
                    axum::serve(listener, Router::new().fallback(proxy).with_state(state).into_make_service_with_connect_info::<SocketAddr>()).tcp_nodelay(true).await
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
        let state = self.clone();
        tokio::spawn(async move {
            if let Err(e) =
                axum::serve(listener, Router::new().fallback(ingress).with_state(state).into_make_service_with_connect_info::<SocketAddr>()).tcp_nodelay(true).await
            {
                tracing::error!("Shared app port failed: {}", e);
            }
        });
    }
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
async fn ingress(State(gateway): State<Gateway>, req: Request) -> Response {
    match gateway.routes.for_host(&request_host(&req)) {
        Some(route) => serve(&gateway, route, req).await,
        None => (StatusCode::NOT_FOUND, "No app uses this domain").into_response(),
    }
}
struct ListenerState {
    gateway: Gateway,
    process: String,
}
/// A process's own port.
async fn proxy(State(state): State<Arc<ListenerState>>, req: Request) -> Response {
    match state.gateway.routes.for_process(&state.process, &request_host(&req)) {
        Some(route) => serve(&state.gateway, route, req).await,
        None => (StatusCode::SERVICE_UNAVAILABLE, "No healthy replicas").into_response(),
    }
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

async fn serve(gateway: &Gateway, route: Route, req: Request) -> Response {
    if req.uri().path() == CHECK_PATH {
        return check_answer(&route.site.process).into_response();
    }
    let start = std::time::Instant::now();
    let method = req.method().to_string();
    let response = forward(gateway, &route.target, req).await;
    gateway.traffic.record(super::traffic::Sample {
        site: route.site,
        method,
        status: response.status().as_u16(),
        duration_ms: start.elapsed().as_millis() as i64,
        timestamp: chrono::Utc::now().timestamp(),
    });
    response
}
async fn forward(gateway: &Gateway, target: &Target, mut req: Request) -> Response {
    let Some(address) = target.address() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "No healthy replicas").into_response();
    };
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
    // Only the address worked out here is passed on, never what a visitor claims.
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0);
    let client = gateway.trusted_proxies.client(peer, req.headers()).to_string();
    if let Ok(client) = HeaderValue::from_str(&client) {
        req.headers_mut().insert("x-forwarded-for", client.clone());
        req.headers_mut().insert("x-real-ip", client);
    }
    req.headers_mut().remove("forwarded");
    *req.uri_mut() = uri;
    let mut res = match tokio::time::timeout(
        Duration::from_secs(60),
        gateway.client.request(req),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the shared port in front of an app that repeats the headers it got.
    async fn sent_to_app(trusted: &str, headers: &[(&str, &str)]) -> HashMap<String, String> {
        let app = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = app.local_addr().unwrap().to_string();
        let echo = |headers: HeaderMap| async move {
            axum::Json(headers.iter().map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_string())).collect::<HashMap<_, _>>())
        };
        tokio::spawn(async move { axum::serve(app, Router::new().fallback(echo)).await });

        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        for sql in [
            "CREATE TABLE applications(id TEXT, server_id TEXT)",
            "INSERT INTO applications VALUES('app', 's')",
            "CREATE TABLE domains(domain TEXT, wildcard INTEGER, process_id TEXT, application_id TEXT)",
            "CREATE TABLE processes(id TEXT, application_id TEXT, kind TEXT, enabled INTEGER, active_release_id TEXT)",
            "CREATE TABLE replicas(id TEXT, process_id TEXT, release_id TEXT, status TEXT, address TEXT)",
            "INSERT INTO domains VALUES('app.example.com', 0, 'web', 'app')",
            "INSERT INTO processes VALUES('web', 'app', 'http', 1, 'r1')",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
        }
        sqlx::query("INSERT INTO replicas VALUES('one', 'web', 'r1', 'healthy', ?)").bind(address).execute(&db).await.unwrap();

        let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let config = GatewayConfig { ingress_port: port, ..Default::default() };
        let gateway = Gateway::new(db, config, 3001, TrustedProxies::parse(trusted).unwrap());
        gateway.routes.refresh().await.unwrap();
        gateway.listen_ingress().await;
        let mut request = reqwest::Client::builder().no_proxy().build().unwrap()
            .get(format!("http://127.0.0.1:{port}/")).header("host", "app.example.com");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    #[tokio::test]
    async fn apps_get_the_visitors_address() {
        let got = sent_to_app("", &[
            ("x-forwarded-for", "9.9.9.9, 203.0.113.9"),
            ("x-real-ip", "9.9.9.9"),
            ("forwarded", "for=9.9.9.9"),
            ("x-forwarded-proto", "https"),
        ]).await;
        assert_eq!(got["x-forwarded-for"], "203.0.113.9");
        assert_eq!(got["x-real-ip"], "203.0.113.9");
        assert_eq!(got["x-forwarded-proto"], "https");
        assert_eq!(got["x-forwarded-host"], "app.example.com");
        assert!(!got.contains_key("forwarded"));

        let got = sent_to_app("192.0.2.0/24", &[("x-forwarded-for", "203.0.113.9, 192.0.2.4")]).await;
        assert_eq!(got["x-forwarded-for"], "203.0.113.9");

        let got = sent_to_app("", &[]).await;
        assert_eq!(got["x-forwarded-for"], "127.0.0.1");
    }
}
