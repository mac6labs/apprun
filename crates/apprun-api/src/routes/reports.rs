use super::processes::{internal, Error};
use crate::app_state::SharedState;
use axum::{
    extract::{Query, State},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/reports/http", get(http))
        .route("/reports/access-logs", get(access))
        .route("/reports/workers", get(workers))
}
#[derive(Deserialize, Default)]
struct Filter {
    from: Option<i64>,
    to: Option<i64>,
    application_id: Option<String>,
    server_id: Option<String>,
    process_id: Option<String>,
    domain: Option<String>,
    status: Option<i64>,
    method: Option<String>,
    offset: Option<i64>,
}
impl Filter {
    fn range(&self) -> (i64, i64) {
        let now = chrono::Utc::now().timestamp();
        let to = self.to.unwrap_or(now).min(now + 60);
        let from = self.from.unwrap_or(to - 86400).clamp(to - 366 * 86400, to);
        (from, to)
    }
}
#[derive(Serialize, sqlx::FromRow)]
struct Total {
    requests: i64,
    errors: i64,
    duration_ms: i64,
}
#[derive(Serialize, sqlx::FromRow)]
struct Bucket {
    bucket: i64,
    application_id: String,
    application: String,
    requests: i64,
    errors: i64,
    duration_ms: i64,
}
#[derive(Serialize, sqlx::FromRow)]
struct Site {
    domain: String,
    application: String,
    requests: i64,
    errors: i64,
    duration_ms: i64,
}
async fn http(
    State(state): State<SharedState>,
    Query(f): Query<Filter>,
) -> Result<Json<Value>, Error> {
    let (from, to) = f.range();
    let resolution = if to - from > 7 * 86400 || from < chrono::Utc::now().timestamp() - 30 * 86400
    {
        3600i64
    } else {
        60i64
    };
    let where_sql=" FROM http_traffic h LEFT JOIN applications a ON a.id=h.application_id WHERE resolution=? AND bucket>=? AND bucket<=? AND (? IS NULL OR h.application_id=?) AND (? IS NULL OR h.server_id=?) AND (? IS NULL OR h.process_id=?) AND (? IS NULL OR h.domain=?)";
    let total:Total=sqlx::query_as(&format!("SELECT COALESCE(SUM(requests),0) requests,COALESCE(SUM(errors),0) errors,COALESCE(SUM(duration_ms),0) duration_ms{where_sql}"))
        .bind(resolution).bind(from/resolution*resolution).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).bind(&f.domain).bind(&f.domain).fetch_one(&state.db).await.map_err(internal)?;
    let series:Vec<Bucket>=sqlx::query_as(&format!("SELECT bucket,h.application_id,COALESCE(a.name,h.application_id) application,SUM(requests) requests,SUM(errors) errors,SUM(duration_ms) duration_ms{where_sql} GROUP BY bucket,h.application_id ORDER BY bucket LIMIT 10000"))
        .bind(resolution).bind(from/resolution*resolution).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).bind(&f.domain).bind(&f.domain).fetch_all(&state.db).await.map_err(internal)?;
    let sites:Vec<Site>=sqlx::query_as(&format!("SELECT domain,COALESCE(a.name,h.application_id) application,SUM(requests) requests,SUM(errors) errors,SUM(duration_ms) duration_ms{where_sql} GROUP BY domain,h.application_id ORDER BY requests DESC LIMIT 30"))
        .bind(resolution).bind(from/resolution*resolution).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).bind(&f.domain).bind(&f.domain).fetch_all(&state.db).await.map_err(internal)?;
    let histogram:Vec<(i64,i64)>=sqlx::query_as("SELECT upper_ms,SUM(count) FROM http_latency_histogram WHERE resolution=? AND bucket>=? AND bucket<=? AND (? IS NULL OR application_id=?) AND (? IS NULL OR server_id=?) AND (? IS NULL OR process_id=?) AND (? IS NULL OR domain=?) GROUP BY upper_ms ORDER BY upper_ms")
        .bind(resolution).bind(from/resolution*resolution).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).bind(&f.domain).bind(&f.domain).fetch_all(&state.db).await.map_err(internal)?;
    let samples: i64 = histogram.iter().map(|(_, n)| n).sum();
    let threshold = (samples * 95 + 99) / 100;
    let mut accumulated = 0;
    let mut p95 = None;
    for (upper, count) in histogram {
        accumulated += count;
        if accumulated >= threshold {
            p95 = Some(upper.min(120000));
            break;
        }
    }
    Ok(Json(
        json!({"total":total,"p95_ms":p95,"series":series,"sites":sites,"resolution":resolution,"dropped":state.gateway.traffic.dropped.load(std::sync::atomic::Ordering::Relaxed),"coverage":"Local gateway requests, response-header latency"}),
    ))
}
#[derive(Serialize, sqlx::FromRow)]
struct Access {
    request_id: String,
    process_id: String,
    application_id: String,
    domain: String,
    method: String,
    status: i64,
    duration_ms: i64,
    timestamp: i64,
}
async fn access(
    State(state): State<SharedState>,
    Query(f): Query<Filter>,
) -> Result<Json<Value>, Error> {
    let (from, to) = f.range();
    let rows:Vec<Access>=sqlx::query_as("SELECT request_id,process_id,application_id,domain,method,status,duration_ms,timestamp FROM http_access_logs WHERE timestamp BETWEEN ? AND ? AND (? IS NULL OR application_id=?) AND (? IS NULL OR server_id=?) AND (? IS NULL OR process_id=?) AND (? IS NULL OR domain=?) AND (? IS NULL OR status=?) AND (? IS NULL OR method=?) ORDER BY timestamp DESC LIMIT 100 OFFSET ?")
.bind(from).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).bind(&f.domain).bind(&f.domain).bind(f.status).bind(f.status).bind(&f.method).bind(&f.method).bind(f.offset.unwrap_or(0).clamp(0,100000)).fetch_all(&state.db).await.map_err(internal)?;
    Ok(Json(json!({"logs":rows})))
}
#[derive(Serialize, sqlx::FromRow)]
struct Worker {
    process_id: String,
    name: String,
    mode: String,
    executions: i64,
    successes: i64,
    failures: i64,
    runtime: i64,
    restarts: i64,
}
async fn workers(
    State(state): State<SharedState>,
    Query(f): Query<Filter>,
) -> Result<Json<Value>, Error> {
    let (from, to) = f.range();
    let rows:Vec<Worker>=sqlx::query_as("SELECT p.id process_id,p.name,p.mode,COUNT(e.id) executions,COALESCE(SUM(e.status='success'),0) successes,COALESCE(SUM(e.status IN ('failed','timed_out','cancelled')),0) failures,COALESCE(SUM(MAX(0,MIN(COALESCE(e.finished_at,?),?)-MAX(e.started_at,?))),0)+COALESCE((SELECT SUM(MAX(0,MIN(COALESCE(w.finished_at,?),?)-MAX(w.started_at,?))) FROM worker_runtime w WHERE w.process_id=p.id AND w.started_at<? AND COALESCE(w.finished_at,?)>?),0) runtime,COALESCE((SELECT SUM(count) FROM worker_restarts w WHERE w.process_id=p.id AND w.observed_at BETWEEN ? AND ?),0) restarts FROM processes p JOIN applications a ON a.id=p.application_id LEFT JOIN worker_executions e ON e.process_id=p.id AND COALESCE(e.started_at,e.scheduled_at,e.finished_at) BETWEEN ? AND ? WHERE p.kind='worker' AND (? IS NULL OR p.application_id=?) AND (? IS NULL OR a.server_id=?) AND (? IS NULL OR p.id=?) GROUP BY p.id ORDER BY runtime DESC LIMIT 100")
.bind(to).bind(to).bind(from).bind(to).bind(to).bind(from).bind(to).bind(to).bind(from).bind(from).bind(to).bind(from).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).fetch_all(&state.db).await.map_err(internal)?;
    #[derive(Serialize, sqlx::FromRow)]
    struct WorkerBucket {
        bucket: i64,
        outcome: String,
        executions: i64,
        runtime: i64,
    }
    let interval = if to - from > 86400 { 3600i64 } else { 300i64 };
    let series:Vec<WorkerBucket>=sqlx::query_as("SELECT COALESCE(e.started_at,e.scheduled_at,e.finished_at)/? * ? bucket,e.status outcome,COUNT(*) executions,COALESCE(SUM(MAX(0,COALESCE(e.finished_at,?)-e.started_at)),0) runtime FROM worker_executions e JOIN processes p ON p.id=e.process_id JOIN applications a ON a.id=p.application_id WHERE COALESCE(e.started_at,e.scheduled_at,e.finished_at) BETWEEN ? AND ? AND (? IS NULL OR p.application_id=?) AND (? IS NULL OR a.server_id=?) AND (? IS NULL OR p.id=?) GROUP BY bucket,e.status ORDER BY bucket LIMIT 10000")
        .bind(interval).bind(interval).bind(to).bind(from).bind(to).bind(&f.application_id).bind(&f.application_id).bind(&f.server_id).bind(&f.server_id).bind(&f.process_id).bind(&f.process_id).fetch_all(&state.db).await.map_err(internal)?;
    Ok(Json(json!({"workers":rows,"series":series})))
}
