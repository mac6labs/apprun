use super::gateway::Gateway;
use crate::app_state::SharedState;
use anyhow::{anyhow, Result};
use apprun_core::models::{Process, Replica};
use apprun_db::repositories::{DeploymentRepository, EnvVarRepository, ProcessRepository};
use apprun_docker::{ContainerConfig, DockerClient};
use futures_util::{stream, StreamExt};
use sqlx::SqlitePool;
use std::{collections::HashMap, time::Duration};

pub async fn config(
    db: &SqlitePool,
    p: &Process,
    image: &str,
    secret: &[u8; 32],
    network: &str,
    name: String,
    ephemeral: bool,
) -> Result<ContainerConfig> {
    let mut env = HashMap::new();
    for v in EnvVarRepository::new(db.clone())
        .list_by_application(&p.application_id)
        .await?
    {
        env.insert(
            v.key,
            apprun_core::crypto::decrypt(&v.value_encrypted, secret)?,
        );
    }
    let overrides: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value_encrypted FROM process_environment WHERE process_id=?")
            .bind(&p.id)
            .fetch_all(db)
            .await?;
    for (key, value) in overrides {
        env.insert(key, apprun_core::crypto::decrypt(&value, secret)?);
    }
    let env = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    let command = p
        .command
        .as_deref()
        .map(serde_json::from_str::<Vec<String>>)
        .transpose()?;
    Ok(ContainerConfig {
        image: image.into(),
        name: Some(name),
        env: Some(env),
        ports: None,
        volumes: None,
        network: Some(network.into()),
        cmd: command,
        cpu_limit: p.cpu_limit,
        memory_limit: p.memory_limit,
        restart: Some(if ephemeral {
            "no".into()
        } else {
            p.restart_policy.clone()
        }),
    })
}
async fn address(
    docker: &DockerClient,
    p: &Process,
    container: &str,
    network: &str,
) -> Result<Option<String>> {
    let inspected = docker.inspect_container(container).await?;
    if !inspected
        .state
        .as_ref()
        .and_then(|s| s.running)
        .unwrap_or(false)
    {
        return Err(anyhow!("Container is not running"));
    }
    if p.kind == "worker" {
        return Ok(None);
    }
    let port = p
        .container_port
        .ok_or_else(|| anyhow!("HTTP container port required"))?;
    let endpoint = inspected
        .network_settings
        .and_then(|s| s.networks)
        .and_then(|mut n| n.remove(network))
        .and_then(|n| n.ip_address)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Container is not on the AppRun network"))?;
    Ok(Some(format!("{}:{}", endpoint, port)))
}
async fn ready(
    docker: &DockerClient,
    p: &Process,
    container: &str,
    network: &str,
) -> Result<Option<String>> {
    let address = address(docker, p, container, network).await?;
    if let Some(ref address) = address {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let res = client
            .get(format!("http://{address}{}", p.health_path))
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(anyhow!("Health check returned {}", res.status()));
        }
    }
    Ok(address)
}
async fn spawn(
    db: &SqlitePool,
    docker: &DockerClient,
    gateway: &Gateway,
    p: &Process,
    release: &str,
    image: &str,
    secret: &[u8; 32],
) -> Result<Replica> {
    let id = uuid::Uuid::new_v4().to_string();
    let name = format!("apprun-{}", id);
    let config = config(db, p, image, secret, &gateway.config.network, name, false).await?;
    let labels = HashMap::from([
        ("apprun.application".into(), p.application_id.clone()),
        ("apprun.process".into(), p.id.clone()),
        ("apprun.release".into(), release.into()),
        ("apprun.replica".into(), id.clone()),
    ]);
    let container = docker.create_labeled_container(config, labels).await?;
    let result=async {
        sqlx::query("INSERT INTO replicas(id,process_id,release_id,container_id,status) VALUES(?,?,?,?,'starting')").bind(&id).bind(&p.id).bind(release).bind(&container).execute(db).await?;
        docker.start_container(&container).await?;
        let mut last=anyhow!("Replica not ready");
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match ready(docker,p,&container,&gateway.config.network).await {
                Ok(address)=>{
                    sqlx::query("UPDATE replicas SET address=?,status='healthy' WHERE id=?").bind(&address).bind(&id).execute(db).await?;
                    if p.kind=="worker"{sqlx::query("INSERT INTO worker_runtime(replica_id,process_id,started_at) VALUES(?,?,unixepoch())").bind(&id).bind(&p.id).execute(db).await?;}
                    return Ok(Replica{id:id.clone(),process_id:p.id.clone(),release_id:release.into(),container_id:container.clone(),address,status:"healthy".into(),started_at:chrono::Utc::now().timestamp(),restart_count:0});
                },Err(e)=>last=e,
            }
        }
        Err(last)
    }.await;
    if result.is_err() {
        let _ = docker.remove_container(&container, true).await;
        let _ = sqlx::query("DELETE FROM replicas WHERE id=?")
            .bind(&id)
            .execute(db)
            .await;
    }
    result
}
async fn remove(db: &SqlitePool, docker: &DockerClient, r: &Replica) -> Result<()> {
    let grace: Option<i64> =
        sqlx::query_scalar("SELECT stop_grace_seconds FROM processes WHERE id=?")
            .bind(&r.process_id)
            .fetch_optional(db)
            .await?;
    let _ = docker
        .stop_container(&r.container_id, Some(grace.unwrap_or(10)))
        .await;
    if let Err(error) = docker.remove_container(&r.container_id, true).await {
        if !container_missing(&error) {
            return Err(error);
        }
    }
    sqlx::query("UPDATE worker_runtime SET finished_at=unixepoch() WHERE replica_id=? AND finished_at IS NULL").bind(&r.id).execute(db).await?;
    sqlx::query("DELETE FROM replicas WHERE id=?")
        .bind(&r.id)
        .execute(db)
        .await?;
    Ok(())
}
fn container_missing(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<bollard::errors::Error>(),
        Some(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. })
    )
}

