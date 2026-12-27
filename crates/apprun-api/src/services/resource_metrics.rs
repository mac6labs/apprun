use crate::app_state::SharedState;
use anyhow::Result;
use futures_util::{stream, StreamExt};
use std::{collections::HashMap, time::Duration};

pub const RETENTION_DAYS: i64 = 30;

#[derive(Default)]
struct Usage {
    cpu_percent: f64,
    memory_mb: f64,
    sampled: i64,
    containers: i64,
}

pub fn spawn(state: SharedState) {
    if state.docker.is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = collect(&state).await {
                tracing::warn!("Resource metrics: {error}");
            }
        }
    });
}

async fn collect(state: &SharedState) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    sqlx::query("DELETE FROM resource_samples WHERE timestamp < ?")
        .bind(now - RETENTION_DAYS * 86400)
        .execute(&state.db)
        .await?;
    let docker = state.docker.as_ref().expect("collector requires Docker");
    let applications: HashMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT a.id,a.build_strategy FROM applications a JOIN servers s ON s.id=a.server_id WHERE s.is_local=1",
    ).fetch_all(&state.db).await?.into_iter().collect();
    let processes: HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT id,application_id FROM processes")
            .fetch_all(&state.db)
            .await?
            .into_iter()
            .collect();
    // Database records also identify containers deployed before labels were introduced.
    let tracked: HashMap<String, (String, String)> = sqlx::query_as::<_, (String, String, String)>(
        "SELECT r.container_id,p.application_id,p.id FROM replicas r JOIN processes p ON p.id=r.process_id
         UNION ALL SELECT e.container_id,p.application_id,p.id FROM worker_executions e JOIN processes p ON p.id=e.process_id WHERE e.container_id IS NOT NULL AND e.status IN ('running','cancelling')
         UNION ALL SELECT d.container_id,a.id,'' FROM applications a JOIN deployments d ON d.id=(SELECT id FROM deployments WHERE application_id=a.id AND container_id IS NOT NULL ORDER BY started_at DESC LIMIT 1) WHERE a.build_strategy='docker_compose'",
    ).fetch_all(&state.db).await?.into_iter().map(|(container, app, process)| (container, (app, process))).collect();
    let containers = docker.running_container_summaries().await?;
    let targets = containers.into_iter().filter_map(|container| {
        if container.state.as_deref() != Some("running") {
            return None;
        }
        let id = container.id?;
        let key = tracked.get(&id).cloned().or_else(|| {
            let labels = container.labels.as_ref()?;
            let app = labels.get("apprun.application")?;
            let strategy = applications.get(app)?;
            if strategy == "docker_compose" {
                return Some((app.clone(), String::new()));
            }
            let process = labels.get("apprun.process")?;
            (processes.get(process) == Some(app)).then(|| (app.clone(), process.clone()))
        })?;
        applications.contains_key(&key.0).then_some((id, key))
    });
    let mut samples = stream::iter(targets)
        .map(|(id, key)| async move {
            let stats =
                tokio::time::timeout(Duration::from_secs(5), docker.get_container_stats(&id)).await;
            (key, stats.ok().and_then(Result::ok))
        })
        .buffer_unordered(8);
    let mut usage = HashMap::<(String, String), Usage>::new();
    while let Some((key, stats)) = samples.next().await {
        let entry = usage.entry(key).or_default();
        entry.containers += 1;
        if let Some(stats) = stats {
            entry.sampled += 1;
            entry.cpu_percent += stats.cpu_usage;
            entry.memory_mb += stats.memory_usage_mb;
        }
    }
    let mut tx = state.db.begin().await?;
    for ((app, process), usage) in usage {
        sqlx::query("INSERT OR REPLACE INTO resource_samples(timestamp,application_id,process_id,cpu_percent,memory_mb,sampled,containers)
                     SELECT ?,id,?,?,?,?,? FROM applications WHERE id=?")
            .bind(now)
            .bind(process)
            .bind((usage.sampled > 0).then_some(usage.cpu_percent))
            .bind((usage.sampled > 0).then_some(usage.memory_mb))
            .bind(usage.sampled)
            .bind(usage.containers)
            .bind(app)
            .execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
