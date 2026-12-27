//! Connection to GitHub through a GitHub App the administrator creates from
//! AppRun. The app can only read the repositories it is installed on, and its
//! access tokens expire after an hour.
use crate::app_state::SharedState;
use crate::services::webhook::{github_repository, WebhookPayload};
use anyhow::{anyhow, bail, Result};
use apprun_core::crypto;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const APP: &str = "github_app";
const PENDING: &str = "github_app_pending";
/// How long the setup page on GitHub may take.
const SETUP_SECONDS: i64 = 3600;
const POLL: Duration = Duration::from_secs(60);
/// How often to check when GitHub sends pushes itself. This finds the ones
/// that never arrived, because AppRun was down or GitHub couldn't reach it.
const BACKUP_POLL: Duration = Duration::from_secs(300);

/// GitHub, or a GitHub Enterprise Server set in the environment.
static WEB: LazyLock<String> = LazyLock::new(|| {
    std::env::var("APPRUN_GITHUB_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "https://github.com".into())
});
static API: LazyLock<String> = LazyLock::new(|| {
    if *WEB == "https://github.com" {
        "https://api.github.com".into()
    } else {
        format!("{}/api/v3", *WEB)
    }
});
static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("AppRun")
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client")
});
#[derive(Default)]
struct Cache {
    tokens: HashMap<i64, (String, Instant)>,
    installations: HashMap<String, (Option<i64>, Instant)>,
}
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

pub fn web_url() -> &'static str {
    &WEB
}
pub fn forget() {
    *CACHE.lock().unwrap() = Cache::default();
}

#[derive(Clone, Serialize, Deserialize)]
pub struct App {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub owner: String,
    pem: String,
    pub webhook_secret: String,
    /// Whether GitHub can send pushes here. If not, AppRun checks for them.
    pub webhook: bool,
}
impl App {
    pub fn install_url(&self) -> String {
        format!("{}/apps/{}/installations/new", *WEB, self.slug)
    }
    fn jwt(&self) -> Result<String> {
        let now = chrono::Utc::now().timestamp();
        let claims = json!({"iat": now - 60, "exp": now + 540, "iss": self.id.to_string()});
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(self.pem.as_bytes())?;
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        Ok(jsonwebtoken::encode(&header, &claims, &key)?)
    }
    async fn token(&self, installation: i64) -> Result<String> {
        if let Some((token, until)) = CACHE.lock().unwrap().tokens.get(&installation) {
            if *until > Instant::now() {
                return Ok(token.clone());
            }
        }
        let url = format!("{}/app/installations/{installation}/access_tokens", *API);
        let body = read(HTTP.post(url).bearer_auth(self.jwt()?)).await?;
        let token = body["token"]
            .as_str()
            .ok_or_else(|| anyhow!("GitHub didn't return an access token"))?
            .to_owned();
        // Tokens last an hour. Renew early so one never expires mid-clone.
        let until = Instant::now() + Duration::from_secs(45 * 60);
        CACHE.lock().unwrap().tokens.insert(installation, (token.clone(), until));
        Ok(token)
    }
    /// The installation that covers a repository, if there is one.
    pub async fn installation(&self, repository: &str) -> Result<Option<i64>> {
        if let Some((found, until)) = CACHE.lock().unwrap().installations.get(repository) {
            if *until > Instant::now() {
                return Ok(*found);
            }
        }
        let url = format!("{}/repos/{repository}/installation", *API);
        let found = match read(HTTP.get(url).bearer_auth(self.jwt()?)).await {
            Ok(body) => body["id"].as_i64(),
            Err(e) if e.downcast_ref::<Missing>().is_some() => None,
            Err(e) => return Err(e),
        };
        let until = Instant::now() + Duration::from_secs(if found.is_some() { 600 } else { 30 });
        CACHE.lock().unwrap().installations.insert(repository.into(), (found, until));
        Ok(found)
    }
}

#[derive(Debug)]
struct Missing;
impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitHub can't find that, or AppRun has no access to it")
    }
}
impl std::error::Error for Missing {}