/// Remove only the selected process's replicas and any labelled containers
/// left behind by failed worker executions. The caller holds the lifecycle lock.
pub(crate) async fn offboard_replicas(state: &SharedState, process: &Process) -> Result<()> {
    let replicas = ProcessRepository::new(state.db.clone()).replicas(&process.id).await?;
    let Some(docker) = state.docker.as_ref() else {
        if replicas.is_empty() { return Ok(()) }
        return Err(anyhow!("Docker unavailable; process disabled, retry offboarding when Docker returns"));
    };
    let results = stream::iter(replicas)
        .map(|replica| {
            let db = state.db.clone();
            let docker = docker.clone();
            async move { remove(&db, &docker, &replica).await }
        })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    for result in results {
        result?;
    }

    let containers = docker.inner().list_containers(Some(bollard::container::ListContainersOptions::<String> {
        all: true,
        filters: HashMap::from([("label".to_owned(), vec![format!("apprun.process={}", process.id)])]),
        ..Default::default()
    })).await?;
    let results = stream::iter(containers.into_iter().filter_map(|container| container.id))
        .map(|id| {
            let docker = docker.clone();
            let grace = process.stop_grace_seconds;
            let application_id = process.application_id.clone();
            let process_id = process.id.clone();
            async move {
                let _ = docker.stop_container(&id, Some(grace)).await;
                if let Err(error) = docker.remove_application_container(&id, true, &application_id, Some(&process_id)).await {
                    if !container_missing(&error) { return Err(error) }
                }
                Ok(())
            }
        })
        .buffer_unordered(4)
        .collect::<Vec<Result<()>>>()
        .await;
    for result in results {
        result?;
    }
    Ok(())
}
async fn cleanup(db: &SqlitePool, docker: &DockerClient, replicas: &[Replica]) {
    for r in replicas {
        if let Err(e) = remove(db, docker, r).await {
            tracing::warn!("Replica cleanup: {}", e);
        }
    }
}

