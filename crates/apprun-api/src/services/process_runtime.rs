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
    let env = variables(db, &p.application_id, &p.id, secret).await?;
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
/// Why a new replica was given up on, with the last lines it printed.
#[derive(Debug)]
pub struct StartFailure {
    pub reason: String,
    pub process: String,
    pub output: Vec<String>,
}
impl std::fmt::Display for StartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}
impl std::error::Error for StartFailure {}

/// How long a new replica has to become healthy.
const START_CHECKS: u32 = 20;
/// How long a release command may take.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1800);
/// Marks release command containers, so ones cut off by a restart are removed.
pub const RELEASE_LABEL: &str = "apprun.release-command";

async fn cancelled(db: &SqlitePool, deployment: &str) -> Result<bool> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM deployments WHERE id=?")
        .bind(deployment)
        .fetch_optional(db)
        .await?;
    Ok(status.is_none_or(|v| v == "cancelled"))
}

/// The process whose settings and variables stand for the whole service.
async fn primary_process(db: &SqlitePool, application: &str) -> Result<Option<Process>> {
    Ok(sqlx::query_as("SELECT * FROM processes WHERE application_id=? ORDER BY id=application_id DESC,name LIMIT 1")
        .bind(application)
        .fetch_optional(db)
        .await?)
}

/// Variables a release command and image builds see.
pub async fn environment(
    db: &SqlitePool,
    application: &str,
    secret: &[u8; 32],
) -> Result<HashMap<String, String>> {
    let id = primary_process(db, application).await?.map(|p| p.id).unwrap_or_default();
    variables(db, application, &id, secret).await
}

async fn variables(
    db: &SqlitePool,
    application: &str,
    process: &str,
    secret: &[u8; 32],
) -> Result<HashMap<String, String>> {
    let mut env = HashMap::new();
    for v in EnvVarRepository::new(db.clone()).list_by_application(application).await? {
        env.insert(v.key, apprun_core::crypto::decrypt(&v.value_encrypted, secret)?);
    }
    let overrides: Vec<(String, String)> =
        sqlx::query_as("SELECT key,value_encrypted FROM process_environment WHERE process_id=?")
            .bind(process)
            .fetch_all(db)
            .await?;
    for (key, value) in overrides {
        env.insert(key, apprun_core::crypto::decrypt(&value, secret)?);
    }
    Ok(env)
}

/// Runs a command once in the new image, while the current release keeps
/// serving. Any failure stops the deploy.
#[allow(clippy::too_many_arguments)]
pub async fn release_command<F, Fut>(
    db: &SqlitePool,
    docker: &DockerClient,
    network: &str,
    application: &str,
    deployment: &str,
    image: &str,
    command: Vec<String>,
    secret: &[u8; 32],
    log: F,
) -> Result<()>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(process) = primary_process(db, application).await? else {
        log("No process to run the release command for".into()).await;
        return Ok(());
    };
    docker.ensure_network(network).await?;
    let name = format!("apprun-release-{deployment}");
    let mut config = config(db, &process, image, secret, network, name, true).await?;
    config.cmd = Some(command);
    let labels = HashMap::from([
        (RELEASE_LABEL.into(), deployment.into()),
        ("apprun.application".into(), application.into()),
        ("apprun.service".into(), "release command".into()),
    ]);
    let container = docker.create_labeled_container(config, labels).await?;
    let result = watch_release(db, docker, deployment, &container, &log).await;
    // Its output is already in the deploy log.
    let _ = docker
        .inner()
        .remove_container(&container, Some(bollard::container::RemoveContainerOptions { force: true, v: true, ..Default::default() }))
        .await;
    result
}

