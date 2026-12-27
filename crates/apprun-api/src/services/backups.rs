//! Copies the AppRun database to S3-compatible storage on a schedule.
use crate::app_state::SharedState;
use anyhow::{anyhow, bail, Context, Result};
use apprun_core::crypto;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::io::AsyncReadExt;

const SETTINGS: &str = "backup_storage";
const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// How long to wait after a failed scheduled backup.
const RETRY_SECONDS: i64 = 15 * 60;

#[derive(Clone, Serialize, Deserialize)]
pub struct Storage {
    /// Address of the storage service, without the bucket.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Folder inside the bucket, or empty.
    pub folder: String,
    pub access_key: String,
    pub secret_key: String,
    pub every_hours: i64,
    pub keep: i64,
    /// Part of every file name, so two AppRun servers can share a folder.
    pub instance: String,
}

/// Cleans up what the administrator typed, or says what is wrong with it.
pub fn normalize(mut s: Storage) -> Result<Storage> {
    for text in [&mut s.endpoint, &mut s.region, &mut s.bucket, &mut s.folder, &mut s.access_key, &mut s.secret_key] {
        *text = text.trim().to_owned();
    }
    if s.region.is_empty() {
        s.region = "us-east-1".into();
    }
    if !s.region.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("Enter a region such as us-east-1");
    }
    if s.endpoint.is_empty() {
        s.endpoint = format!("https://s3.{}.amazonaws.com", s.region);
    }
    let url = Url::parse(&s.endpoint).map_err(|_| anyhow!("Enter the full storage address, such as https://s3.example.com"))?;
    if !matches!(url.scheme(), "http" | "https") || url.path() != "/" || url.query().is_some() || !url.username().is_empty() {
        bail!("Enter only the storage address, such as https://s3.example.com. The bucket goes in its own field.");
    }
    s.endpoint = url.origin().ascii_serialization();
    if !(3..=63).contains(&s.bucket.len()) || !s.bucket.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-".contains(c)) {
        bail!("Enter a valid bucket name");
    }
    s.folder = s.folder.trim_matches('/').to_owned();
    if !s.folder.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c)) || s.folder.split('/').any(|v| v == ".." || v == ".") {
        bail!("Use letters, numbers, dashes and slashes in the folder");
    }
    if s.access_key.is_empty() || s.secret_key.is_empty() || !(s.access_key.clone() + &s.secret_key).is_ascii() {
        bail!("Enter the access key and secret key");
    }
    if !(1..=720).contains(&s.every_hours) || !(1..=1000).contains(&s.keep) {
        bail!("Back up every 1 to 720 hours and keep 1 to 1000 backups");
    }
    Ok(s)
}

pub async fn load(state: &SharedState) -> Result<Option<Storage>> {
    let saved: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=? AND value<>''")
        .bind(SETTINGS).fetch_optional(&state.db).await?;
    let Some(saved) = saved else { return Ok(None) };
    let text = crypto::decrypt(&saved, &state.config.get_secret_key())
        .map_err(|_| anyhow!("The saved storage keys can't be read. Enter them again in Settings."))?;
    Ok(Some(serde_json::from_str(&text)?))
}
pub async fn save(state: &SharedState, storage: &Storage) -> Result<()> {
    let value = crypto::encrypt(&serde_json::to_string(storage)?, &state.config.get_secret_key())?;
    sqlx::query("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value")
        .bind(SETTINGS).bind(value).execute(&state.db).await?;
    Ok(())
}
pub async fn remove(state: &SharedState) -> Result<()> {
    sqlx::query("DELETE FROM settings WHERE key=?").bind(SETTINGS).execute(&state.db).await?;
    Ok(())
}

fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length works");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}
/// Percent-encoding as AWS signatures need it.
fn encode(text: &str, keep_slash: bool) -> String {
    text.bytes().map(|b| match b {
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
        b'/' if keep_slash => "/".into(),
        _ => format!("%{b:02X}"),
    }).collect()
}