async fn read(request: reqwest::RequestBuilder) -> Result<Value> {
    let response = request
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|_| anyhow!("GitHub can't be reached"))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(Missing.into());
    }
    let limited = response.headers().get("x-ratelimit-remaining").is_some_and(|v| v == "0");
    let body: Value = response.json().await.unwrap_or_default();
    if !status.is_success() {
        if limited {
            bail!("GitHub's request limit was reached. Try again later.");
        }
        let detail = body["message"].as_str().unwrap_or("no details");
        bail!("GitHub answered {}: {detail}", status.as_u16());
    }
    Ok(body)
}

async fn setting(db: &SqlitePool, key: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT value FROM settings WHERE key=? AND value<>''")
        .bind(key).fetch_optional(db).await?)
}
async fn save_setting(db: &SqlitePool, key: &str, value: &str) -> Result<()> {
    sqlx::query("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
        .bind(key).bind(value).execute(db).await?;
    Ok(())
}

pub async fn load(db: &SqlitePool, secret: &[u8; 32]) -> Result<Option<App>> {
    let Some(saved) = setting(db, APP).await? else { return Ok(None) };
    let text = crypto::decrypt(&saved, secret)
        .map_err(|_| anyhow!("The saved GitHub connection can't be read. Connect again in Settings."))?;
    Ok(Some(serde_json::from_str(&text)?))
}

/// GitHub only accepts webhook addresses on the public internet.
pub fn is_public(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)) else {
        return false;
    };
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v) => !(v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified()),
            std::net::IpAddr::V6(v) => !(v.is_loopback() || v.is_unspecified() || (v.segments()[0] & 0xfe00) == 0xfc00),
        };
    }
    host.contains('.') && ![".localhost", ".local", ".internal", ".lan", ".test"].iter().any(|v| host.ends_with(v))
}

/// Starts setup: what the browser posts to GitHub, which then shows a page
/// where the administrator creates the app.
pub async fn begin(state: &SharedState, origin: &str, organization: &str) -> Result<Value> {
    let parsed = reqwest::Url::parse(origin).map_err(|_| anyhow!("Invalid console address"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("Invalid console address");
    }
    let origin = parsed.origin().ascii_serialization();
    let organization = organization.trim();
    if !organization.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("Enter the organization's name as it appears in its GitHub address");
    }
    let public = state.config.server.public_url.trim_end_matches('/');
    let webhook = is_public(public);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let hook = if webhook {
        json!({"url": format!("{public}/api/v1/webhooks/github-app"), "active": true})
    } else {
        // GitHub wants an address even when webhooks are off. Nothing is sent to it.
        json!({"url": "https://example.com/", "active": false})
    };
    let manifest = json!({
        "name": format!("AppRun {}", &nonce[..6]),
        "url": origin,
        "hook_attributes": hook,
        "redirect_url": format!("{origin}/github/callback"),
        "setup_url": format!("{origin}/github/installed"),
        "public": false,
        "default_permissions": {"contents": "read", "metadata": "read"},
        "default_events": ["push"],
    });
    let expires = chrono::Utc::now().timestamp() + SETUP_SECONDS;
    save_setting(&state.db, PENDING, &format!("{nonce} {expires} {webhook}")).await?;
    let page = if organization.is_empty() {
        "settings/apps/new".into()
    } else {
        format!("organizations/{organization}/settings/apps/new")
    };
    Ok(json!({"url": format!("{}/{page}?state={nonce}", *WEB), "manifest": manifest.to_string()}))
}