async fn watch_release<F, Fut>(
    db: &SqlitePool,
    docker: &DockerClient,
    deployment: &str,
    container: &str,
    log: &F,
) -> Result<()>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    const KEPT: &str = "The current release was not changed.";
    docker
        .start_container(container)
        .await
        .map_err(|e| anyhow!("The release command couldn't start: {e}. {KEPT}"))?;
    let options = bollard::container::LogsOptions::<String> {
        follow: true,
        stdout: true,
        stderr: true,
        ..Default::default()
    };
    let mut output = Box::pin(docker.inner().logs(container, Some(options)));
    let mut open = true;
    let mut partial = String::new();
    let started = std::time::Instant::now();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    let code = loop {
        tokio::select! {
            chunk = output.next(), if open => match chunk {
                Some(Ok(chunk)) => {
                    partial.push_str(&String::from_utf8_lossy(chunk.as_ref()));
                    while let Some(end) = partial.find('\n') {
                        let line: String = partial.drain(..=end).collect();
                        log(line.trim_end().to_owned()).await;
                    }
                }
                _ => open = false,
            },
            _ = timer.tick() => {
                if cancelled(db, deployment).await? {
                    return Err(anyhow!("Deployment cancelled"));
                }
                if started.elapsed() > RELEASE_TIMEOUT {
                    return Err(anyhow!("The release command didn't finish within {} minutes. {KEPT}", RELEASE_TIMEOUT.as_secs() / 60));
                }
                // Read all output before looking at the result.
                if open { continue; }
                let state = docker.inspect_container(container).await?.state.unwrap_or_default();
                if !state.running.unwrap_or(false) { break state.exit_code.unwrap_or(-1); }
            }
        }
    };
    if !partial.trim().is_empty() {
        log(partial.trim_end().to_owned()).await;
    }
    if code != 0 {
        return Err(anyhow!("The release command failed with exit code {code}. {KEPT}"));
    }
    Ok(())
}

/// Removes release command containers left by a restart.
pub async fn remove_interrupted_releases(db: &SqlitePool, docker: &DockerClient) -> Result<()> {
    // Another AppRun may share this Docker host, so only touch known services.
    let own: Vec<String> = sqlx::query_scalar("SELECT id FROM applications").fetch_all(db).await?;
    let containers = docker
        .inner()
        .list_containers(Some(bollard::container::ListContainersOptions::<String> {
            all: true,
            filters: HashMap::from([("label".to_owned(), vec![RELEASE_LABEL.to_owned()])]),
            ..Default::default()
        }))
        .await?;
    let is_own = |c: &bollard::models::ContainerSummary| {
        let application = c.labels.as_ref().and_then(|l| l.get("apprun.application"));
        application.is_some_and(|id| own.contains(id))
    };
    for id in containers.into_iter().filter(is_own).filter_map(|c| c.id) {
        docker.remove_container(&id, true).await?;
    }
    Ok(())
}

