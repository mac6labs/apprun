use anyhow::{anyhow, Result};
use apprun_core::models::{AppStatus, Application, Deployment, DeploymentStatus, WsEvent};
use apprun_db::repositories::{ApplicationRepository, DeploymentRepository};
use apprun_docker::{DockerClient, ContainerConfig};
use apprun_git::GitService;
use apprun_proxy::CaddyClient;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::error;

/// Starts a section of the deploy log. The console splits the log on these.
fn section(title: &str) -> String {
    format!("==> {} {title}", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"))
}

/// Closes what a restart cut off: deployments, their files and release commands.
pub async fn recover(state: &crate::app_state::SharedState) -> Result<()> {
    let closed = DeploymentRepository::new(state.db.clone()).close_interrupted().await?;
    if closed > 0 {
        tracing::warn!("{closed} deployment(s) were interrupted by a restart");
    }
    let _ = tokio::fs::remove_dir_all("/tmp/apprun-builds").await;
    if let Some(docker) = &state.docker {
        if let Err(e) = super::process_runtime::remove_interrupted_releases(&state.db, docker).await {
            tracing::warn!("Interrupted release commands: {e}");
        }
    }
    Ok(())
}

/// Records a failed deploy so its page can say what to do about it.
pub async fn record_failure(repo: &DeploymentRepository, id: &str, error: &anyhow::Error) {
    if let Some(failure) = error.downcast_ref::<super::process_runtime::StartFailure>() {
        if !failure.output.is_empty() {
            let _ = repo.append_log(id, &format!("Last output from \"{}\":", failure.process)).await;
            let _ = repo.append_log(id, &failure.output.join("\n")).await;
        }
    }
    let _ = repo.append_log(id, &format!("ERROR: {error}")).await;
    let _ = repo.set_failure(id, &error.to_string()).await;
}

pub struct DeploymentService {
    db: SqlitePool,
    gateway: super::gateway::Gateway,
    docker: Arc<DockerClient>,
    #[allow(dead_code)]
    git: GitService,
    caddy: Option<Arc<CaddyClient>>,
    base_domain: String,
    secret_key: [u8; 32],
    ws_broadcast: broadcast::Sender<WsEvent>,
}

impl DeploymentService {
    pub fn new(
        db: SqlitePool,
        gateway: super::gateway::Gateway,
        docker: Arc<DockerClient>,
        caddy: Option<Arc<CaddyClient>>,
        base_domain: String,
        secret_key: [u8; 32],
        ws_broadcast: broadcast::Sender<WsEvent>,
    ) -> Self {
        Self {
            db,
            gateway,
            docker,
            git: GitService::new(),
            caddy,
            base_domain,
            secret_key,
            ws_broadcast,
        }
    }

    /// Trigger a new deployment for an application
    pub async fn deploy(
        &self, mut application: Application, private_key: Option<String>, trigger: &str,
    ) -> Result<Deployment> {
        let local:bool=sqlx::query_scalar("SELECT is_local FROM servers WHERE id=?").bind(&application.server_id).fetch_one(&self.db).await?;
        if !local { return Err(anyhow!("Remote process deployments require a gateway on the target server")); }
        let source=super::sources::Source::load(&self.db,&application.id).await?;
        if application.build_strategy==apprun_core::models::BuildStrategy::DockerCompose {
            if let Some(url)=&application.git_url {
                let root=PathBuf::from(format!("/tmp/apprun-compose-{}",uuid::Uuid::new_v4()));
                let credential=source.credential(&self.db,&self.secret_key).await?;
                let key=credential.as_ref().filter(|c|c.kind=="ssh_key").map(|c|c.secret.as_str()).or(private_key.as_deref());
                let token=credential.as_ref().filter(|c|c.kind=="git_token").map(|c|c.secret.as_str());
                let granted=if credential.is_none() && key.is_none() {super::github::access(&self.db,&self.secret_key,url).await?} else {None};
                let (url,token)=match &granted {Some((url,token))=>(url.as_str(),Some(token.as_str())),None=>(url.as_str(),token)};
                self.git.clone_authenticated(url,&root,&application.git_branch,key,token)?;
                let file=super::sources::safe_path(&root,source.compose_path.as_deref().unwrap_or("compose.yml"))?;
                application.compose_content=Some(tokio::fs::read_to_string(file).await?);
                let _=tokio::fs::remove_dir_all(root).await;
            }
            return self.deploy_compose(application, trigger).await;
        }

        let deployment_repo = DeploymentRepository::new(self.db.clone());

        // Keep each release image immutable.
        let image_tag = format!("apprun-{}:{}", application.id, uuid::Uuid::new_v4().simple());
        let deployment = deployment_repo
            .create(
                &application.id,
                &application.server_id,
                None, // commit_sha - will be updated after clone
                None, // commit_message - will be updated after clone
                &image_tag,
            )
            .await?;

        let deployment_id = deployment.id.clone();
        let branch = source.image.is_none().then_some(application.git_branch.as_str());
        deployment_repo.set_origin(&deployment_id, trigger, branch).await?;

        // Spawn deployment task in background
        let db = self.db.clone();
        let gateway = self.gateway.clone();
        let docker = self.docker.clone();
        let caddy = self.caddy.clone();
        let base_domain = self.base_domain.clone();
        let secret_key = self.secret_key;
        let ws_broadcast = self.ws_broadcast.clone();

        let docker_for_cleanup = docker.clone();
        let cleanup_tag = image_tag.clone();
        let built = source.image.is_none();
        tokio::spawn(async move {
            // Run separately, so a crash is reported instead of leaving the deploy open.
            let result = tokio::spawn(Self::execute_deployment(
                db.clone(),
                gateway,
                docker,
                caddy,
                base_domain,
                secret_key,
                ws_broadcast.clone(),
                deployment_id.clone(),
                application.clone(),
                private_key,
                image_tag,
            ))
            .await
            .unwrap_or_else(|_| Err(anyhow!("AppRun hit an internal error during this deploy. See its server log.")));
            if built {
                let docker = docker_for_cleanup.clone();
                tokio::spawn(async move { docker.trim_build_cache().await });
            }
            if let Err(e) = result {
                error!("Deployment failed: {}", e);
                let repo = DeploymentRepository::new(db.clone());
                if repo.find_by_id(&deployment_id).await.ok().flatten().is_some_and(|d| d.status == DeploymentStatus::Cancelled) {
                    let _ = repo.append_log(&deployment_id, "Deployment cancelled").await;
                    let _ = tokio::fs::remove_dir_all(format!("/tmp/apprun-builds/{deployment_id}")).await;
                    let _ = docker_for_cleanup.inner().remove_image(&cleanup_tag, None, None).await;
                    return;
                }
                record_failure(&repo, &deployment_id, &e).await;
                let _ = repo.update_status(&deployment_id, DeploymentStatus::Failed).await;
                let _ = tokio::fs::remove_dir_all(format!("/tmp/apprun-builds/{deployment_id}")).await;
                // A failed release can't be used again. Docker keeps an image a container still uses.
                let _ = docker_for_cleanup.inner().remove_image(&cleanup_tag, None, None).await;
                let active = repo.get_latest_running(&application.id).await.ok().flatten().is_some();
                let _ = ApplicationRepository::new(db).update_status(&application.id, if active { AppStatus::Running } else { AppStatus::Failed }).await;
                let _ = ws_broadcast.send(WsEvent::DeploymentStatus {
                    deployment_id,
                    app_id: application.id,
                    status: DeploymentStatus::Failed,
                });
            }
        });

        Ok(deployment)
    }

    /// Execute the full deployment pipeline
    // spawned as a detached task, so every dependency must be passed by value rather than
    // borrowed from AppState; the first six are the ambient services and the last four are this
    // job's inputs. Bundling them into a struct is a refactor of the deployment hot path,
    // deliberately not folded into a lint fix.
    #[allow(clippy::too_many_arguments)]
    async fn execute_deployment(
        db: SqlitePool,
        gateway: super::gateway::Gateway,
        docker: Arc<DockerClient>,
        _caddy: Option<Arc<CaddyClient>>,
        _base_domain: String,
        secret_key: [u8; 32],
        ws_broadcast: broadcast::Sender<WsEvent>,
        deployment_id: String,
        application: Application,
        private_key: Option<String>,
        image_tag: String,
    ) -> Result<()> {
        let git = GitService::new();
        let deployment_repo = DeploymentRepository::new(db.clone());

        // Helper to broadcast logs and save to database
        let send_log = |msg: String| {
            let deployment_id = deployment_id.clone();
            let db = db.clone();
            let ws_broadcast = ws_broadcast.clone();
            async move {
                // Save to database
                let deployment_repo = DeploymentRepository::new(db);
                let _ = deployment_repo.append_log(&deployment_id, &msg).await;
                // Broadcast via WebSocket
                let _ = ws_broadcast.send(WsEvent::DeploymentLog {
                    deployment_id: deployment_id.clone(),
                    line: msg,
                });
            }
        };

        let source=super::sources::Source::load(&db,&application.id).await?;
        let credential=source.credential(&db,&secret_key).await?;
        let mut context_path=None;
        if let Some(image)=source.image.as_deref().filter(|v|!v.is_empty()) {
            deployment_repo.update_status(&deployment_id, DeploymentStatus::Building).await?;
            send_log(section("Pull image")).await;
            send_log(format!("Pulling {image}")).await;
            if let Some(c)=credential.as_ref().filter(|c|c.kind=="registry") {
                let registry=image.split('/').next().filter(|v|v.contains('.')||v.contains(':')||*v=="localhost").unwrap_or("docker.io");
                if c.server.as_deref()!=Some(registry){return Err(anyhow!("Registry credential does not match image registry"));}
            }
            let auth=credential.as_ref().filter(|c|c.kind=="registry").map(|c|bollard::auth::DockerCredentials{username:c.username.clone(),password:Some(c.secret.clone()),serveraddress:c.server.clone(),..Default::default()});
            docker.pull_release(image,&image_tag,auth).await.map_err(|e|anyhow!("The image {image} couldn't be pulled: {e}"))?;
        } else if let Some(git_url)=&application.git_url {
            deployment_repo.update_status(&deployment_id,DeploymentStatus::Cloning).await?;
            send_log(section("Get source")).await;
            let clone_dir=PathBuf::from(format!("/tmp/apprun-builds/{}",deployment_id));
            tokio::fs::create_dir_all(&clone_dir).await?;
            let key=credential.as_ref().filter(|c|c.kind=="ssh_key").map(|c|c.secret.as_str()).or(private_key.as_deref());
            let token=credential.as_ref().filter(|c|c.kind=="git_token").map(|c|c.secret.as_str());
            if token.is_some() && !git_url.starts_with("https://") {return Err(anyhow!("A Git token only works with an https:// repository URL."));}
            // A credential chosen for this service wins over the GitHub connection.
            let granted=if key.is_none() && token.is_none() {
                super::github::access(&db,&secret_key,git_url).await.unwrap_or_else(|e| {tracing::warn!("GitHub access: {e}"); None})
            } else {None};
            let (url,token)=match granted {Some((url,token))=>(url,Some(token)),None=>(git_url.clone(),token.map(str::to_owned))};
            let (dir,branch,key)=(clone_dir.clone(),application.git_branch.clone(),key.map(str::to_owned));
            tokio::task::spawn_blocking(move||git.clone_authenticated(&url,&dir,&branch,key.as_deref(),token.as_deref())).await??;
            let commit=git.get_latest_commit(&clone_dir)?;
            send_log(format!("Commit {} on {}",commit.sha.get(..8).unwrap_or(&commit.sha),application.git_branch)).await;
            sqlx::query("UPDATE deployments SET commit_sha=?,commit_message=?,commit_author=? WHERE id=?").bind(&commit.sha).bind(commit.message).bind(commit.author).bind(&deployment_id).execute(&db).await?;
            tokio::spawn(super::github::describe_commit(db.clone(),secret_key,deployment_id.clone(),git_url.clone(),commit.sha));
            let context=super::sources::safe_path(&clone_dir,&source.build_context).map_err(|_|anyhow!("The build context {} isn't in the repository.",source.build_context))?;
            let dockerfile=application.dockerfile_path.as_deref().filter(|v|!v.is_empty()).unwrap_or("Dockerfile");
            super::sources::safe_path(&context,dockerfile).map_err(|_|anyhow!("{dockerfile} isn't in the repository. Add it, or set its path in the service's settings."))?;
            deployment_repo.update_status(&deployment_id,DeploymentStatus::Building).await?;
            send_log(section("Build image")).await;
            let secrets=super::process_runtime::environment(&db,&application.id,&secret_key).await?;
            let mut logs=docker.build_image(&context,Some(dockerfile),&image_tag,secrets).await?;
            let mut timer = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                tokio::select! {
                    line = logs.recv() => match line {
                        Some(line) => {
                            if let Some(problem) = line.strip_prefix("ERROR: ") {
                                return Err(anyhow!("The image didn't build. {problem}"));
                            }
                            send_log(line).await;
                        }
                        None => break,
                    },
                    _ = timer.tick() => {
                        if deployment_repo.find_by_id(&deployment_id).await?.is_none_or(|d| d.status == DeploymentStatus::Cancelled) {
                            return Err(anyhow!("Deployment cancelled"));
                        }
                    }
                }
            }
            context_path=Some(clone_dir);
        } else {return Err(anyhow!("Application requires a Git repository or image"));}
        deployment_repo.update_status(&deployment_id, DeploymentStatus::Deploying).await?;
        if let Some(command)=source.release_command.as_deref().map(serde_json::from_str::<Vec<String>>).transpose()?.filter(|v|!v.is_empty()) {
            send_log(section("Release command")).await;
            send_log(format!("Running {}",command.join(" "))).await;
            super::process_runtime::release_command(&db,&docker,&gateway.config.network,&application.id,&deployment_id,&image_tag,command,&secret_key,&send_log).await?;
        }
        send_log(section("Start new release")).await;
        super::process_runtime::rollout(&db, &docker, &gateway, &application.id, &deployment_id, &image_tag, &secret_key).await?;
        deployment_repo.update_status(&deployment_id, DeploymentStatus::Running).await?;
        ApplicationRepository::new(db.clone()).update_status(&application.id, AppStatus::Running).await?;
        send_log("The new release is live".into()).await;
        let _ = ws_broadcast.send(WsEvent::DeploymentStatus { deployment_id: deployment_id.clone(), app_id: application.id.clone(), status: DeploymentStatus::Running });
        if let Some(path)=context_path {let _=tokio::fs::remove_dir_all(path).await;}
        Ok(())
    }

    /// Trigger a deployment for an application installed from a service
    /// template. Uses the compose YAML stored on the application row.
    pub async fn deploy_compose(&self, application: Application, trigger: &str) -> Result<Deployment> {
        let local:bool=sqlx::query_scalar("SELECT is_local FROM servers WHERE id=?").bind(&application.server_id).fetch_one(&self.db).await?;
        if !local{return Err(anyhow!("Remote Compose deployment is not supported on the local Docker engine"));}
        let compose_yaml = application
            .compose_content
            .clone()
            .ok_or_else(|| anyhow!("application has no compose_content"))?;

        let deployment_repo = DeploymentRepository::new(self.db.clone());
        let image_tag = format!("ployer-{}:compose", application.slug());
        let deployment = deployment_repo
            .create(
                &application.id,
                &application.server_id,
                None,
                None,
                &image_tag,
            )
            .await?;

        let deployment_id = deployment.id.clone();
        deployment_repo.set_origin(&deployment_id, trigger, None).await?;
        let db = self.db.clone();
        let docker = self.docker.clone();
        let ws_broadcast = self.ws_broadcast.clone();
        let app = application.clone();

        tokio::spawn(async move {
            if let Err(e) = Self::execute_compose_deployment(
                db.clone(),
                docker,
                ws_broadcast.clone(),
                deployment_id.clone(),
                app.clone(),
                compose_yaml,
            )
            .await
            {
                error!("Compose deployment failed: {}", e);
                let repo = DeploymentRepository::new(db.clone());
                if repo.find_by_id(&deployment_id).await.ok().flatten().is_some_and(|d| d.status == DeploymentStatus::Cancelled) { return; }
                record_failure(&repo, &deployment_id, &e).await;
                let _ = repo.update_status(&deployment_id, DeploymentStatus::Failed).await;
                let _ = ApplicationRepository::new(db)
                    .update_status(&app.id, AppStatus::Failed)
                    .await;
                let _ = ws_broadcast.send(WsEvent::DeploymentStatus {
                    deployment_id,
                    app_id: app.id,
                    status: DeploymentStatus::Failed,
                });
            }
        });

        Ok(deployment)
    }

    async fn execute_compose_deployment(
        db: SqlitePool,
        docker: Arc<DockerClient>,
        ws_broadcast: broadcast::Sender<WsEvent>,
        deployment_id: String,
        application: Application,
        compose_yaml: String,
    ) -> Result<()> {
        let deployment_repo = DeploymentRepository::new(db.clone());

        let send_log = |msg: String| {
            let deployment_id = deployment_id.clone();
            let db = db.clone();
            let ws_broadcast = ws_broadcast.clone();
            async move {
                let repo = DeploymentRepository::new(db);
                let _ = repo.append_log(&deployment_id, &msg).await;
                let _ = ws_broadcast.send(WsEvent::DeploymentLog {
                    deployment_id: deployment_id.clone(),
                    line: msg,
                });
            }
        };

        deployment_repo
            .update_status(&deployment_id, DeploymentStatus::Deploying)
            .await?;

        let compose = apprun_templates::compose::parse(&compose_yaml)
            .map_err(|e| anyhow!("parse compose: {e}"))?;

        if compose.services.is_empty() {
            return Err(anyhow!("compose file has no services"));
        }

        // Step 1: ensure the shared 'ployer' network exists.
        send_log("Ensuring ployer network...".to_string()).await;
        docker.ensure_network("ployer").await?;

        for (service_name, service) in &compose.services {
            send_log(format!("--- Service: {} ---", service_name)).await;

            // Step 2: pull the image.
            send_log(format!("Pulling {}...", service.image)).await;
            let mut pull_logs = docker.pull_image(&service.image).await?;
            while let Some(line) = pull_logs.recv().await {
                send_log(line).await;
            }

            // Step 3: ensure named volumes exist and collect bind specs.
            let mut volume_binds = HashMap::new();
            for vol_spec in &service.volumes {
                let (host, container) = apprun_templates::compose::split_volume(vol_spec)
                    .ok_or_else(|| anyhow!("invalid volume spec: {vol_spec}"))?;
                if !host.starts_with('/') && !host.starts_with('.') {
                    docker.ensure_volume(&host).await?;
                    send_log(format!("Volume ready: {}", host)).await;
                }
                volume_binds.insert(host, container);
            }

            // Step 4: remove any existing container with the same name.
            let container_name = format!("ployer-{}-{}", application.slug(), service_name);
            if docker.remove_application_container(&container_name, true, &application.id, None).await.is_ok() {
                send_log(format!("Removed existing container '{}'", container_name)).await;
            }

            // Step 5: prepare env + ports.
            let env = service
                .environment
                .as_ref()
                .map(|e| e.to_pairs())
                .filter(|v| !v.is_empty());

            let mut ports_map = HashMap::new();
            for port_spec in &service.ports {
                if let Some((host, container)) = apprun_templates::compose::split_port(port_spec) {
                    ports_map.insert(format!("{}/tcp", container), host);
                }
            }
            let ports = if ports_map.is_empty() { None } else { Some(ports_map) };

            // Step 6: create + start.
            let config = ContainerConfig {
                image: service.image.clone(),
                name: Some(container_name.clone()),
                env,
                ports,
                volumes: if volume_binds.is_empty() { None } else { Some(volume_binds) },
                network: Some("ployer".to_string()),
                cmd: None,
                cpu_limit: application.cpu_limit,
                memory_limit: application.memory_limit,
                restart: None,
            };

            let container_id = docker.create_labeled_container(config, HashMap::from([
                ("apprun.application".into(), application.id.clone()),
                ("apprun.service".into(), service_name.to_string()),
            ])).await?;
            deployment_repo
                .set_container_id(&deployment_id, &container_id)
                .await?;
            send_log(format!("Container '{}' created", container_name)).await;

            docker.start_container(&container_id).await?;
            send_log(format!("Container '{}' started", container_name)).await;
        }

        deployment_repo
            .update_status(&deployment_id, DeploymentStatus::Running)
            .await?;
        ApplicationRepository::new(db.clone())
            .update_status(&application.id, AppStatus::Running)
            .await?;

        send_log("Service installed successfully".to_string()).await;

        let _ = ws_broadcast.send(WsEvent::DeploymentStatus {
            deployment_id,
            app_id: application.id,
            status: DeploymentStatus::Running,
        });

        Ok(())
    }

    /// Cancel a running deployment
    pub async fn cancel_deployment(&self, deployment_id: &str) -> Result<bool> {
        let deployment_repo = DeploymentRepository::new(self.db.clone());
        let Some(deployment) = deployment_repo.find_by_id(deployment_id).await? else { return Ok(false) };
        if deployment.image_tag.ends_with(":compose") && deployment.status != DeploymentStatus::Queued {
            return Ok(false);
        }
        let cancelled = deployment_repo.cancel(deployment_id).await?;

        if cancelled {
            // Get deployment to find app_id
            if let Some(deployment) = deployment_repo.find_by_id(deployment_id).await? {
                let _ = self.ws_broadcast.send(WsEvent::DeploymentStatus {
                    deployment_id: deployment_id.to_string(),
                    app_id: deployment.application_id,
                    status: DeploymentStatus::Cancelled,
                });
            }
        }

        Ok(cancelled)
    }
}
