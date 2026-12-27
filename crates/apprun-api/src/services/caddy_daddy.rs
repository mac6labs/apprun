//! Keeps caddy.daddy's hosts in step with AppRun's domains, through its HTTP
//! API. The two may run on different machines: caddy.daddy forwards every
//! domain to one address, AppRun's shared ingress port.
use crate::app_state::SharedState;
use anyhow::{anyhow, Result};
use apprun_core::crypto;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

const URL: &str = "caddy_daddy_url";
const KEY: &str = "caddy_daddy_key";
const UPSTREAM: &str = "caddy_daddy_upstream";
const DNS: &str = "caddy_daddy_dns";
/// How often local domains are compared with what was last sent.
const CHANGE_CHECK: Duration = Duration::from_secs(2);
/// How often caddy.daddy itself is checked when nothing changed here.
const FULL_CHECK: Duration = Duration::from_secs(60);
/// How long before a DNS record that couldn't be made is tried again.
const DNS_RETRY_SECONDS: i64 = 600;

#[derive(Default)]
pub struct Sync {
    running: tokio::sync::Mutex<()>,
    wake: tokio::sync::Notify,
    last: StdMutex<LastSync>,
    /// This caddy.daddy predates the option to leave DNS out of its list.
    no_skip_dns: std::sync::atomic::AtomicBool,
}

#[derive(Default, Clone, Serialize)]
pub struct LastSync {
    /// Unix time of the last sync that reached caddy.daddy.
    pub succeeded_at: Option<i64>,
    pub error: Option<String>,
}

impl Sync {
    pub fn last(&self) -> LastSync {
        self.last.lock().unwrap().clone()
    }
    pub fn wake(&self) {
        self.wake.notify_one();
    }
}

#[derive(Clone, PartialEq)]
pub struct Connection {
    pub url: String,
    pub key: String,
    pub upstream: String,
    /// Also create and remove Route53 records.
    pub dns: bool,
}