async fn address(
    docker: &DockerClient,
    p: &Process,
    container: &str,
    network: &str,
) -> Result<Option<String>> {
    let inspected = docker.inspect_container(container).await?;
    let state = inspected.state.as_ref();
    if !state.and_then(|s| s.running).unwrap_or(false) {
        return Err(match state.and_then(|s| s.exit_code) {
            Some(code) => anyhow!("The container stopped with exit code {code}."),
            None => anyhow!("The container is not running."),
        });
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
        let port = p.container_port.unwrap_or_default();
        let check = format!("AppRun requested {} on port {port}", p.health_path);
        let res = client
            .get(format!("http://{address}{}", p.health_path))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    anyhow!("{check} and got no answer within 2 seconds.")
                } else {
                    anyhow!("{check}, but nothing is listening there. The app must listen on 0.0.0.0:{port}.")
                }
            })?;
        let status = res.status();
        if !status.is_success() {
            let advice = if status.is_redirection() {
                "Set the health path to one that answers without redirecting."
            } else if status.is_client_error() {
                "Set the health path to one that returns a 2xx response."
            } else {
                "Check the app's output below."
            };
            return Err(anyhow!("{check} and got {status}. {advice}"));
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
        sqlx::query("INSERT INTO replicas(id,process_id,release_id,container_id,status,health_path,container_port) VALUES(?,?,?,?,'starting',?,?)").bind(&id).bind(&p.id).bind(release).bind(&container).bind(&p.health_path).bind(p.container_port).execute(db).await?;
        docker.start_container(&container).await?;
        let mut last=anyhow!("Replica not ready");
        for _ in 0..START_CHECKS {
            tokio::time::sleep(Duration::from_secs(1)).await;
            match ready(docker,p,&container,&gateway.config.network).await {
                Ok(address)=>{
                    sqlx::query("UPDATE replicas SET address=?,status='healthy' WHERE id=?").bind(&address).bind(&id).execute(db).await?;
                    if p.kind=="worker"{sqlx::query("INSERT INTO worker_runtime(replica_id,process_id,started_at) VALUES(?,?,unixepoch())").bind(&id).bind(&p.id).execute(db).await?;}
                    return Ok(Replica{id:id.clone(),process_id:p.id.clone(),release_id:release.into(),container_id:container.clone(),address,status:"healthy".into(),started_at:chrono::Utc::now().timestamp(),restart_count:0,health_path:Some(p.health_path.clone()),container_port:p.container_port});
                },Err(e)=>last=e,
            }
        }
        Err(last)
    }.await;
    let result = match result {
        Ok(replica) => Ok(replica),
        Err(error) => {
            let output = docker.runtime_log_lines(&container, 20).await.unwrap_or_default();
            Err(anyhow::Error::new(StartFailure {
                reason: format!("\"{}\" didn't become healthy within {START_CHECKS} seconds. {error}", p.name),
                process: p.name.clone(),
                output: output.into_iter().map(|line| line.message).collect(),
            }))
        }
    };
    if result.is_err() {
        let _ = docker.remove_container(&container, true).await;
        let _ = sqlx::query("DELETE FROM replicas WHERE id=?")
            .bind(&id)
            .execute(db)
            .await;
    }
    result
}
/// Stops a replica once no new request can reach it.
async fn remove(gateway: &Gateway, db: &SqlitePool, docker: &DockerClient, r: &Replica) -> Result<()> {
    gateway.routes.refresh().await?;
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
            let gateway = state.gateway.clone();
            async move { remove(&gateway, &db, &docker, &replica).await }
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
async fn cleanup(gateway: &Gateway, db: &SqlitePool, docker: &DockerClient, replicas: &[Replica]) {
    for r in replicas {
        if let Err(e) = remove(gateway, db, docker, r).await {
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
    if cancelled(db, release).await? {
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
                    if cancelled(db, release).await? { return Err(anyhow!("Deployment cancelled")); }
                    created.push(spawn(db,docker,gateway,p,release,image,secret).await?);
                }
            }
        }
        let mut tx=db.begin().await?;
        // Write first. SQLite refuses a transaction that reads and then writes
        // if another one wrote in between, which would undo a good release.
        let container=created.first().map(|r|r.container_id.as_str());
        let switched=sqlx::query("UPDATE deployments SET status='running',finished_at=?,container_id=? WHERE id=? AND status<>'cancelled'").bind(chrono::Utc::now().to_rfc3339()).bind(container).bind(release).execute(&mut *tx).await?.rows_affected();
        if switched==0{return Err(anyhow!("Deployment cancelled"));}
        for p in &processes {sqlx::query("UPDATE processes SET active_release_id=?,container_port=? WHERE id=?").bind(release).bind(p.container_port).bind(&p.id).execute(&mut *tx).await?;}
        sqlx::query("UPDATE deployments SET status='rolled_back' WHERE application_id=? AND status='running' AND id<>?").bind(application).bind(release).execute(&mut *tx).await?;
        sqlx::query("UPDATE applications SET status='running',updated_at=? WHERE id=?").bind(chrono::Utc::now().to_rfc3339()).bind(application).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }.await;
    if let Err(e) = result {
        cleanup(gateway, db, docker, &created).await;
        return Err(e);
    }
    // New requests go to the new release from here on. If this fails, the
    // watcher tries again, and nothing old is stopped before it has worked.
    if let Err(e) = gateway.routes.refresh().await {
        tracing::warn!("Routes could not be read after a deploy: {}", e);
    }
    if !old.is_empty() {
        tokio::time::sleep(Duration::from_secs(10)).await;
        cleanup(gateway, db, docker, &old).await;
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
            cleanup(&state.gateway, &state.db, docker, &replicas).await;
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
            cleanup(&state.gateway, &state.db, docker, &[r]).await;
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
                let mut live = p.clone();
                if let Some(path) = &r.health_path {
                    live.health_path = path.clone();
                }
                live.container_port = r.container_port.or(p.container_port);
                let result = ready(docker, &live, &r.container_id, &state.gateway.config.network).await;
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
            state.gateway.routes.refresh().await?;
            tokio::time::sleep(Duration::from_secs(5)).await;
            remove(&state.gateway, &state.db, docker, &r).await?;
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