/// Finishes setup with the one-time code GitHub sent back with the browser.
pub async fn finish(state: &SharedState, code: &str, nonce: &str) -> Result<App> {
    let pending = setting(&state.db, PENDING).await?.unwrap_or_default();
    let parts: Vec<&str> = pending.split(' ').collect();
    let valid = matches!(parts[..], [saved, expires, _] if saved == nonce
        && expires.parse::<i64>().is_ok_and(|v| v > chrono::Utc::now().timestamp()));
    if !valid {
        bail!("This GitHub setup has expired. Start again from Settings.");
    }
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("GitHub didn't send a valid code");
    }
    let body = read(HTTP.post(format!("{}/app-manifests/{code}/conversions", *API))).await?;
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
    let app = App {
        id: body["id"].as_i64().ok_or_else(|| anyhow!("GitHub's answer had no app"))?,
        slug: text("slug"),
        name: text("name"),
        owner: body["owner"]["login"].as_str().unwrap_or_default().into(),
        pem: text("pem"),
        webhook_secret: text("webhook_secret"),
        webhook: parts[2] == "true",
    };
    // Proves the key works before it is saved.
    app.jwt()?;
    let encrypted = crypto::encrypt(&serde_json::to_string(&app)?, &state.config.get_secret_key())?;
    save_setting(&state.db, APP, &encrypted).await?;
    sqlx::query("DELETE FROM settings WHERE key=?").bind(PENDING).execute(&state.db).await?;
    forget();
    Ok(app)
}

pub async fn disconnect(db: &SqlitePool) -> Result<()> {
    sqlx::query("DELETE FROM settings WHERE key IN (?,?)").bind(APP).bind(PENDING).execute(db).await?;
    forget();
    Ok(())
}