/// Accepts the address of the caddy.daddy admin site, with or without the API path.
pub fn normalize_url(input: &str) -> Result<String> {
    let text = input.trim().trim_end_matches('/');
    let text = text.strip_suffix("/api/v1/rpc").unwrap_or(text);
    let url = reqwest::Url::parse(text)
        .map_err(|_| anyhow!("Enter a full address such as https://admin.example.com"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(anyhow!(
            "Enter a full address such as https://admin.example.com"
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// The address caddy.daddy forwards to: host:port, always over plain HTTP.
pub fn normalize_upstream(input: &str) -> Result<String> {
    let text = input.trim().trim_end_matches('/').to_lowercase();
    let text = text.strip_prefix("http://").unwrap_or(&text);
    let valid = text.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_[]:".contains(c))
            && (!host.contains(':') || (host.starts_with('[') && host.ends_with(']')))
            && port.parse::<u16>().is_ok_and(|p| p > 0)
    });
    if !valid {
        return Err(anyhow!(
            "Enter the address of this server as host:port, such as 10.0.0.5:3080"
        ));
    }
    Ok(text.to_string())
}

async fn setting(state: &SharedState, key: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM settings WHERE key=? AND value<>''")
            .bind(key)
            .fetch_optional(&state.db)
            .await?,
    )
}

pub async fn connection(state: &SharedState) -> Result<Option<Connection>> {
    let (Some(url), Some(key), Some(upstream)) = (
        setting(state, URL).await?,
        setting(state, KEY).await?,
        setting(state, UPSTREAM).await?,
    ) else {
        return Ok(None);
    };
    let key = crypto::decrypt(&key, &state.config.get_secret_key())
        .map_err(|_| anyhow!("The saved API key can't be read. Enter it again in Settings."))?;
    let dns = dns_enabled(state).await?;
    Ok(Some(Connection { url, key, upstream, dns }))
}
pub async fn dns_enabled(state: &SharedState) -> Result<bool> {
    Ok(setting(state, DNS).await?.as_deref() == Some("true"))
}

/// URL and upstream, readable even when the key isn't.
pub async fn addresses(state: &SharedState) -> Result<Option<(String, String)>> {
    Ok(setting(state, URL)
        .await?
        .zip(setting(state, UPSTREAM).await?))
}

pub async fn save(state: &SharedState, connection: &Connection) -> Result<()> {
    let key = crypto::encrypt(&connection.key, &state.config.get_secret_key())?;
    let mut tx = state.db.begin().await?;
    for (name, value) in [
        (URL, &connection.url),
        (KEY, &key),
        (UPSTREAM, &connection.upstream),
        (DNS, &connection.dns.to_string()),
    ] {
        sqlx::query("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
            .bind(name).bind(value).execute(&mut *tx).await?;
    }
    // Settings may have been fixed there, so try refused records again now.
    sqlx::query("UPDATE caddy_daddy_routes SET dns=NULL,dns_message=NULL WHERE dns='error'").execute(&mut *tx).await?;
    tx.commit().await?;
    state.caddy_daddy.no_skip_dns.store(false, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

/// Stops syncing. Hosts in caddy.daddy stay, and AppRun still remembers which
/// ones it created in case it is connected again.
pub async fn disconnect(state: &SharedState) -> Result<()> {
    let _running = state.caddy_daddy.running.lock().await;
    sqlx::query("DELETE FROM settings WHERE key IN (?,?,?,?)")
        .bind(URL)
        .bind(KEY)
        .bind(UPSTREAM)
        .bind(DNS)
        .execute(&state.db)
        .await?;
    *state.caddy_daddy.last.lock().unwrap() = LastSync::default();
    Ok(())
}

#[derive(Debug)]
pub enum CallError {
    /// caddy.daddy answered and said no, so nothing changed there.
    Refused { code: String, message: String },
    /// No usable answer. The change may or may not have been made.
    Unclear(String),
}
impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { message, .. } => f.write_str(message),
            Self::Unclear(message) => f.write_str(message),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteHost {
    domain: String,
    #[serde(rename = "type")]
    kind: String,
    enabled: bool,
    #[serde(default)]
    upstreams: Vec<String>,
    #[serde(default)]
    health: String,
    #[serde(default)]
    certificate: String,
}
impl RemoteHost {
    fn forwards_to(&self, upstream: &str) -> bool {
        self.enabled && self.kind == "proxy" && self.upstreams == [upstream]
    }
}

pub struct Client {
    http: reqwest::Client,
    connection: Connection,
}
impl Client {
    pub fn new(connection: Connection) -> Result<Self> {
        Ok(Self {
            // Redirects are refused: following one would hand the key to another address.
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            connection,
        })
    }
    async fn call(&self, operation: &str, payload: Value, options: Value) -> Result<Value, CallError> {
        let url = &self.connection.url;
        let response = self
            .http
            .post(format!("{url}/api/v1/rpc"))
            .header("API-ACCESS-KEY", &self.connection.key)
            // Changes to DNS wait up to 90 seconds for Route53.
            .timeout(Duration::from_secs(if options["dns"] == true { 120 } else { 30 }))
            .json(&json!({"operation": operation, "payload": payload, "options": options}))
            .send()
            .await
            .map_err(|e| {
                CallError::Unclear(if e.is_timeout() {
                    format!("{url} took too long to answer")
                } else {
                    format!("Can't reach {url}")
                })
            })?;
        let status = response.status();
        if status.is_redirection() {
            return Err(CallError::Unclear(format!(
                "{url} redirects to another address. Use the final address, usually the https:// one."
            )));
        }
        let unexpected = || {
            CallError::Unclear(format!(
                "{url} didn't answer like caddy.daddy (HTTP {})",
                status.as_u16()
            ))
        };
        let mut body: Value = response.json().await.map_err(|_| unexpected())?;
        match body["ok"].as_bool() {
            Some(true) => Ok(body["result"].take()),
            Some(false) => Err(CallError::Refused {
                code: body["error"]["code"].as_str().unwrap_or("").into(),
                message: body["error"]["message"]
                    .as_str()
                    .unwrap_or("caddy.daddy refused the request")
                    .into(),
            }),
            None => Err(unexpected()),
        }
    }
    async fn hosts(&self, no_skip_dns: &std::sync::atomic::AtomicBool) -> Result<HashMap<String, RemoteHost>, CallError> {
        use std::sync::atomic::Ordering::Relaxed;
        // Without this option every check would also query Route53.
        let options = if no_skip_dns.load(Relaxed) { json!({}) } else { json!({"skipDns": true}) };
        let mut answer = self.call("domain.list", json!({}), options).await;
        if matches!(&answer, Err(CallError::Refused { code, message }) if code == "bad_request" && message.contains("skipDns")) {
            no_skip_dns.store(true, Relaxed);
            answer = self.call("domain.list", json!({}), json!({})).await;
        }
        let result = answer?;
        let list: Vec<RemoteHost> = serde_json::from_value(result["domains"].clone())
            .map_err(|_| CallError::Unclear("caddy.daddy sent a list AppRun can't read".into()))?;
        let mut hosts: HashMap<String, RemoteHost> = HashMap::new();
        for host in list {
            // A domain can appear on a disabled host as well as the active one.
            if hosts.get(&host.domain).is_none_or(|known| !known.enabled) {
                hosts.insert(host.domain.clone(), host);
            }
        }
        Ok(hosts)
    }
    pub async fn test(&self) -> Result<(), CallError> {
        self.hosts(&Default::default()).await.map(|_| ())
    }
    /// Sets a host, and its DNS record when asked. A DNS problem doesn't stop
    /// the host from being set: the record may be managed somewhere else.
    async fn set(&self, domain: &str, upstream: &str, dns: bool) -> Result<Option<DnsResult>, CallError> {
        let payload = json!({"domain": domain, "upstream": upstream});
        if !dns {
            self.call("domain.set", payload, json!({})).await?;
            return Ok(None);
        }
        match self.call("domain.set", payload.clone(), json!({"dns": true})).await {
            Ok(result) => Ok(Some(DnsResult::from_answer(&result["dns"]))),
            Err(CallError::Refused { code, message }) if DNS_PROBLEMS.contains(&code.as_str()) => {
                self.call("domain.set", payload, json!({})).await?;
                let message = match code.as_str() {
                    "not_configured" => "Route53 isn't set up in caddy.daddy".into(),
                    "dns_conflict" => format!("{domain} already has a DNS record that points elsewhere"),
                    "no_zone" => format!("No Route53 zone covers {domain}"),
                    _ => message,
                };
                Ok(Some(DnsResult { status: "error", message: Some(message) }))
            }
            Err(e) => Err(e),
        }
    }
}

const DNS_PROBLEMS: [&str; 4] = ["not_configured", "dns_conflict", "no_zone", "route53_error"];

#[derive(Debug, PartialEq)]
struct DnsResult {
    status: &'static str,
    message: Option<String>,
}
impl DnsResult {
    fn from_answer(dns: &Value) -> Self {
        // A record that was already right isn't AppRun's to remove later.
        let status = if dns["action"] == "unchanged" { "existing" } else { "set" };
        let message = (dns["pending"] == true).then(|| "Route53 is still applying the record".into());
        Self { status, message }
    }
}
async fn record_dns(state: &SharedState, domain: &str, dns: Option<DnsResult>) -> Result<()> {
    let Some(dns) = dns else { return Ok(()) };
    sqlx::query("UPDATE caddy_daddy_routes SET dns=?,dns_message=?,dns_checked_at=unixepoch() WHERE domain=?")
        .bind(dns.status).bind(dns.message).bind(domain).execute(&state.db).await?;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Action {
    Create,
    Update,
    /// Already right, and AppRun's.
    Keep,
    /// Already right, but set up by hand.
    External,
    /// AppRun's host, since edited by hand.
    Changed,
    /// Someone else's host.
    Conflict,
}

/// `owned` is the address AppRun last sent, if it created the host.
fn decide(host: Option<&RemoteHost>, owned: Option<&str>, want: &str) -> Action {
    let Some(host) = host else {
        return Action::Create;
    };
    match owned {
        Some(_) if host.forwards_to(want) => Action::Keep,
        None if host.forwards_to(want) => Action::External,
        Some(previous) if host.forwards_to(previous) => Action::Update,
        Some(_) => Action::Changed,
        None => Action::Conflict,
    }
}

async fn wanted(state: &SharedState) -> Result<Vec<(String, bool)>> {
    // Stopped apps stay listed, so settings made in caddy.daddy survive a stop.
    Ok(sqlx::query_as("SELECT d.domain,d.wildcard FROM domains d JOIN processes p ON p.id=COALESCE(d.process_id,d.application_id) JOIN applications a ON a.id=d.application_id JOIN servers s ON s.id=a.server_id WHERE p.kind='http' AND s.is_local=1 ORDER BY d.domain")
        .fetch_all(&state.db).await?)
}

struct Row<'a> {
    domain: &'a str,
    upstream: &'a str,
    owned: bool,
    status: &'a str,
    message: Option<String>,
    host: Option<&'a RemoteHost>,
}
async fn record(state: &SharedState, row: Row<'_>) -> Result<()> {
    sqlx::query("INSERT INTO caddy_daddy_routes(domain,upstream,owned,status,message,health,certificate) VALUES(?,?,?,?,?,?,?) ON CONFLICT(domain) DO UPDATE SET upstream=excluded.upstream,owned=excluded.owned,status=excluded.status,message=excluded.message,health=excluded.health,certificate=excluded.certificate,updated_at=unixepoch()")
        .bind(row.domain).bind(row.upstream).bind(row.owned).bind(row.status).bind(row.message)
        .bind(row.host.map(|h| h.health.as_str())).bind(row.host.map(|h| h.certificate.as_str()))
        .execute(&state.db).await?;
    Ok(())
}

/// Runs one full sync. Does nothing when caddy.daddy isn't connected.
pub async fn sync(state: &SharedState) -> Result<()> {
    let _running = state.caddy_daddy.running.lock().await;
    let result = match connection(state).await {
        Ok(None) => return Ok(()),
        Ok(Some(connection)) => reconcile(state, connection).await,
        Err(e) => Err(e),
    };
    let mut last = state.caddy_daddy.last.lock().unwrap();
    match &result {
        Ok(()) => {
            last.succeeded_at = Some(chrono::Utc::now().timestamp());
            last.error = None;
        }
        Err(e) => last.error = Some(e.to_string()),
    }
    result
}

async fn reconcile(state: &SharedState, connection: Connection) -> Result<()> {
    let want = connection.upstream.clone();
    let want = want.as_str();
    let manage_dns = connection.dns;
    let client = Client::new(connection)?;
    let hosts = client.hosts(&state.caddy_daddy.no_skip_dns).await.map_err(|e| anyhow!("{e}"))?;
    let known: HashMap<String, String> =
        sqlx::query_as("SELECT domain,upstream FROM caddy_daddy_routes WHERE owned=1")
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .collect();

    let settled: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT domain FROM caddy_daddy_routes WHERE dns IN ('set','existing') OR (dns='error' AND dns_checked_at>unixepoch()-?)",
    )
    .bind(DNS_RETRY_SECONDS)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .collect();

    for (domain, wildcard) in wanted(state).await? {
        let domain = domain.as_str();
        let needs_dns = manage_dns && !settled.contains(domain);
        let host = hosts.get(domain);
        let previous = known.get(domain).map(String::as_str);
        let row = |owned, status, message| Row {
            domain,
            upstream: want,
            owned,
            status,
            message,
            host,
        };
        let note = wildcard.then(|| format!("Add *.{domain} in caddy.daddy. Its API doesn't take wildcards."));
        match decide(host, previous, want) {
            Action::Keep => {
                record(state, row(true, "connected", note)).await?;
                if needs_dns {
                    // Setting the same upstream again only adds the record.
                    match client.set(domain, want, true).await {
                        Ok(dns) => record_dns(state, domain, dns).await?,
                        Err(CallError::Refused { message, .. }) => {
                            record_dns(state, domain, Some(DnsResult { status: "error", message: Some(message) })).await?
                        }
                        Err(e) => return Err(anyhow!("{e}")),
                    }
                }
            }
            Action::External => {
                let message = note.or_else(|| Some("Set up in caddy.daddy".into()));
                record(state, row(false, "connected", message)).await?
            }
            Action::Conflict => {
                let message = "caddy.daddy already uses this domain for something else. Remove it there to let AppRun manage it.";
                record(state, row(false, "conflict", Some(message.into()))).await?
            }
            Action::Changed => {
                let message = "This host was changed in caddy.daddy, so AppRun left it alone.";
                let mut row = row(true, "changed", Some(message.into()));
                row.upstream = previous.unwrap_or(want);
                record(state, row).await?
            }
            action @ (Action::Create | Action::Update) => {
                // Claim a new host first. If AppRun stops before the answer
                // arrives, the host is still known to be its own.
                if action == Action::Create {
                    record(state, row(true, "pending", None)).await?;
                }
                match client.set(domain, want, needs_dns).await {
                    Ok(dns) => {
                        record(state, row(true, "connected", note)).await?;
                        record_dns(state, domain, dns).await?;
                    }
                    Err(CallError::Refused { code, message }) => {
                        let mut row = row(previous.is_some(), "error", Some(message.clone()));
                        row.upstream = previous.unwrap_or(want);
                        record(state, row).await?;
                        if code == "unauthorized" {
                            return Err(anyhow!(message));
                        }
                    }
                    Err(e) => return Err(anyhow!("{e}")),
                }
            }
        }
    }

    let gone: Vec<(String, String, bool, Option<String>)> = sqlx::query_as("SELECT domain,upstream,owned,dns FROM caddy_daddy_routes WHERE domain NOT IN (SELECT domain FROM domains)")
        .fetch_all(&state.db).await?;
    for (domain, upstream, owned, dns) in gone {
        // Only a host that AppRun created and nobody has repurposed is removed.
        let ours = owned
            && hosts
                .get(&domain)
                .is_some_and(|h| h.forwards_to(&upstream) || h.forwards_to(want));
        if ours {
            let payload = json!({"domain": domain});
            // Only a record AppRun had created goes with its domain.
            let with_dns = manage_dns && dns.as_deref() == Some("set");
            let options = if with_dns { json!({"dns": true}) } else { json!({}) };
            let mut answer = client.call("domain.remove", payload.clone(), options).await;
            if matches!(&answer, Err(CallError::Refused { code, .. }) if with_dns && DNS_PROBLEMS.contains(&code.as_str())) {
                tracing::warn!("caddy.daddy couldn't remove the DNS record of {domain}");
                answer = client.call("domain.remove", payload, json!({})).await;
            }
            match answer {
                Ok(_) => {}
                Err(e) => return Err(anyhow!("Can't remove {domain}: {e}")),
            }
        }
        sqlx::query("DELETE FROM caddy_daddy_routes WHERE domain=? AND domain NOT IN (SELECT domain FROM domains)")
            .bind(&domain).execute(&state.db).await?;
    }
    Ok(())
}

/// Syncs within seconds of a local change, and once a minute regardless.
/// Watching the domain list catches every way it can change, including
/// deleting an app.
pub fn spawn(state: SharedState) {
    tokio::spawn(async move {
        let mut seen: Option<Vec<(String, bool)>> = None;
        let mut checked: Option<Instant> = None;
        let mut logged = None;
        loop {
            let woken = tokio::select! {
                _ = tokio::time::sleep(CHANGE_CHECK) => false,
                _ = state.caddy_daddy.wake.notified() => true,
            };
            let current = match wanted(&state).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!("caddy.daddy domain list: {}", e);
                    continue;
                }
            };
            let due = checked.is_none_or(|at| at.elapsed() >= FULL_CHECK);
            if !woken && !due && seen.as_ref() == Some(&current) {
                continue;
            }
            seen = Some(current);
            checked = Some(Instant::now());
            // Log a problem once, not every minute.
            let problem = sync(&state).await.err().map(|e| e.to_string());
            if problem != logged {
                match &problem {
                    Some(e) => tracing::warn!("caddy.daddy sync: {}", e),
                    None => tracing::info!("caddy.daddy sync recovered"),
                }
                logged = problem;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(kind: &str, enabled: bool, upstreams: &[&str]) -> RemoteHost {
        RemoteHost {
            domain: "a.example.com".into(),
            kind: kind.into(),
            enabled,
            upstreams: upstreams.iter().map(|v| v.to_string()).collect(),
            health: String::new(),
            certificate: String::new(),
        }
    }

    #[test]
    fn only_changes_hosts_it_owns() {
        let want = "apprun:3080";
        let old = Some("old:3080");
        assert_eq!(decide(None, None, want), Action::Create);
        assert_eq!(decide(None, old, want), Action::Create);
        let ours = host("proxy", true, &[want]);
        assert_eq!(decide(Some(&ours), Some(want), want), Action::Keep);
        assert_eq!(decide(Some(&ours), old, want), Action::Keep);
        assert_eq!(decide(Some(&ours), None, want), Action::External);
        let moved = host("proxy", true, &["old:3080"]);
        assert_eq!(decide(Some(&moved), old, want), Action::Update);
        assert_eq!(decide(Some(&moved), None, want), Action::Conflict);
        for edited in [
            host("proxy", true, &["other:80"]),
            host("proxy", true, &[want, "other:80"]),
            host("proxy", false, &[want]),
            host("redirect", true, &[]),
        ] {
            assert_eq!(decide(Some(&edited), Some(want), want), Action::Changed);
            assert_eq!(decide(Some(&edited), None, want), Action::Conflict);
        }
    }

    #[test]
    fn only_new_records_are_its_own() {
        let status = |v: Value| DnsResult::from_answer(&v).status;
        assert_eq!(status(json!({"action": "created"})), "set");
        assert_eq!(status(json!({"action": "updated"})), "set");
        assert_eq!(status(json!({"action": "unchanged"})), "existing");
        assert!(DnsResult::from_answer(&json!({"action": "created", "pending": true})).message.is_some());
    }

    #[test]
    fn cleans_up_addresses() {
        for input in [
            "https://admin.example.com",
            " https://admin.example.com/ ",
            "https://admin.example.com/api/v1/rpc",
        ] {
            assert_eq!(normalize_url(input).unwrap(), "https://admin.example.com");
        }
        for input in ["admin.example.com", "ftp://a.b", "https://u:p@a.b", "https://a.b/?x=1", ""] {
            assert!(normalize_url(input).is_err(), "{input}");
        }
        assert_eq!(normalize_upstream("http://AppRun.lan:3080/").unwrap(), "apprun.lan:3080");
        assert_eq!(normalize_upstream("[::1]:3080").unwrap(), "[::1]:3080");
        for input in ["apprun", "apprun:0", "apprun:99999", "https://a.b:443", "a b:80", "::1:80", ":80"] {
            assert!(normalize_upstream(input).is_err(), "{input}");
        }
    }
}