struct Signed {
    url: String,
    date: String,
    authorization: String,
}
impl Storage {
    /// AWS Signature Version 4, which S3-compatible services share.
    fn sign(&self, method: &str, key: &str, query: &[(&str, &str)], hash: &str, now: DateTime<Utc>) -> Result<Signed> {
        let url = Url::parse(&self.endpoint)?;
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_owned(),
        };
        let mut path = format!("/{}", self.bucket);
        if !key.is_empty() {
            path = format!("{path}/{}", encode(key, true));
        }
        let mut pairs: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
        pairs.sort();
        let query = pairs.join("&");
        let date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let day = &date[..8];
        let headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!("{method}\n{path}\n{query}\nhost:{host}\nx-amz-content-sha256:{hash}\nx-amz-date:{date}\n\n{headers}\n{hash}");
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hex::encode(Sha256::digest(canonical)));
        let mut signing = hmac(format!("AWS4{}", self.secret_key).as_bytes(), day);
        for part in [self.region.as_str(), "s3", "aws4_request"] {
            signing = hmac(&signing, part);
        }
        let signature = hex::encode(hmac(&signing, &to_sign));
        let question = if query.is_empty() { "" } else { "?" };
        Ok(Signed {
            url: format!("{}{path}{question}{query}", self.endpoint),
            authorization: format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={headers}, Signature={signature}", self.access_key),
            date,
        })
    }

    async fn send(&self, method: Method, key: &str, query: &[(&str, &str)], hash: &str, body: Option<(u64, reqwest::Body)>) -> Result<String> {
        let signed = self.sign(method.as_str(), key, query, hash, Utc::now())?;
        // Redirects are refused: the signature only fits the address it was made for.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(if body.is_some() { 1800 } else { 60 }))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut request = client.request(method, &signed.url)
            .header("x-amz-date", signed.date)
            .header("x-amz-content-sha256", hash)
            .header("authorization", signed.authorization);
        if let Some((size, body)) = body {
            request = request.header("content-length", size).body(body);
        }
        let response = request.send().await.map_err(|e| {
            if e.is_timeout() { anyhow!("{} took too long to answer", self.endpoint) } else { anyhow!("Can't reach {}", self.endpoint) }
        })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if status.is_success() {
            return Ok(text);
        }
        let code = tags(&text, "Code").into_iter().next().unwrap_or_default();
        Err(match code.as_str() {
            "NoSuchBucket" => anyhow!("There is no bucket named {}", self.bucket),
            "InvalidAccessKeyId" | "SignatureDoesNotMatch" => anyhow!("The storage service rejected the access key or secret key"),
            "AccessDenied" => anyhow!("These keys may not do that. They need to list, write and delete objects in {}.", self.bucket),
            "PermanentRedirect" | "AuthorizationHeaderMalformed" => anyhow!("The bucket is in another region. Check the region and address."),
            _ => anyhow!("The storage service answered {} {code}", status.as_u16()),
        })
    }

    fn prefix(&self) -> String {
        let folder = if self.folder.is_empty() { String::new() } else { format!("{}/", self.folder) };
        format!("{folder}apprun-{}-", self.instance)
    }

    /// This server's backups, oldest first. Names carry the time, so they sort by age.
    pub async fn list(&self) -> Result<Vec<String>> {
        let prefix = self.prefix();
        let mut found = Vec::new();
        let mut token = String::new();
        loop {
            let mut query = vec![("list-type", "2"), ("prefix", prefix.as_str())];
            if !token.is_empty() {
                query.push(("continuation-token", &token));
            }
            let body = self.send(Method::GET, "", &query, EMPTY_HASH, None).await?;
            found.extend(tags(&body, "Key").into_iter().filter(|key| is_backup(key, &prefix)));
            match tags(&body, "NextContinuationToken").into_iter().next() {
                Some(next) if !next.is_empty() && next != token => token = next,
                _ => break,
            }
        }
        found.sort();
        Ok(found)
    }

    async fn upload(&self, key: &str, path: &Path) -> Result<u64> {
        let mut file = tokio::fs::File::open(path).await?;
        let mut hash = Sha256::new();
        let mut chunk = vec![0u8; 1 << 20];
        let mut size = 0u64;
        loop {
            let count = file.read(&mut chunk).await?;
            if count == 0 {
                break;
            }
            hash.update(&chunk[..count]);
            size += count as u64;
        }
        let hash = hex::encode(hash.finalize());
        let body = reqwest::Body::from(tokio::fs::File::open(path).await?);
        self.send(Method::PUT, key, &[], &hash, Some((size, body))).await?;
        Ok(size)
    }

    /// Writes, lists and deletes a small file, so missing rights show up now.
    pub async fn test(&self) -> Result<()> {
        let key = format!("{}access-test", self.prefix());
        let hash = hex::encode(Sha256::digest(b"ok"));
        self.send(Method::PUT, &key, &[], &hash, Some((2, reqwest::Body::from("ok")))).await?;
        self.list().await?;
        self.send(Method::DELETE, &key, &[], EMPTY_HASH, None).await?;
        Ok(())
    }
}