#[derive(Serialize)]
pub struct Installation {
    pub id: i64,
    pub account: String,
    pub avatar: String,
    /// "all" or "selected"
    pub repositories: String,
    pub url: String,
    pub suspended: bool,
}
pub async fn installations(app: &App) -> Result<Vec<Installation>> {
    let body = read(HTTP.get(format!("{}/app/installations?per_page=100", *API)).bearer_auth(app.jwt()?)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    Ok(body.as_array().into_iter().flatten().filter_map(|v| Some(Installation {
        id: v["id"].as_i64()?,
        account: text(&v["account"]["login"]),
        avatar: text(&v["account"]["avatar_url"]),
        repositories: text(&v["repository_selection"]),
        url: text(&v["html_url"]),
        suspended: !v["suspended_at"].is_null(),
    })).collect())
}

#[derive(Serialize)]
pub struct Repository {
    pub full_name: String,
    pub private: bool,
    pub default_branch: String,
    pub pushed_at: String,
}
/// Every repository the app can read, most recently pushed first.
pub async fn repositories(app: &App) -> Result<Vec<Repository>> {
    let mut found = Vec::new();
    for installation in installations(app).await?.iter().filter(|i| !i.suspended) {
        let token = app.token(installation.id).await?;
        for page in 1..=20 {
            let url = format!("{}/installation/repositories?per_page=100&page={page}", *API);
            let body = read(HTTP.get(url).bearer_auth(&token)).await?;
            let list = body["repositories"].as_array().cloned().unwrap_or_default();
            let count = list.len();
            found.extend(list.into_iter().filter(|v| v["archived"] != true).map(|v| Repository {
                full_name: v["full_name"].as_str().unwrap_or_default().into(),
                private: v["private"] == true,
                default_branch: v["default_branch"].as_str().unwrap_or("main").into(),
                pushed_at: v["pushed_at"].as_str().unwrap_or_default().into(),
            }));
            if count < 100 {
                break;
            }
        }
    }
    found.sort_by(|a, b| b.pushed_at.cmp(&a.pushed_at));
    Ok(found)
}

/// "owner/name", checked because it becomes part of a request path.
fn checked(repository: &str) -> Result<&str> {
    let valid = repository.split('/').count() == 2
        && repository.split('/').all(|part| {
            !part.is_empty() && part != "." && part != ".."
                && part.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        });
    if !valid {
        bail!("Invalid repository name");
    }
    Ok(repository)
}

pub async fn branches(app: &App, repository: &str) -> Result<Vec<String>> {
    let repository = checked(repository)?;
    let installation = app.installation(repository).await?.ok_or(Missing)?;
    let token = app.token(installation).await?;
    let mut names = Vec::new();
    for page in 1..=10 {
        let url = format!("{}/repos/{repository}/branches?per_page=100&page={page}", *API);
        let body = read(HTTP.get(url).bearer_auth(&token)).await?;
        let list = body.as_array().cloned().unwrap_or_default();
        names.extend(list.iter().filter_map(|v| v["name"].as_str().map(str::to_owned)));
        if list.len() < 100 {
            break;
        }
    }
    Ok(names)
}

pub struct Commit {
    pub sha: String,
    pub message: String,
    pub author: Option<String>,
    pub login: Option<String>,
    pub avatar: Option<String>,
}
/// A commit by SHA, or the newest one on a branch. Public repositories work
/// without a connection.
async fn commit(app: Option<&App>, repository: &str, reference: &str) -> Result<Commit> {
    let repository = checked(repository)?;
    let mut url = reqwest::Url::parse(&format!("{}/repos/{repository}/commits", *API))?;
    url.path_segments_mut().map_err(|_| anyhow!("Invalid GitHub address"))?.push(reference);
    let mut request = HTTP.get(url).timeout(Duration::from_secs(8));
    if let Some(app) = app {
        if let Some(installation) = app.installation(repository).await? {
            request = request.bearer_auth(app.token(installation).await?);
        }
    }
    let body = read(request).await?;
    let text = |v: &Value| v.as_str().filter(|v| !v.is_empty()).map(str::to_owned);
    Ok(Commit {
        sha: text(&body["sha"]).ok_or(Missing)?,
        message: text(&body["commit"]["message"]).unwrap_or_default(),
        author: text(&body["commit"]["author"]["name"]),
        login: text(&body["author"]["login"]),
        avatar: text(&body["author"]["avatar_url"]).filter(|v| v.starts_with("https://")),
    })
}

/// A clone address and token for a repository the app can read.
pub async fn access(db: &SqlitePool, secret: &[u8; 32], git_url: &str) -> Result<Option<(String, String)>> {
    let Some(repository) = github_repository(git_url) else { return Ok(None) };
    let Some(app) = load(db, secret).await? else { return Ok(None) };
    let Some(installation) = app.installation(checked(&repository)?).await? else { return Ok(None) };
    Ok(Some((format!("{}/{repository}.git", *WEB), app.token(installation).await?)))
}

/// Adds the author's GitHub account and picture to a deployment.
pub async fn describe_commit(db: SqlitePool, secret: [u8; 32], deployment: String, git_url: String, sha: String) {
    let Some(repository) = github_repository(&git_url) else { return };
    let result = async {
        let app = load(&db, &secret).await?;
        let commit = commit(app.as_ref(), &repository, &sha).await?;
        sqlx::query("UPDATE deployments SET commit_author=COALESCE(?,commit_author),commit_login=?,commit_avatar=? WHERE id=?")
            .bind(commit.author).bind(commit.login).bind(commit.avatar).bind(deployment)
            .execute(&db).await?;
        anyhow::Ok(())
    };
    if let Err(e) = result.await {
        tracing::debug!("Commit details: {e}");
    }
}

/// The last commit AppRun saw pushed for a service, from any source, and when.
async fn last_seen(db: &SqlitePool, application: &str) -> Result<Option<(String, i64)>> {
    Ok(sqlx::query_as("SELECT commit_sha,at FROM (
            SELECT commit_sha,received_at AS at FROM github_pushes WHERE application_id=?1
            UNION ALL SELECT commit_sha,CAST(strftime('%s',delivered_at) AS INTEGER) FROM webhook_deliveries WHERE application_id=?1 AND status='success' AND commit_sha IS NOT NULL
        ) ORDER BY at DESC LIMIT 1")
        .bind(application).fetch_optional(db).await?)
}

/// Queues a deploy for a push, unless that commit is already on its way.
pub async fn queue(db: &SqlitePool, application: &str, source: &str, push: &WebhookPayload) -> Result<bool> {
    if last_seen(db, application).await?.is_some_and(|(sha, _)| sha == push.commit_sha) {
        return Ok(false);
    }
    let mut tx = db.begin().await?;
    sqlx::query("INSERT INTO auto_deploy_pending(application_id,webhook_id,branch,repository_url,commit_sha) VALUES(?,NULL,?,?,?)
        ON CONFLICT(application_id) DO UPDATE SET webhook_id=NULL,branch=excluded.branch,repository_url=excluded.repository_url,commit_sha=excluded.commit_sha,updated_at=unixepoch()")
        .bind(application).bind(&push.branch).bind(&push.repository_url).bind(&push.commit_sha)
        .execute(&mut *tx).await?;
    record(&mut tx, application, source, push, "queued").await?;
    tx.commit().await?;
    Ok(true)
}
async fn record(tx: &mut sqlx::SqliteConnection, application: &str, source: &str, push: &WebhookPayload, status: &str) -> Result<()> {
    sqlx::query("INSERT INTO github_pushes(id,application_id,source,branch,commit_sha,commit_message,author,status) VALUES(?,?,?,?,?,?,?,?)")
        .bind(uuid::Uuid::new_v4().to_string()).bind(application).bind(source).bind(&push.branch)
        .bind(&push.commit_sha).bind(&push.commit_message).bind(&push.author).bind(status)
        .execute(tx).await?;
    Ok(())
}

/// Services that deploy when this repository's branch changes.
pub async fn watching(db: &SqlitePool) -> Result<Vec<(String, String, String)>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id,git_url,git_branch FROM applications WHERE auto_deploy=1 AND git_url IS NOT NULL",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, url, branch)| Some((id, github_repository(&url)?, branch)))
        .collect())
}

