use anyhow::Result;
use sysinfo::System;
use std::path::Path;
use std::time::Duration;

const MB: u64 = 1024 * 1024;

pub struct ServerManager;

impl ServerManager {
    /// Measures this machine. `path` picks the disk to report. CPU use is the
    /// change between two readings, so this blocks for about 200 ms.
    pub fn local_stats(path: &Path) -> LocalStats {
        let mut system = System::new();
        system.refresh_memory();
        system.refresh_cpu_usage();
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        system.refresh_cpu_usage();
        let disk = disk_space(path);
        LocalStats {
            total_memory_mb: system.total_memory() / MB,
            used_memory_mb: system.used_memory() / MB,
            cpu_count: system.cpus().len() as u32,
            cpu_usage: system.global_cpu_usage(),
            total_disk_mb: disk.map(|(total, _)| total / MB),
            used_disk_mb: disk.map(|(_, used)| used / MB),
        }
    }

    /// Test SSH connection to a server (TCP connectivity check for MVP)
    pub async fn test_ssh_connection(
        host: &str,
        port: u16,
        _username: &str,
        _key_pem: Option<&str>,
    ) -> Result<bool> {
        // For MVP, just test TCP connectivity with 10s timeout
        // Full SSH handshake with russh can come later
        let addr = format!("{}:{}", host, port);

        match tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::TcpStream::connect(&addr)
        ).await {
            Ok(Ok(_)) => Ok(true),
            Ok(Err(_)) => Ok(false),
            Err(_) => Ok(false), // timeout
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct LocalStats {
    pub total_memory_mb: u64,
    pub used_memory_mb: u64,
    pub cpu_count: u32,
    /// Percent of all cores together, 0 to 100.
    pub cpu_usage: f32,
    /// Missing when the disk can't be read.
    pub total_disk_mb: Option<u64>,
    pub used_disk_mb: Option<u64>,
}

/// Total and used bytes of the disk that holds `path`. Space kept back for the
/// system counts as used, because nothing here can write to it.
fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let disk = rustix::fs::statvfs(path).ok()?;
    let total = disk.f_blocks.checked_mul(disk.f_frsize)?;
    let free = disk.f_bavail.checked_mul(disk.f_frsize)?;
    (total > 0).then(|| (total, total.saturating_sub(free)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_this_machine() {
        let stats = ServerManager::local_stats(&std::env::temp_dir());
        assert!(stats.cpu_count > 0);
        assert!((0.0..=100.0).contains(&stats.cpu_usage));
        assert!(stats.used_memory_mb > 0 && stats.used_memory_mb <= stats.total_memory_mb);
        let (total, used) = (stats.total_disk_mb.unwrap(), stats.used_disk_mb.unwrap());
        assert!(used > 0 && used <= total);
    }

    #[test]
    fn missing_path_has_no_disk() {
        assert!(disk_space(Path::new("/no/such/apprun/path")).is_none());
    }
}