/// Text of every `<name>` element. Enough for S3's flat answers.
fn tags(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    xml.split(&open).skip(1).filter_map(|part| part.split_once(&close)).map(|(text, _)| {
        text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#34;", "\"").replace("&apos;", "'").replace("&amp;", "&")
    }).collect()
}
/// Only files with exactly the name AppRun gives a backup are ever deleted.
fn is_backup(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix).and_then(|v| v.strip_suffix(".sqlite")).is_some_and(|time| {
        time.len() == 15 && time.bytes().enumerate().all(|(i, b)| if i == 8 { b == b'-' } else { b.is_ascii_digit() })
    })
}

/// Makes one backup, then removes the oldest beyond the limit.
pub async fn run(state: &SharedState, trigger: &str) -> Result<()> {
    let storage = load(state).await?.ok_or_else(|| anyhow!("Set up backup storage first"))?;
    let _running = state.backups.try_lock().map_err(|_| anyhow!("A backup is already running"))?;
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO backup_runs(id,trigger,status) VALUES(?,?,'running')")
        .bind(&id).bind(trigger).execute(&state.db).await?;
    let key = format!("{}{}.sqlite", storage.prefix(), Utc::now().format("%Y%m%d-%H%M%S"));
    let made = async {
        let snapshot = apprun_db::backup::snapshot(&state.db, &std::env::temp_dir()).await.context("Couldn't copy the database")?;
        storage.upload(&key, snapshot.path()).await
    }.await;
    let size = match made {
        Ok(size) => size,
        Err(e) => {
            finish(state, &id, "failed", None, None, Some(format!("{e:#}"))).await?;
            return Err(e);
        }
    };
    // The backup is safe, so a cleanup problem is only a note on it.
    let note = async {
        let stored = storage.list().await?;
        let extra = stored.len().saturating_sub(storage.keep as usize);
        for old in &stored[..extra] {
            storage.send(Method::DELETE, old, &[], EMPTY_HASH, None).await?;
        }
        anyhow::Ok(())
    }.await.err().map(|e| format!("Older backups weren't removed. {e:#}"));
    finish(state, &id, "success", Some(&key), Some(size as i64), note).await
}
async fn finish(state: &SharedState, id: &str, status: &str, key: Option<&str>, size: Option<i64>, message: Option<String>) -> Result<()> {
    sqlx::query("UPDATE backup_runs SET status=?,object_key=?,size=?,message=?,finished_at=unixepoch() WHERE id=?")
        .bind(status).bind(key).bind(size).bind(message).bind(id).execute(&state.db).await?;
    sqlx::query("DELETE FROM backup_runs WHERE id NOT IN (SELECT id FROM backup_runs ORDER BY started_at DESC LIMIT 100)")
        .execute(&state.db).await?;
    Ok(())
}

