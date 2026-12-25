use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Process {
    pub id: String,
    pub application_id: String,
    pub name: String,
    pub kind: String,
    pub mode: String,
    pub command: Option<String>,
    pub container_port: Option<i64>,
    pub desired_replicas: i64,
    pub enabled: bool,
    pub health_path: String,
    pub cpu_limit: Option<f64>,
    pub memory_limit: Option<i64>,
    pub schedule: Option<String>,
    pub timezone: String,
    pub timeout_seconds: i64,
    pub restart_policy: String,
    pub stop_grace_seconds: i64,
    pub active_release_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Replica {
    pub id: String,
    pub process_id: String,
    pub release_id: String,
    pub container_id: String,
    pub address: Option<String>,
    pub status: String,
    pub started_at: i64,
    pub restart_count: i64,
}
