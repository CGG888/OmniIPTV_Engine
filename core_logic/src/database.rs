//! Database module with multi-database support (SQLite, PostgreSQL, MySQL)

use sqlx::{Database, Pool, Postgres, MySql, Sqlite};
use std::str::FromStr;

/// Supported database backends
#[derive(Debug, Clone)]
pub enum DatabaseBackend {
    Sqlite(String),    // File path
    Postgres(String),   // Connection URL
    MySql(String),     // Connection URL
}

/// Database configuration
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub backend: DatabaseBackend,
    pub max_connections: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            backend: DatabaseBackend::Sqlite("/var/lib/omniiptv/omniiptv.db".to_string()),
            max_connections: 10,
        }
    }
}

/// Create a database pool based on configuration
pub async fn create_pool(config: &DatabaseConfig) -> Result<Pool<dyn Database>, sqlx::Error> {
    match &config.backend {
        DatabaseBackend::Sqlite(path) => {
            let database_url = format!("sqlite:{}?mode=rwc", path);
            sqlx::pool::PoolOptions::new()
                .max_connections(config.max_connections)
                .connect(&database_url)
                .await
        }
        DatabaseBackend::Postgres(url) => {
            sqlx::pool::PoolOptions::new()
                .max_connections(config.max_connections)
                .connect(url)
                .await
        }
        DatabaseBackend::MySql(url) => {
            sqlx::pool::PoolOptions::new()
                .max_connections(config.max_connections)
                .connect(url)
                .await
        }
    }
}

/// Database migrations
pub async fn run_migrations(pool: &Pool<dyn Database>) -> Result<(), sqlx::Error> {
    // Create tables (simplified - in production use sqlx-cli migrations)

    // Physical streams table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS physical_streams (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            url TEXT NOT NULL,
            bitrate INTEGER,
            status TEXT DEFAULT 'active',
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Logical channels table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS logical_channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            tvg_id TEXT,
            logo_url TEXT,
            fcc_mode TEXT DEFAULT 'LOCAL_BURST',
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Channel stream mappings (multi-source)
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS channel_stream_mappings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id INTEGER NOT NULL,
            stream_id INTEGER NOT NULL,
            priority INTEGER DEFAULT 1,
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
            FOREIGN KEY (channel_id) REFERENCES logical_channels(id),
            FOREIGN KEY (stream_id) REFERENCES physical_streams(id)
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Enable WAL mode for SQLite
    sqlx::query("PRAGMA journal_mode=WAL")
        .execute(pool)
        .await?;

    Ok(())
}