/// When the next scheduled backup is due, in Unix time.
pub async fn next_due(state: &SharedState, storage: &Storage) -> Result<i64> {
    let now = Utc::now().timestamp();
    let (succeeded, tried): (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT MAX(CASE WHEN status='success' THEN started_at END),MAX(started_at) FROM backup_runs",
    ).fetch_one(&state.db).await?;
    let due = succeeded.map_or(now, |at| at + storage.every_hours * 3600);
    // After a failure, wait before trying again.
    Ok(match tried {
        Some(at) if Some(at) != succeeded => due.max(at + RETRY_SECONDS),
        _ => due,
    })
}

pub fn spawn(state: SharedState) {
    tokio::spawn(async move {
        if let Err(e) = sqlx::query("UPDATE backup_runs SET status='failed',message='AppRun restarted during this backup',finished_at=unixepoch() WHERE status='running'")
            .execute(&state.db).await {
            tracing::warn!("Backup history: {e}");
        }
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let result = async {
                if let Some(storage) = load(&state).await? {
                    if next_due(&state, &storage).await? <= Utc::now().timestamp() {
                        run(&state, "scheduled").await?;
                    }
                }
                anyhow::Ok(())
            };
            if let Err(e) = result.await {
                tracing::warn!("Scheduled backup: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn storage() -> Storage {
        Storage {
            endpoint: "https://s3.amazonaws.com".into(), region: "us-east-1".into(), bucket: "examplebucket".into(),
            folder: String::new(), access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(), every_hours: 24, keep: 7, instance: "abcd1234".into(),
        }
    }

    #[test]
    fn signing_covers_method_path_query_and_body() {
        let at = DateTime::parse_from_rfc3339("2013-05-24T00:00:00Z").unwrap().to_utc();
        let sign = |method: &str, key: &str, query: &[(&str, &str)]| storage().sign(method, key, query, EMPTY_HASH, at).unwrap();
        let signed = sign("GET", "a b/c.txt", &[("prefix", "J/x"), ("list-type", "2")]);
        assert_eq!(signed.url, "https://s3.amazonaws.com/examplebucket/a%20b/c.txt?list-type=2&prefix=J%2Fx");
        assert_eq!(signed.date, "20130524T000000Z");
        assert!(signed.authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="));
        assert_ne!(signed.authorization, sign("PUT", "a b/c.txt", &[("prefix", "J/x"), ("list-type", "2")]).authorization);
    }

    #[test]
    fn only_its_own_backups_count() {
        let prefix = Storage { folder: "db".into(), ..storage() }.prefix();
        assert!(is_backup("db/apprun-abcd1234-20260102-030405.sqlite", &prefix));
        for key in [
            "db/apprun-ffff0000-20260102-030405.sqlite", "db/apprun-abcd1234-20260102-030405.sqlite.bak",
            "db/apprun-abcd1234-notes.sqlite", "db/apprun-abcd1234-access-test", "apprun-abcd1234-20260102-030405.sqlite",
        ] {
            assert!(!is_backup(key, &prefix), "{key}");
        }
    }

    #[test]
    fn checks_what_was_typed() {
        let ok = normalize(Storage { endpoint: " ".into(), region: "eu-west-1".into(), folder: "/a/b/".into(), ..storage() }).unwrap();
        assert_eq!((ok.endpoint.as_str(), ok.folder.as_str()), ("https://s3.eu-west-1.amazonaws.com", "a/b"));
        for bad in [
            Storage { endpoint: "s3.example.com".into(), ..storage() },
            Storage { endpoint: "https://s3.example.com/bucket".into(), ..storage() },
            Storage { bucket: "Bad Bucket".into(), ..storage() },
            Storage { folder: "../x".into(), ..storage() },
            Storage { secret_key: "".into(), ..storage() },
            Storage { keep: 0, ..storage() },
            Storage { every_hours: 0, ..storage() },
        ] {
            assert!(normalize(bad).is_err());
        }
    }

    #[test]
    fn reads_listing_answers() {
        let xml = "<R><Contents><Key>a&amp;b</Key></Contents><Contents><Key>c</Key></Contents></R>";
        assert_eq!(tags(xml, "Key"), ["a&b", "c"]);
        assert!(tags(xml, "NextContinuationToken").is_empty());
    }
}
