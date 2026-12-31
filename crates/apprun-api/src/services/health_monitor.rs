use apprun_core::models::{ServerStatus, WsEvent};
use apprun_db::repositories::ServerRepository;
use apprun_server::ServerManager;
use sqlx::SqlitePool;
use std::time::Duration;
use tokio::sync::broadcast;
use tracing::{info, warn};

pub fn spawn_health_monitor(db: SqlitePool, ws_broadcast: broadcast::Sender<WsEvent>, secret:[u8;32], remote: bool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));

        loop {
            interval.tick().await;

            if let Err(e) = check_servers(&db, &ws_broadcast, &secret, remote).await {
                warn!("Health check error: {}", e);
            }
        }
    });

    info!("Health monitor started (30s interval)");
}

async fn check_servers(db: &SqlitePool, ws_broadcast: &broadcast::Sender<WsEvent>, secret:&[u8;32], remote: bool) -> anyhow::Result<()> {
    let repo = ServerRepository::new(db.clone());
    let servers = repo.list().await?;

    for server in servers.into_iter().filter(|s| s.is_local || remote) {
        let old_status = server.status.clone();

        let new_status = if server.is_local {
            // Local server is always online if Ployer is running
            ServerStatus::Online
        } else {
            let key=decode_key(server.ssh_key_encrypted.as_deref(),secret)?;
            if let (Some(raw),Some(key))=(server.ssh_key_encrypted.as_deref(),key.as_deref()) {if !raw.starts_with("enc:"){let encrypted=format!("enc:{}",apprun_core::crypto::encrypt(key,secret)?);sqlx::query("UPDATE servers SET ssh_key_encrypted=? WHERE id=? AND ssh_key_encrypted=?").bind(encrypted).bind(&server.id).bind(raw).execute(db).await?;}}
            // Test remote server connectivity
            match ServerManager::test_ssh_connection(
                &server.host,
                server.port,
                &server.username,
                key.as_deref(),
            )
            .await
            {
                Ok(reachable) => {
                    if reachable {
                        ServerStatus::Online
                    } else {
                        ServerStatus::Offline
                    }
                }
                Err(_) => ServerStatus::Offline,
            }
        };

        // Update if status changed
        if old_status != new_status {
            info!(
                "Server {} ({}): {} -> {}",
                server.name,
                server.id,
                old_status.as_str(),
                new_status.as_str()
            );

            repo.update_status(&server.id, new_status.clone(), chrono::Utc::now())
                .await?;

            // Broadcast WebSocket event
            let _ = ws_broadcast.send(WsEvent::ServerHealth {
                server_id: server.id.clone(),
                status: new_status,
            });
        }
    }

    Ok(())
}

pub fn decode_key(value:Option<&str>,secret:&[u8;32])->anyhow::Result<Option<String>>{value.map(|v|match v.strip_prefix("enc:"){Some(encrypted)=>apprun_core::crypto::decrypt(encrypted,secret),None=>Ok(v.into())}).transpose()}