pub async fn rollout(
    db: &SqlitePool,
    docker: &DockerClient,
    gateway: &Gateway,
    application: &str,
    release: &str,
    image: &str,
    secret: &[u8; 32],
) -> Result<()> {
    let _lock = gateway.operations.lock().await;
    let deployment_status: String = sqlx::query_scalar("SELECT status FROM deployments WHERE id=?")
        .bind(release)
        .fetch_one(db)
        .await?;
    if deployment_status == "cancelled" {
        return Err(anyhow!("Deployment cancelled"));
    }
    docker.ensure_network(&gateway.config.network).await?;
    let repo = ProcessRepository::new(db.clone());
    let mut processes = repo.list(application).await?;
    let mut created = Vec::new();
    let mut old = Vec::new();
    let result:Result<()>=async {
        for p in &mut processes {
            if p.kind=="http" {
                if p.container_port.is_none(){p.container_port=docker.get_image_exposed_port(image).await?.map(i64::from);}
                if p.container_port.is_none(){return Err(anyhow!("HTTP process {} requires a container port",p.name));}
                gateway.reserve(&p.id,None).await?;
            }
            old.extend(repo.replicas(&p.id).await?);
            if p.enabled && p.mode=="continuous" {
                for _ in 0..p.desired_replicas {
                    let status: String = sqlx::query_scalar("SELECT status FROM deployments WHERE id=?").bind(release).fetch_one(db).await?;
                    if status == "cancelled" { return Err(anyhow!("Deployment cancelled")); }
                    created.push(spawn(db,docker,gateway,p,release,image,secret).await?);
                }
            }
        }
        let mut tx=db.begin().await?;
        let status:String=sqlx::query_scalar("SELECT status FROM deployments WHERE id=?").bind(release).fetch_one(&mut *tx).await?;
        if status=="cancelled"{return Err(anyhow!("Deployment cancelled"));}
        for p in &processes {sqlx::query("UPDATE processes SET active_release_id=?,container_port=? WHERE id=?").bind(release).bind(p.container_port).bind(&p.id).execute(&mut *tx).await?;}
        sqlx::query("UPDATE deployments SET status='rolled_back' WHERE application_id=? AND status='running' AND id<>?").bind(application).bind(release).execute(&mut *tx).await?;
        let container=created.first().map(|r|r.container_id.as_str());
        sqlx::query("UPDATE deployments SET status='running',finished_at=?,container_id=? WHERE id=?").bind(chrono::Utc::now().to_rfc3339()).bind(container).bind(release).execute(&mut *tx).await?;
        sqlx::query("UPDATE applications SET status='running',updated_at=? WHERE id=?").bind(chrono::Utc::now().to_rfc3339()).bind(application).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }.await;
    if let Err(e) = result {
        cleanup(db, docker, &created).await;
        return Err(e);
    }
    if !old.is_empty() {
        tokio::time::sleep(Duration::from_secs(10)).await;
        cleanup(db, docker, &old).await;
    }
    // Retain the current image and five previous releases. Remove only this application's
    // versioned tags, never run a global Docker prune.
    let tags:Vec<String>=sqlx::query_scalar("SELECT image_tag FROM deployments d WHERE application_id=? AND status IN ('rolled_back','failed') AND id NOT IN (SELECT id FROM deployments WHERE application_id=? AND status IN ('rolled_back','failed') ORDER BY started_at DESC LIMIT 5) AND NOT EXISTS(SELECT 1 FROM replicas r WHERE r.release_id=d.id) AND NOT EXISTS(SELECT 1 FROM worker_executions e WHERE e.release_id=d.id AND e.status IN ('queued','running','cancelling'))").bind(application).bind(application).fetch_all(db).await.unwrap_or_default();
    let prefix = format!("apprun-{application}:");
    for tag in tags {
        if tag.starts_with(&prefix) {
            let _ = docker.inner().remove_image(&tag, None, None).await;
        }
    }
    Ok(())
}

