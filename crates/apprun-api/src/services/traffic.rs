//! Counts requests in memory and saves the totals every couple of seconds, so
//! counting never slows a request down.
use super::route_table::Site;
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// A crash loses at most this much of the counts.
const SAVE_EVERY: Duration = Duration::from_secs(2);
/// Requests listed one by one between saves. The rest are only counted.
const LISTED: usize = 2000;
/// Upper limits, in milliseconds, of the groups that response times fall into.
const LATENCY: [i64; 15] =
    [5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10000, 30000, 60000, 120000, i64::MAX];

pub struct Sample {
    pub site: Arc<Site>,
    pub method: String,
    pub status: u16,
    pub duration_ms: i64,
    pub timestamp: i64,
}
#[derive(Default)]
struct Totals {
    errors: i64,
    duration_ms: i64,
    latency: [i64; LATENCY.len()],
}
impl Totals {
    fn add(&mut self, other: &Totals) {
        self.errors += other.errors;
        self.duration_ms += other.duration_ms;
        for (count, more) in self.latency.iter_mut().zip(other.latency) {
            *count += more;
        }
    }
}
#[derive(Default)]
struct Pending {
    /// By minute.
    totals: HashMap<(i64, Arc<Site>), Totals>,
    listed: Vec<Sample>,
}
#[derive(Clone)]
pub struct Traffic {
    db: SqlitePool,
    pending: Arc<Mutex<Pending>>,
    saving: Arc<tokio::sync::Mutex<()>>,
    /// Counted, but too many to list one by one.
    pub unlisted: Arc<AtomicU64>,
}
impl Traffic {
    pub fn new(db: SqlitePool) -> Self {
        let traffic = Self { db, pending: Default::default(), saving: Default::default(), unlisted: Default::default() };
        let saver = traffic.clone();
        tokio::spawn(async move {
            let mut save = tokio::time::interval(SAVE_EVERY);
            save.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut retention = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    _ = save.tick() => saver.save().await,
                    _ = retention.tick() => {
                        if let Err(e) = prune(&saver.db).await {
                            tracing::warn!("Report retention: {}", e);
                        }
                    }
                }
            }
        });
        traffic
    }
    pub fn record(&self, sample: Sample) {
        let group = LATENCY.iter().position(|v| *v >= sample.duration_ms).unwrap_or(LATENCY.len() - 1);
        let mut pending = self.pending.lock().unwrap();
        let totals = pending.totals.entry((sample.timestamp / 60 * 60, sample.site.clone())).or_default();
        totals.errors += i64::from(sample.status >= 400);
        totals.duration_ms += sample.duration_ms;
        totals.latency[group] += 1;
        if pending.listed.len() < LISTED {
            pending.listed.push(sample);
        } else {
            self.unlisted.fetch_add(1, Ordering::Relaxed);
        }
    }
    /// Saves what was counted. Also called before AppRun stops.
    pub async fn save(&self) {
        let _saving = self.saving.lock().await;
        let batch = std::mem::take(&mut *self.pending.lock().unwrap());
        if batch.totals.is_empty() {
            return;
        }
        if let Err(e) = write(&self.db, &batch).await {
            tracing::warn!("Traffic could not be saved, trying again: {}", e);
            // Nothing was written, so put it back.
            let mut pending = self.pending.lock().unwrap();
            for (key, totals) in &batch.totals {
                pending.totals.entry(key.clone()).or_default().add(totals);
            }
            let room = LISTED.saturating_sub(pending.listed.len());
            let lost = batch.listed.len().saturating_sub(room);
            pending.listed.extend(batch.listed.into_iter().take(room));
            self.unlisted.fetch_add(lost as u64, Ordering::Relaxed);
        }
    }
}
async fn write(db: &SqlitePool, batch: &Pending) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    for ((minute, site), totals) in &batch.totals {
        for resolution in [60i64, 3600] {
            let bucket = minute / resolution * resolution;
            sqlx::query("INSERT INTO http_traffic VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(bucket,resolution,process_id,domain) DO UPDATE SET requests=requests+excluded.requests,errors=errors+excluded.errors,duration_ms=duration_ms+excluded.duration_ms")
                .bind(bucket).bind(resolution).bind(&site.process).bind(&site.application).bind(&site.server).bind(&site.domain)
                .bind(totals.latency.iter().sum::<i64>()).bind(totals.errors).bind(totals.duration_ms)
                .execute(&mut *tx).await?;
            for (upper, count) in LATENCY.iter().zip(totals.latency).filter(|(_, count)| *count > 0) {
                sqlx::query("INSERT INTO http_latency_histogram VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(bucket,resolution,process_id,domain,upper_ms) DO UPDATE SET count=count+excluded.count")
                    .bind(bucket).bind(resolution).bind(&site.process).bind(&site.application).bind(&site.server).bind(&site.domain)
                    .bind(upper).bind(count)
                    .execute(&mut *tx).await?;
            }
        }
    }
    for s in &batch.listed {
        sqlx::query("INSERT INTO http_access_logs VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&s.site.process)
            .bind(&s.site.application)
            .bind(&s.site.server)
            .bind(&s.site.domain)
            .bind(&s.method)
            .bind(i64::from(s.status))
            .bind(s.duration_ms)
            .bind(s.timestamp)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
fn days(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(1, 3650)
        * 86400
}
async fn prune(db: &SqlitePool) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp();
    sqlx::query("DELETE FROM http_access_logs WHERE request_id IN (SELECT request_id FROM http_access_logs WHERE timestamp<? LIMIT 10000)").bind(now-days("APPRUN_ACCESS_LOG_DAYS",7)).execute(db).await?;
    for (resolution, retention) in [
        (60i64, days("APPRUN_TRAFFIC_MINUTE_DAYS", 30)),
        (3600, days("APPRUN_TRAFFIC_HOUR_DAYS", 365)),
    ] {
        for table in ["http_traffic", "http_latency_histogram"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table} WHERE resolution=? AND bucket<? LIMIT 10000)"))).bind(resolution).bind(now-retention).execute(db).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(domain: &str, status: u16, duration_ms: i64) -> Sample {
        let site = Site { process: "p".into(), application: "a".into(), server: "s".into(), domain: domain.into() };
        Sample { site: Arc::new(site), method: "GET".into(), status, duration_ms, timestamp: 7265 }
    }
    async fn database(dir: &std::path::Path) -> SqlitePool {
        let db = apprun_db::create_pool(&format!("sqlite://{}/t.db", dir.display())).await.unwrap();
        apprun_db::run_migrations(&db).await.unwrap();
        db
    }

    #[tokio::test]
    async fn counts_every_request_and_lists_only_some() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path()).await;
        let traffic = Traffic::new(db.clone());
        for i in 0..5000 {
            traffic.record(sample("one.com", if i % 10 == 0 { 500 } else { 200 }, 7));
        }
        traffic.record(sample("two.com", 200, 999_999));
        traffic.save().await;
        traffic.record(sample("one.com", 200, 3));
        traffic.save().await;

        let rows: Vec<(i64, i64, String, i64, i64, i64)> = sqlx::query_as("SELECT resolution,bucket,domain,requests,errors,duration_ms FROM http_traffic ORDER BY resolution,domain").fetch_all(&db).await.unwrap();
        assert_eq!(rows, [
            (60, 7260, "one.com".into(), 5001, 500, 35003),
            (60, 7260, "two.com".into(), 1, 0, 999_999),
            (3600, 7200, "one.com".into(), 5001, 500, 35003),
            (3600, 7200, "two.com".into(), 1, 0, 999_999),
        ]);
        let groups: Vec<(i64, i64)> = sqlx::query_as("SELECT upper_ms,sum(count) FROM http_latency_histogram WHERE resolution=60 GROUP BY 1 ORDER BY 1").fetch_all(&db).await.unwrap();
        assert_eq!(groups, [(5, 1), (10, 5000), (i64::MAX, 1)]);
        let listed: i64 = sqlx::query_scalar("SELECT count(*) FROM http_access_logs").fetch_one(&db).await.unwrap();
        assert_eq!(listed + traffic.unlisted.load(Ordering::Relaxed) as i64, 5002);
        assert!(listed >= LISTED as i64);
    }

    #[tokio::test]
    async fn keeps_counts_until_they_can_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path()).await;
        let traffic = Traffic::new(db.clone());
        sqlx::query("ALTER TABLE http_access_logs RENAME TO away").execute(&db).await.unwrap();
        traffic.record(sample("one.com", 200, 7));
        traffic.save().await;
        traffic.record(sample("one.com", 200, 7));
        sqlx::query("ALTER TABLE away RENAME TO http_access_logs").execute(&db).await.unwrap();
        traffic.save().await;
        for sql in ["SELECT requests FROM http_traffic WHERE resolution=60", "SELECT count(*) FROM http_access_logs"] {
            assert_eq!(sqlx::query_scalar::<_, i64>(sql).fetch_one(&db).await.unwrap(), 2, "{sql}");
        }
    }
}
