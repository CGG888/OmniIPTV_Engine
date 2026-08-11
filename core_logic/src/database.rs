//! SQLite database module for OmniIPTV Engine
//!
//! Simplified implementation using SQLite only for initial compilation.
//! PostgreSQL/MySQL support can be added later with separate compilation.

use sqlx::{Sqlite, Pool};
use sqlx::sqlite::SqlitePoolOptions;
use tracing::info;

/// Database configuration
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    pub url: String,
}

impl DatabaseConfig {
    pub fn new(url: &str) -> Self {
        Self { url: url.to_string() }
    }

    pub fn sqlite(path: &str) -> Self {
        Self::new(&format!("sqlite:{}?mode=rwc", path))
    }
}

/// Create SQLite connection pool
pub async fn create_pool(config: &DatabaseConfig) -> Result<Pool<Sqlite>, sqlx::Error> {
    info!("Connecting to SQLite: {}", config.url);

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&config.url)
        .await?;

    info!("SQLite connection established");
    Ok(pool)
}

/// Run database migrations
pub async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), sqlx::Error> {
    info!("Running database migrations...");

    // Create physical_streams table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS physical_streams (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            url TEXT NOT NULL,
            type TEXT NOT NULL DEFAULT 'multicast',
            status TEXT NOT NULL DEFAULT 'active',
            fail_count INTEGER NOT NULL DEFAULT 0,
            last_fail_time INTEGER,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Create logical_channels table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS logical_channels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            number INTEGER,
            epg_channel_id TEXT,
            sources TEXT NOT NULL DEFAULT '[]',
            active_source INTEGER,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Create epg_cache table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS epg_cache (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            program_name TEXT NOT NULL,
            start_time INTEGER NOT NULL,
            end_time INTEGER NOT NULL,
            description TEXT,
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Create timeshift_records table
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS timeshift_records (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id TEXT NOT NULL,
            start_time INTEGER NOT NULL,
            end_time INTEGER NOT NULL,
            file_path TEXT,
            status TEXT NOT NULL DEFAULT 'recording',
            created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Create index for faster EPG lookups
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_epg_channel_time ON epg_cache(channel_id, start_time)"
    )
    .execute(pool)
    .await?;

    info!("Database migrations completed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_create_pool() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("Failed to create test pool");
        assert!(!pool.is_closed());
    }

    #[tokio::test]
    async fn test_migrations() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("Failed to create test pool");
        run_migrations(&pool).await.expect("Migration failed");
    }
}
