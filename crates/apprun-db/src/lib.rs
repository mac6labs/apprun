pub mod repositories;
pub mod backup;

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;
use tracing::info;

pub async fn create_pool(database_url: &str) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    info!("Database connected: {}", database_url);
    Ok(pool)
}

pub async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    // Check if _migrations table already exists (i.e. tracking was set up before)
    let tracking_exists: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='_migrations'",
    )
    .fetch_one(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _migrations (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TEXT NOT NULL DEFAULT (datetime('now'))
        )"
    )
    .execute(pool)
    .await?;

    let migrations: &[(&str, &str)] = &[
        ("001_initial", include_str!("../../../migrations/001_initial.sql")),
        ("002_webhooks", include_str!("../../../migrations/002_webhooks.sql")),
        ("003_health_check_results", include_str!("../../../migrations/003_health_check_results.sql")),
        ("004_settings", include_str!("../../../migrations/004_settings.sql")),
        ("005_resource_limits", include_str!("../../../migrations/005_resource_limits.sql")),
        ("006_template_apps", include_str!("../../../migrations/006_template_apps.sql")),
        ("007_wildcard_domains", include_str!("../../../migrations/007_wildcard_domains.sql")),
        ("008_administrator", include_str!("../../../migrations/008_administrator.sql")),
        ("009_processes", include_str!("../../../migrations/009_processes.sql")),
        ("010_gateway", include_str!("../../../migrations/010_gateway.sql")),
        ("011_workers_reports", include_str!("../../../migrations/011_workers_reports.sql")),
        ("012_credentials_sources", include_str!("../../../migrations/012_credentials_sources.sql")),
        ("013_reporting_details", include_str!("../../../migrations/013_reporting_details.sql")),
        ("014_auto_deploy", include_str!("../../../migrations/014_auto_deploy.sql")),
        ("015_resource_metrics", include_str!("../../../migrations/015_resource_metrics.sql")),
        ("016_caddy_daddy", include_str!("../../../migrations/016_caddy_daddy.sql")),
        ("017_delivery", include_str!("../../../migrations/017_delivery.sql")),
    ];

    // If tracking table was just created but the DB already has tables,
    // mark all existing migrations as applied to avoid re-running them.
    if !tracking_exists {
        let has_tables: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='users'",
        )
        .fetch_one(pool)
        .await?;

        if has_tables {
            for (name, _) in migrations.iter().take(7) {
                sqlx::query("INSERT INTO _migrations (name) VALUES (?)")
                    .bind(name)
                    .execute(pool)
                    .await?;
            }
            info!("Migrations up to date (existing database, tracking initialized)");
        }
    }

    for (name, migration_sql) in migrations {
        let already_applied: bool = sqlx::query_scalar(
            "SELECT COUNT(*) > 0 FROM _migrations WHERE name = ?",
        )
        .bind(name)
        .fetch_one(pool)
        .await?;

        if already_applied {
            continue;
        }

        if *name == "001_initial" {
            // The initial migration contains journal_mode, which SQLite only allows outside a transaction.
            for statement in migration_sql.split(';').map(str::trim).filter(|s| !s.is_empty()) { sqlx::query(statement).execute(pool).await?; }
            sqlx::query("INSERT INTO _migrations (name) VALUES (?)").bind(name).execute(pool).await?;
        } else {
            let mut tx=pool.begin().await?;
            for statement in migration_sql.split(';').map(str::trim).filter(|s| !s.is_empty()) { sqlx::query(statement).execute(&mut *tx).await?; }
            sqlx::query("INSERT INTO _migrations (name) VALUES (?)").bind(name).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        info!("Migration applied: {}", name);
    }

    info!("Migrations up to date");
    Ok(())
}

#[cfg(test)]
pub async fn test_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("Failed to create in-memory SQLite pool");
    run_migrations(&pool).await.expect("Migrations failed");
    pool
}

#[cfg(test)]
mod tests;