/// Whether a branch's newest commit still has to be deployed. `asked` is when
/// GitHub was asked for it.
async fn is_new(db: &SqlitePool, application: &str, head: &WebhookPayload, asked: i64) -> Result<bool> {
    let seen = last_seen(db, application).await?;
    // A push that arrived while we were asking is newer than our answer.
    if seen.as_ref().is_some_and(|(sha, at)| *sha == head.commit_sha || *at >= asked) {
        return Ok(false);
    }
    // Deployed by hand since the last push, or nothing to compare with yet.
    // Remember where the branch is, so a rollback isn't mistaken for a push.
    let since = seen.as_ref().map_or(0, |(_, at)| *at);
    let (deployments, by_hand): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),COALESCE(SUM(commit_sha=? AND CAST(strftime('%s',started_at) AS INTEGER)>=?),0)
         FROM deployments WHERE application_id=? AND commit_sha IS NOT NULL",
    )
    .bind(&head.commit_sha).bind(since).bind(application)
    .fetch_one(db).await?;
    if by_hand > 0 || (deployments == 0 && seen.is_none()) {
        let mut connection = db.acquire().await?;
        record(&mut connection, application, "check", head, "skipped").await?;
        return Ok(false);
    }
    Ok(true)
}

async fn poll(state: &SharedState, checked_at: &mut Option<Instant>) -> Result<()> {
    let Some(app) = load(&state.db, &state.config.get_secret_key()).await? else { return Ok(()) };
    if app.webhook && checked_at.is_some_and(|at| at.elapsed() < BACKUP_POLL) {
        return Ok(());
    }
    // Several services can share one branch. Ask GitHub once for each.
    let mut heads: HashMap<(String, String), (i64, Option<WebhookPayload>)> = HashMap::new();
    for (id, repository, branch) in watching(&state.db).await? {
        if app.installation(checked(&repository)?).await?.is_none() {
            continue;
        }
        let key = (repository.clone(), branch.clone());
        if !heads.contains_key(&key) {
            let asked = chrono::Utc::now().timestamp();
            let head = match commit(Some(&app), &repository, &branch).await {
                Ok(head) => Some(WebhookPayload {
                    branch: branch.clone(),
                    commit_sha: head.sha,
                    commit_message: head.message,
                    author: head.author.unwrap_or_default(),
                    repository_url: format!("{}/{repository}.git", *WEB),
                }),
                Err(e) if e.downcast_ref::<Missing>().is_some() => None,
                Err(e) => return Err(e),
            };
            heads.insert(key.clone(), (asked, head));
        }
        let Some((asked, Some(head))) = heads.get(&key) else { continue };
        if !is_new(&state.db, &id, head, *asked).await? {
            continue;
        }
        if queue(&state.db, &id, "check", head).await? {
            tracing::info!("New commit on {repository} {branch}, deploying {id}");
        }
    }
    *checked_at = Some(Instant::now());
    Ok(())
}

