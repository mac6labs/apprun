use super::DockerClient;
use anyhow::Result;
use bollard::container::{ListContainersOptions, LogOutput, LogsOptions};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
};

const ARCHIVE_TAIL: usize = 2_000;
const MAX_LOG_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeLogSource {
    pub id: String,
    pub name: String,
    pub process_id: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeLogLine {
    pub timestamp: String,
    pub stream: String,
    pub message: String,
}

pub(crate) struct RuntimeLogSettings {
    dir: PathBuf,
    retention_hours: u64,
    max_bytes: u64,
    lock: tokio::sync::Mutex<()>,
}

impl RuntimeLogSettings {
    pub(crate) fn from_env() -> Self {
        let dir = std::env::var_os("APPRUN_RUNTIME_LOG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if Path::new("/data").is_dir() {
                    PathBuf::from("/data/runtime-logs")
                } else {
                    std::env::temp_dir().join("apprun-runtime-logs")
                }
            });
        let retention_hours = std::env::var("APPRUN_RUNTIME_LOG_HOURS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(24)
            .clamp(1, 168);
        let max_bytes = std::env::var("APPRUN_RUNTIME_LOG_MAX_MB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(64)
            .clamp(1, 1024)
            * 1024
            * 1024;
        Self {
            dir,
            retention_hours,
            max_bytes,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    fn lifetime(&self) -> Duration {
        Duration::from_secs(self.retention_hours * 3600)
    }

    fn since(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(self.lifetime().as_secs()) as i64
    }

    fn path(&self, application: &str, container: &str) -> Option<PathBuf> {
        if safe_component(application) && safe_component(container) {
            Some(self.dir.join(application).join(format!("{container}.log")))
        } else {
            None
        }
    }

    async fn recent(&self, path: &Path) -> bool {
        fs::metadata(path)
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < self.lifetime())
    }
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl DockerClient {
    pub fn runtime_log_hours(&self) -> u64 {
        self.runtime_logs.retention_hours
    }

    /// Read a bounded recent tail directly from Docker. The daemon owns and
    /// rotates the active container's log files.
    pub async fn runtime_log_lines(
        &self,
        container: &str,
        tail: usize,
    ) -> Result<Vec<RuntimeLogLine>> {
        let tail = tail.clamp(1, ARCHIVE_TAIL);
        let options = LogsOptions::<String> {
            stdout: true,
            stderr: true,
            timestamps: true,
            since: self.runtime_logs.since(),
            tail: tail.to_string(),
            ..Default::default()
        };
        let mut stream = self.client.logs(container, Some(options));
        let mut lines = VecDeque::new();
        let mut bytes = 0;
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(output) = stream.next().await {
                let output = output?;
                let stream_name = match &output {
                    LogOutput::StdErr { .. } => "stderr",
                    LogOutput::StdOut { .. } => "stdout",
                    _ => "console",
                };
                let raw = output.as_ref();
                let clipped = &raw[..raw.len().min(16 * 1024)];
                let text = String::from_utf8_lossy(clipped);
                let (timestamp, message) = text.split_once(' ').unwrap_or(("", &text));
                let message = message.trim_end_matches(['\r', '\n']);
                let message = if raw.len() > clipped.len() {
                    format!("{message} … [truncated]")
                } else {
                    message.to_owned()
                };
                let line = RuntimeLogLine {
                    timestamp: timestamp.to_owned(),
                    stream: stream_name.to_owned(),
                    message,
                };
                bytes += line.message.len() + line.timestamp.len() + line.stream.len();
                lines.push_back(line);
                while lines.len() > tail || bytes > MAX_LOG_BYTES {
                    if let Some(old) = lines.pop_front() {
                        bytes -= old.message.len() + old.timestamp.len() + old.stream.len();
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        Ok(lines.into())
    }

    /// List active and stopped containers carrying this application's label.
    pub async fn runtime_log_sources(&self, application: &str) -> Result<Vec<RuntimeLogSource>> {
        let containers = self
            .client
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                filters: HashMap::from([(
                    "label".to_string(),
                    vec![format!("apprun.application={application}")],
                )]),
                ..Default::default()
            }))
            .await?;
        Ok(containers
            .into_iter()
            .filter_map(|container| {
                let id = container.id?;
                let labels = container.labels.unwrap_or_default();
                let name = labels
                    .get("apprun.service")
                    .cloned()
                    .or_else(|| container.names.and_then(|mut names| names.pop()))
                    .unwrap_or_else(|| id.clone());
                Some(RuntimeLogSource {
                    id,
                    name: name.trim_start_matches('/').to_owned(),
                    process_id: labels.get("apprun.process").cloned(),
                    status: container.state.unwrap_or_else(|| "unknown".to_owned()),
                })
            })
            .collect())
    }

    /// Keep a short snapshot when AppRun removes a managed container.
    pub(crate) async fn archive_runtime_logs(
        &self,
        container: &str,
        application_hint: Option<&str>,
        process_hint: Option<&str>,
    ) -> Result<()> {
        let inspected = self.inspect_container(container).await?;
        let Some(id) = inspected.id else {
            return Ok(());
        };
        let labels = inspected
            .config
            .and_then(|config| config.labels)
            .unwrap_or_default();
        let Some(application) = labels
            .get("apprun.application")
            .map(String::as_str)
            .or(application_hint)
        else {
            return Ok(());
        };
        if application_hint.is_some_and(|hint| hint != application) {
            return Ok(());
        }
        let Some(path) = self.runtime_logs.path(application, &id) else {
            return Ok(());
        };
        let lines = self.runtime_log_lines(&id, ARCHIVE_TAIL).await?;
        if lines.is_empty() {
            return Ok(());
        }
        let source = RuntimeLogSource {
            id,
            name: labels
                .get("apprun.service")
                .cloned()
                .or(inspected.name)
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_owned(),
            process_id: labels
                .get("apprun.process")
                .cloned()
                .or_else(|| process_hint.map(str::to_owned)),
            status: "archived".into(),
        };
        let _guard = self.runtime_logs.lock.lock().await;
        fs::create_dir_all(path.parent().expect("archive has parent")).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                &self.runtime_logs.dir,
                std::fs::Permissions::from_mode(0o700),
            )
            .await?;
        }
        let temporary = path.with_extension("tmp");
        let mut file = fs::File::create(&temporary).await?;
        file.write_all(&serde_json::to_vec(&source)?).await?;
        file.write_all(b"\n").await?;
        for line in lines {
            file.write_all(&serde_json::to_vec(&line)?).await?;
            file.write_all(b"\n").await?;
        }
        file.flush().await?;
        drop(file);
        fs::rename(temporary, path).await?;
        self.prune_runtime_logs_locked().await?;
        Ok(())
    }

    pub async fn archived_runtime_sources(
        &self,
        application: &str,
    ) -> Result<Vec<RuntimeLogSource>> {
        if !safe_component(application) {
            return Ok(Vec::new());
        }
        let dir = self.runtime_logs.dir.join(application);
        let mut files = match fs::read_dir(dir).await {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut sources = Vec::new();
        while let Some(entry) = files.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("log")
                || !entry.file_type().await?.is_file()
                || !self.runtime_logs.recent(&path).await
            {
                continue;
            }
            let Ok(file) = fs::File::open(path).await else {
                continue;
            };
            let mut reader = BufReader::new(file).lines();
            if let Some(line) = reader.next_line().await? {
                if let Ok(source) = serde_json::from_str::<RuntimeLogSource>(&line) {
                    sources.push(source);
                }
            }
        }
        Ok(sources)
    }

    pub async fn archived_runtime_lines(
        &self,
        application: &str,
        container: &str,
        tail: usize,
    ) -> Result<Vec<RuntimeLogLine>> {
        let Some(path) = self.runtime_logs.path(application, container) else {
            return Ok(Vec::new());
        };
        if !self.runtime_logs.recent(&path).await {
            return Ok(Vec::new());
        }
        let mut reader = match fs::File::open(path).await {
            Ok(file) => BufReader::new(file).lines(),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let _ = reader.next_line().await?; // Source metadata.
        let mut lines = VecDeque::new();
        let tail = tail.clamp(1, ARCHIVE_TAIL);
        while let Some(line) = reader.next_line().await? {
            if let Ok(log) = serde_json::from_str::<RuntimeLogLine>(&line) {
                lines.push_back(log);
                if lines.len() > tail {
                    lines.pop_front();
                }
            }
        }
        Ok(lines.into())
    }

    pub async fn prune_runtime_logs(&self) -> Result<()> {
        let _guard = self.runtime_logs.lock.lock().await;
        self.prune_runtime_logs_locked().await
    }

    async fn prune_runtime_logs_locked(&self) -> Result<()> {
        let mut folders = match fs::read_dir(&self.runtime_logs.dir).await {
            Ok(folders) => folders,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let mut retained = Vec::new();
        let mut total = 0u64;
        while let Some(folder) = folders.next_entry().await? {
            if !folder.file_type().await?.is_dir()
                || !safe_component(&folder.file_name().to_string_lossy())
            {
                continue;
            }
            let mut files = fs::read_dir(folder.path()).await?;
            while let Some(file) = files.next_entry().await? {
                let path = file.path();
                if !file.file_type().await?.is_file() {
                    continue;
                }
                let extension = path.extension().and_then(|value| value.to_str());
                if extension == Some("tmp") {
                    let _ = fs::remove_file(path).await;
                    continue;
                }
                if extension != Some("log") {
                    continue;
                }
                let metadata = file.metadata().await?;
                let modified = metadata.modified()?;
                if modified.elapsed().unwrap_or_default() >= self.runtime_logs.lifetime() {
                    let _ = fs::remove_file(path).await;
                } else {
                    total += metadata.len();
                    retained.push((modified, metadata.len(), path));
                }
            }
            let _ = fs::remove_dir(folder.path()).await;
        }
        retained.sort_by_key(|(modified, _, _)| *modified);
        for (_, length, path) in retained {
            if total <= self.runtime_logs.max_bytes {
                break;
            }
            if fs::remove_file(path).await.is_ok() {
                total = total.saturating_sub(length);
            }
        }
        Ok(())
    }
}