async fn reconcile_process(state: &SharedState, p: &Process) -> Result<()> {
    let docker = state
        .docker
        .as_ref()
        .ok_or_else(|| anyhow!("Docker unavailable"))?;
    let repo = ProcessRepository::new(state.db.clone());
    let mut replicas = repo.replicas(&p.id).await?;
    let release = match &p.active_release_id {
        Some(v) => v,
        None => {
            cleanup(&state.db, docker, &replicas).await;
            return Ok(());
        }
    };
    let desired = if p.enabled && p.mode == "continuous" {
        p.desired_replicas as usize
    } else {
        0
    };
    let mut active = Vec::new();
    for r in replicas.drain(..) {
        if r.release_id != *release || desired == 0 {
            cleanup(&state.db, docker, &[r]).await;
            continue;
        }
        match docker.inspect_container(&r.container_id).await {
            Ok(inspected) => {
                if p.restart_policy != "no"
                    && !inspected
                        .state
                        .as_ref()
                        .and_then(|s| s.running)
                        .unwrap_or(false)
                {
                    let _ = docker.start_container(&r.container_id).await;
                }
                if p.kind == "worker" {
                    let count = inspected.restart_count.unwrap_or(0);
                    if count > r.restart_count {
                        sqlx::query("INSERT INTO worker_restarts VALUES(?,?,unixepoch(),?)")
                            .bind(&r.id)
                            .bind(&p.id)
                            .bind(count - r.restart_count)
                            .execute(&state.db)
                            .await?;
                        sqlx::query("UPDATE replicas SET restart_count=? WHERE id=?")
                            .bind(count)
                            .bind(&r.id)
                            .execute(&state.db)
                            .await?;
                    }
                }
                let result = ready(docker, p, &r.container_id, &state.gateway.config.network).await;
                let (status, address) = match result {
                    Ok(a) => ("healthy", a),
                    Err(_) => ("unhealthy", None),
                };
                sqlx::query("UPDATE replicas SET status=?,address=? WHERE id=?")
                    .bind(status)
                    .bind(address)
                    .bind(&r.id)
                    .execute(&state.db)
                    .await?;
                active.push(r);
            }
            Err(e)
                if matches!(
                    e.downcast_ref::<bollard::errors::Error>(),
                    Some(bollard::errors::Error::DockerResponseServerError {
                        status_code: 404,
                        ..
                    })
                ) =>
            {
                sqlx::query("UPDATE worker_runtime SET finished_at=unixepoch() WHERE replica_id=? AND finished_at IS NULL").bind(&r.id).execute(&state.db).await?;
                sqlx::query("DELETE FROM replicas WHERE id=?")
                    .bind(&r.id)
                    .execute(&state.db)
                    .await?;
            }
            Err(e) => {
                tracing::warn!("Replica inspection: {}", e);
                sqlx::query("UPDATE replicas SET status='unhealthy',address=NULL WHERE id=?")
                    .bind(&r.id)
                    .execute(&state.db)
                    .await?;
                active.push(r);
            }
        }
    }
    while active.len() > desired {
        if let Some(r) = active.pop() {
            sqlx::query("UPDATE replicas SET status='draining' WHERE id=?")
                .bind(&r.id)
                .execute(&state.db)
                .await?;
            tokio::time::sleep(Duration::from_secs(5)).await;
            remove(&state.db, docker, &r).await?;
        }
    }
    if p.kind == "http" && desired > 0 {
        state.gateway.reserve(&p.id, None).await?;
    }
    if active.len() < desired {
        let dep = DeploymentRepository::new(state.db.clone())
            .find_by_id(release)
            .await?
            .ok_or_else(|| anyhow!("Release missing"))?;
        docker.ensure_network(&state.gateway.config.network).await?;
        if p.kind == "http" {
            state.gateway.reserve(&p.id, None).await?;
        }
        for _ in active.len()..desired {
            spawn(
                &state.db,
                docker,
                &state.gateway,
                p,
                release,
                &dep.image_tag,
                &state.config.get_secret_key(),
            )
            .await?;
        }
    }
    Ok(())
}
pub async fn reconcile(state: &SharedState, id: &str) -> Result<()> {
    let _lock = state.gateway.operations.lock().await;
    let p = ProcessRepository::new(state.db.clone())
        .find(id)
        .await?
        .ok_or_else(|| anyhow!("Process missing"))?;
    reconcile_process(state, &p).await
}
pub fn spawn_reconciler(state: SharedState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            if state.docker.is_none() {
                continue;
            }
            let _lock = state.gateway.operations.lock().await;
            let processes: Vec<Process> =
                match sqlx::query_as("SELECT * FROM processes WHERE active_release_id IS NOT NULL OR EXISTS(SELECT 1 FROM replicas WHERE process_id=processes.id)")
                    .fetch_all(&state.db)
                    .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("Process reconciliation: {}", e);
                        continue;
                    }
                };
            for p in processes {
                if let Err(e) = reconcile_process(&state, &p).await {
                    tracing::warn!("Reconcile {}: {}", p.id, e);
                }
            }
        }
    });
}