/// Without a public address GitHub can't announce pushes, so look for them.
pub fn spawn(state: SharedState) {
    tokio::spawn(async move {
        let mut logged = None;
        let mut checked_at = None;
        loop {
            tokio::time::sleep(POLL).await;
            let problem = poll(&state, &mut checked_at).await.err().map(|e| e.to_string());
            if problem != logged {
                if let Some(e) = &problem {
                    tracing::warn!("GitHub check: {e}");
                }
                logged = problem;
            }
            let _ = sqlx::query("DELETE FROM github_pushes WHERE received_at<unixepoch()-7776000 AND id NOT IN (SELECT id FROM github_pushes g WHERE g.received_at=(SELECT MAX(received_at) FROM github_pushes WHERE application_id=g.application_id))")
                .execute(&state.db).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finds_missed_pushes_but_leaves_rollbacks_alone() {
        let db = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        apprun_db::run_migrations(&db).await.unwrap();
        sqlx::query("PRAGMA foreign_keys=OFF").execute(&db).await.unwrap();
        let head = |sha: &str| WebhookPayload {
            branch: "main".into(),
            commit_sha: sha.into(),
            commit_message: String::new(),
            author: String::new(),
            repository_url: "https://github.com/a/b.git".into(),
        };
        let deploy = |sha: &'static str, at: i64| {
            sqlx::query("INSERT INTO deployments(id,application_id,server_id,commit_sha,status,image_tag,started_at) VALUES(?,'app','s',?,'running','t',strftime('%Y-%m-%dT%H:%M:%S.123456789+00:00',?,'unixepoch'))")
                .bind(uuid::Uuid::new_v4().to_string()).bind(sha).bind(at).execute(&db)
        };
        let now = chrono::Utc::now().timestamp();
        // Nothing deployed yet: wait for the first deploy.
        assert!(!is_new(&db, "app", &head("a"), now + 5).await.unwrap());
        sqlx::query("UPDATE github_pushes SET received_at=?").bind(now - 100).execute(&db).await.unwrap();
        deploy("a", now - 90).await.unwrap();
        assert!(!is_new(&db, "app", &head("a"), now).await.unwrap());
        // A push that never arrived.
        assert!(is_new(&db, "app", &head("b"), now).await.unwrap());
        // Deployed by hand, then rolled back before the check ran.
        deploy("b", now - 80).await.unwrap();
        deploy("a", now - 70).await.unwrap();
        assert!(!is_new(&db, "app", &head("b"), now).await.unwrap());
        // The branch was moved back to an older commit.
        sqlx::query("UPDATE github_pushes SET received_at=? WHERE commit_sha='b'").bind(now - 60).execute(&db).await.unwrap();
        assert!(is_new(&db, "app", &head("a"), now).await.unwrap());
        // GitHub sent a newer push while we were asking.
        assert!(queue(&db, "app", "app", &head("c")).await.unwrap());
        assert!(!is_new(&db, "app", &head("a"), now - 1).await.unwrap());
    }

    #[test]
    fn only_public_addresses_get_webhooks() {
        for url in ["https://apprun.example.com", "http://8.8.8.8:3001", "https://1.2.3.4.nip.io"] {
            assert!(is_public(url), "{url}");
        }
        for url in [
            "http://localhost:3001", "http://apprun:3001", "http://192.168.1.4", "http://10.0.0.1:3001",
            "http://[::1]:3001", "http://[fd00::1]", "http://box.local", "http://app.localhost", "", "nonsense",
        ] {
            assert!(!is_public(url), "{url}");
        }
    }

    #[test]
    fn rejects_names_that_would_change_the_request() {
        assert!(checked("owner/my.repo_1").is_ok());
        for name in ["owner", "a/b/c", "../x", "a/..", "a/b?c", "a/b#c", "a/", "a b/c"] {
            assert!(checked(name).is_err(), "{name}");
        }
    }
}
