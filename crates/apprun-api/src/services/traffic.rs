use sqlx::SqlitePool;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;

pub struct Sample {
    pub process: String,
    pub host: String,
    pub method: String,
    pub status: u16,
    pub duration_ms: i64,
    pub timestamp: i64,
}
#[derive(Clone)]
pub struct Traffic {
    sender: mpsc::Sender<Sample>,
    pub dropped: Arc<AtomicU64>,
}
impl Traffic {
    pub fn new(db: SqlitePool) -> Self {
        let (sender, mut receiver) = mpsc::channel::<Sample>(2048);
        let dropped = Arc::new(AtomicU64::new(0));
        let counter = dropped.clone();
        tokio::spawn(async move {
            let mut retention = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tokio::select! {
                    item=receiver.recv()=>{let Some(item)=item else {break};let mut batch=vec![item];while batch.len()<256{match receiver.try_recv(){Ok(v)=>batch.push(v),Err(_)=>break}}
                        if let Err(e)=write_batch(&db,&batch).await{counter.fetch_add(batch.len() as u64,Ordering::Relaxed);tracing::warn!("Traffic batch: {}",e);}}
                    _=retention.tick()=>{if let Err(e)=prune(&db).await{tracing::warn!("Report retention: {}",e);}}
                }
            }
        });
        Self { sender, dropped }
    }
    pub fn record(&self, sample: Sample) {
        if self.sender.try_send(sample).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
async fn write_batch(db: &SqlitePool, batch: &[Sample]) -> anyhow::Result<()> {
    // Read before the transaction starts: SQLite refuses one that reads and
    // then writes if another connection wrote in between.
    let mut resolved = Vec::with_capacity(batch.len());
    for s in batch {
        let app:Option<(String,String)>=sqlx::query_as("SELECT a.id,a.server_id FROM processes p JOIN applications a ON a.id=p.application_id WHERE p.id=?").bind(&s.process).fetch_optional(db).await?;
        let Some((app, server)) = app else { continue };
        let domain:Option<String>=sqlx::query_scalar("SELECT domain FROM domains WHERE COALESCE(process_id,application_id)=? AND (domain=? OR (wildcard=1 AND ? LIKE '%.' || domain)) ORDER BY length(domain) DESC LIMIT 1").bind(&s.process).bind(&s.host).bind(&s.host).fetch_optional(db).await?;
        resolved.push((s, app, server, domain.unwrap_or_default()));
    }
    let mut tx = db.begin().await?;
    for (s, app, server, domain) in resolved {
        sqlx::query("INSERT INTO http_access_logs VALUES(?,?,?,?,?,?,?,?,?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&s.process)
            .bind(&app)
            .bind(&server)
            .bind(&domain)
            .bind(&s.method)
            .bind(i64::from(s.status))
            .bind(s.duration_ms)
            .bind(s.timestamp)
            .execute(&mut *tx)
            .await?;
        let upper = [
            5,
            10,
            25,
            50,
            100,
            250,
            500,
            1000,
            2500,
            5000,
            10000,
            30000,
            60000,
            120000,
            i64::MAX,
        ]
        .into_iter()
        .find(|v| *v >= s.duration_ms)
        .unwrap_or(i64::MAX);
        for resolution in [60i64, 3600] {
            sqlx::query("INSERT INTO http_traffic VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(bucket,resolution,process_id,domain) DO UPDATE SET requests=requests+1,errors=errors+excluded.errors,duration_ms=duration_ms+excluded.duration_ms")
                .bind(s.timestamp/resolution*resolution).bind(resolution).bind(&s.process).bind(&app).bind(&server).bind(&domain).bind(1i64).bind(i64::from(s.status>=400)).bind(s.duration_ms).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO http_latency_histogram VALUES(?,?,?,?,?,?,?,1) ON CONFLICT(bucket,resolution,process_id,domain,upper_ms) DO UPDATE SET count=count+1").bind(s.timestamp/resolution*resolution).bind(resolution).bind(&s.process).bind(&app).bind(&server).bind(&domain).bind(upper).execute(&mut *tx).await?;
        }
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
