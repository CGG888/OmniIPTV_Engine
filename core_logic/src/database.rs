//! SQLite database module for OmniIPTV Engine
//!
//! Simplified implementation using SQLite only for initial compilation.
//! PostgreSQL/MySQL support can be added later with separate compilation.

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Pool, Sqlite};
use tracing::{info, warn};

use crate::settings::ConfigError;

/// Default journal mode (`[database] journal_mode`).
pub fn default_journal_mode() -> String {
    "wal".to_string()
}

/// Default `synchronous` level (`[database] synchronous`).
pub fn default_synchronous() -> String {
    "normal".to_string()
}

/// Database configuration
///
/// Mirrors the `[database]` section of `config.toml`. Only the `sqlite` backend
/// is currently supported; other backends fail fast at pool creation rather than
/// silently falling back.
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Database backend: currently only `sqlite` is supported.
    pub backend: String,
    /// Filesystem path (or `:memory:`) for the SQLite database.
    pub path: String,
    /// Maximum number of connections in the pool.
    pub max_connections: u32,
    /// SQLite journal mode: `wal` (default) / `truncate` / `delete` / `persist`
    /// / `memory` / `off`.
    ///
    /// WAL turns a commit into one append + one fsync (much better on slow
    /// flash) but needs a shared-memory `-shm` file; on **JFFS2 / some overlay
    /// filesystems** — where many OpenWrt routers put `/root` and
    /// `/var/lib` — that is a known corruption risk. Use `truncate` there.
    #[serde(default = "default_journal_mode")]
    pub journal_mode: String,
    /// SQLite `synchronous` level: `normal` (default) / `full` / `extra` / `off`.
    /// `full` survives power loss with fewer guarantees lost, at the cost of
    /// more fsyncs; `off` is never appropriate for a gateway.
    #[serde(default = "default_synchronous")]
    pub synchronous: String,
}

impl DatabaseConfig {
    /// Construct a SQLite config for the given path, defaulting `max_connections` to 10.
    /// Kept for test ergonomics and backward compatibility.
    pub fn sqlite(path: &str) -> Self {
        Self {
            backend: "sqlite".to_string(),
            path: path.to_string(),
            max_connections: 10,
            journal_mode: default_journal_mode(),
            synchronous: default_synchronous(),
        }
    }

    /// Build the sqlx connection URL (e.g. `sqlite:/var/lib/omniiptv/omniiptv.db?mode=rwc`).
    pub fn to_url(&self) -> String {
        format!("sqlite:{}?mode=rwc", self.path)
    }

    /// Configured journal mode as sqlx's enum (validated in [`Self::validate`]).
    fn journal(&self) -> SqliteJournalMode {
        match self.journal_mode.trim().to_ascii_lowercase().as_str() {
            "delete" => SqliteJournalMode::Delete,
            "truncate" => SqliteJournalMode::Truncate,
            "persist" => SqliteJournalMode::Persist,
            "memory" => SqliteJournalMode::Memory,
            "off" => SqliteJournalMode::Off,
            _ => SqliteJournalMode::Wal,
        }
    }

    /// Configured `synchronous` level as sqlx's enum.
    fn sync(&self) -> SqliteSynchronous {
        match self.synchronous.trim().to_ascii_lowercase().as_str() {
            "full" => SqliteSynchronous::Full,
            "extra" => SqliteSynchronous::Extra,
            "off" => SqliteSynchronous::Off,
            _ => SqliteSynchronous::Normal,
        }
    }

    /// Validate the backend. Non-SQLite backends are rejected loudly.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.backend.eq_ignore_ascii_case("sqlite") {
            return Err(ConfigError::UnsupportedDatabaseBackend(
                self.backend.clone(),
            ));
        }
        // A typo'd journal mode would silently fall back to WAL — exactly the
        // setting a JFFS2 user is trying to get away from — so reject it.
        const MODES: [&str; 6] = ["wal", "truncate", "delete", "persist", "memory", "off"];
        let mode = self.journal_mode.trim().to_ascii_lowercase();
        if !MODES.contains(&mode.as_str()) {
            return Err(ConfigError::InvalidDatabaseSetting(format!(
                "journal_mode = \"{}\"（可选：{}）",
                self.journal_mode,
                MODES.join(" / ")
            )));
        }
        const SYNC: [&str; 4] = ["normal", "full", "extra", "off"];
        let sync = self.synchronous.trim().to_ascii_lowercase();
        if !SYNC.contains(&sync.as_str()) {
            return Err(ConfigError::InvalidDatabaseSetting(format!(
                "synchronous = \"{}\"（可选：{}）",
                self.synchronous,
                SYNC.join(" / ")
            )));
        }
        Ok(())
    }
}

/// Create SQLite connection pool
pub async fn create_pool(config: &DatabaseConfig) -> Result<Pool<Sqlite>, sqlx::Error> {
    config
        .validate()
        .map_err(|e| sqlx::Error::Configuration(e.into()))?;

    let url = config.to_url();
    info!("Connecting to SQLite: {}", url);

    // WAL + busy_timeout keep writes (channel delete/import, watchdog status
    // rows) from stalling behind each other on slow flash storage: WAL turns
    // one write into a single append + one fsync instead of a journaled
    // double-fsync commit, and busy_timeout turns lock contention into a short
    // wait instead of an immediate SQLITE_BUSY error.
    //
    // Both are configurable: WAL's `-shm` file is a known corruption risk on
    // JFFS2 / some overlay filesystems (see `DatabaseSettings`), so operators on
    // such flash can select `truncate`.
    let options = url
        .parse::<SqliteConnectOptions>()?
        .journal_mode(config.journal())
        .synchronous(config.sync())
        .busy_timeout(std::time::Duration::from_secs(5))
        .foreign_keys(true);

    let pool = SqlitePoolOptions::new()
        .max_connections(config.max_connections)
        .connect_with(options)
        .await?;

    info!("SQLite connection established");
    Ok(pool)
}

/// What [`recover_corrupt_file`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// Readable data was copied into a fresh database; the original is kept
    /// aside. `bytes` is the size of the salvaged file.
    Salvaged { quarantined: String, bytes: u64 },
    /// Nothing could be read: the original was moved aside and the normal boot
    /// path will create an empty database.
    Quarantined { quarantined: String },
}

/// True when a sqlx error means "the file is corrupt", not "the file is busy".
///
/// SQLite reports `SQLITE_CORRUPT` as code 11 / "database disk image is
/// malformed"; sqlx surfaces it as a plain `Database` error whose text carries
/// the code, so the text is what we can match on.
pub fn is_corruption(err: &sqlx::Error) -> bool {
    let text = err.to_string().to_ascii_lowercase();
    text.contains("malformed")
        || text.contains("code: 11")
        || text.contains("database disk image")
        || text.contains("file is not a database")
        || text.contains("database corruption")
}

/// Move `path` (plus its `-wal` / `-shm` / `-journal` companions) aside.
fn quarantine(path: &str) -> std::io::Result<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let target = format!("{path}.corrupt-{stamp}");
    std::fs::rename(path, &target)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let side = format!("{path}{suffix}");
        if std::path::Path::new(&side).exists() {
            let _ = std::fs::rename(&side, format!("{target}{suffix}"));
        }
    }
    Ok(target)
}

/// `PRAGMA quick_check` on a standalone file: is it a database SQLite trusts?
async fn file_is_sound(path: &str) -> bool {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true);
    let Ok(pool) = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
    else {
        return false;
    };
    let verdict: Result<String, _> = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_one(&pool)
        .await;
    pool.close().await;
    verdict
        .map(|v| v.eq_ignore_ascii_case("ok"))
        .unwrap_or(false)
}

/// Repair a corrupt SQLite file **without discarding it**.
///
/// The engine refuses to boot on `SQLITE_CORRUPT` (code 11) because every query
/// would keep failing. This is the documented way out (CLI `--db-repair`):
///
/// 1. `VACUUM INTO <path>.recovered` — SQLite rewrites every *readable* page
///    into a brand-new file, which salvages the data of a partially damaged
///    database (channels, EPG providers, settings);
/// 2. `PRAGMA quick_check` the result — a garbage copy is not accepted;
/// 3. move the original (`-wal`/`-shm` included) to `<path>.corrupt-<unix>`;
/// 4. put the salvaged copy in place, or leave nothing so the normal boot path
///    creates an empty database.
pub async fn recover_corrupt_file(path: &str) -> Result<Recovery, sqlx::Error> {
    let salvaged_path = format!("{path}.recovered");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let f = format!("{salvaged_path}{suffix}");
        if std::path::Path::new(&f).exists() {
            let _ = std::fs::remove_file(&f);
        }
    }

    // Read the damaged file with a single plain connection: no WAL pragma (that
    // would touch a `-shm` file of a database we already know is broken).
    let mut salvaged = false;
    let source = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false);
    match SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(source)
        .await
    {
        Ok(pool) => {
            let target = salvaged_path.replace('\'', "''");
            let vacuum = sqlx::query(&format!("VACUUM INTO '{target}'"))
                .execute(&pool)
                .await;
            pool.close().await;
            match vacuum {
                Ok(_) => salvaged = file_is_sound(&salvaged_path).await,
                Err(e) => warn!("VACUUM INTO failed ({}), nothing could be salvaged", e),
            }
        }
        Err(e) => warn!(
            "could not open the damaged database ({}), quarantining it",
            e
        ),
    }
    if !salvaged {
        let _ = std::fs::remove_file(&salvaged_path);
    }

    let quarantined = quarantine(path).map_err(sqlx::Error::Io)?;
    if salvaged {
        std::fs::rename(&salvaged_path, path).map_err(sqlx::Error::Io)?;
        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        info!(
            "salvaged database written to {} ({} bytes); original kept at {}",
            path, bytes, quarantined
        );
        Ok(Recovery::Salvaged { quarantined, bytes })
    } else {
        warn!(
            "no readable data in {}; it was kept as {} and a fresh database will be created",
            path, quarantined
        );
        Ok(Recovery::Quarantined { quarantined })
    }
}

/// Turn a database startup failure into something the operator can act on.
///
/// `SQLITE_CORRUPT` (code 11) has a documented one-flag recovery, while the raw
/// sqlx text ("error returned from database: (code: 11) database disk image is
/// malformed") says nothing about what to do next.
pub fn startup_error_message(err: &sqlx::Error, path: &str) -> String {
    if is_corruption(err) {
        return format!(
            "数据库文件损坏（SQLITE_CORRUPT，code 11）：{path}\n\
             ⟶ 修复：停掉引擎后执行一次\n\
             \x20    omniiptv-engine --config <你的 config.toml> --db-repair\n\
             \x20  它先把原文件改名保留为 {path}.corrupt-<时间戳>，再把可读页抢救进新库；\n\
             \x20  抢救不出数据时新建空库（频道与 EPG 需重新导入）。\n\
             ⟶ 若在 JFFS2 / overlay 闪存上反复出现：在 config.toml 的 [database] 设 \
             journal_mode = \"truncate\"（WAL 依赖 -shm 共享内存文件，这类闪存上易损），\
             并避免写入过程中断电。\n\
             原始错误：{err}"
        );
    }
    format!("Database error: {}", err)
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

    // Per-source play-result markers, recorded when a user actually plays a
    // channel from the console (probes are meaningless — only a real play
    // tells whether a source works). ok=1 success; ok=0 failure (+ err text).
    // data_state/data_at_ms additionally persist the no-data/stalled verdict
    // from the server watchdog so a channel that drains or a restart does not
    // lose the "this source had no data" history.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS channel_source_status (
            channel_id INTEGER NOT NULL,
            source_index INTEGER NOT NULL,
            ok INTEGER NOT NULL DEFAULT 0,
            err TEXT,
            at_ms INTEGER NOT NULL,
            data_state TEXT,
            data_at_ms INTEGER,
            PRIMARY KEY (channel_id, source_index)
        )
        "#,
    )
    .execute(pool)
    .await?;
    // Backfill the two data columns on databases created before this column
    // existed (idempotent: pragma_table_info is authoritative).
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('channel_source_status')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (col, decl) in [("data_state", "TEXT"), ("data_at_ms", "INTEGER")] {
        if !cols.iter().any(|c| c == col) {
            let _ = sqlx::query(&format!(
                "ALTER TABLE channel_source_status ADD COLUMN {} {}",
                col, decl
            ))
            .execute(pool)
            .await;
        }
    }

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

    // Configured IPTV interfaces (operator portal capture endpoints). One row
    // per portal page the engine can pull the account's `CTCSetConfig` channel
    // inventory from; the capture result is converted to M3U and merged through
    // the normal import path, never stored here.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS iptv_interfaces (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL DEFAULT '',
            url TEXT NOT NULL DEFAULT '',
            headers TEXT NOT NULL DEFAULT '',
            encoding TEXT NOT NULL DEFAULT 'auto',
            timeout_secs INTEGER NOT NULL DEFAULT 30,
            interval_min INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            import_domain TEXT NOT NULL DEFAULT '',
            tvg_id_field TEXT NOT NULL DEFAULT 'auto',
            group_rule TEXT NOT NULL DEFAULT 'auto',
            group_title TEXT NOT NULL DEFAULT '',
            logo_template TEXT NOT NULL DEFAULT '',
            catchup_template TEXT NOT NULL DEFAULT '',
            fcc_server TEXT NOT NULL DEFAULT '',
            region TEXT NOT NULL DEFAULT '',
            service_region TEXT NOT NULL DEFAULT '',
            portal_region TEXT NOT NULL DEFAULT 'gd',
            role TEXT NOT NULL DEFAULT 'official',
            label_template TEXT NOT NULL DEFAULT '{mode}-{quality}',
            fps_hd INTEGER NOT NULL DEFAULT 50,
            fps_sd INTEGER NOT NULL DEFAULT 25,
            replace_sources INTEGER NOT NULL DEFAULT 1,
            auth_mode TEXT NOT NULL DEFAULT 'simple',
            account TEXT NOT NULL DEFAULT '',
            password TEXT NOT NULL DEFAULT '',
            stb_mac TEXT NOT NULL DEFAULT '',
            stb_sn TEXT NOT NULL DEFAULT '',
            stb_ip TEXT NOT NULL DEFAULT '',
            stb_type TEXT NOT NULL DEFAULT '',
            stb_authenticator TEXT NOT NULL DEFAULT '',
            eds_url TEXT NOT NULL DEFAULT '',
            bind_interface TEXT NOT NULL DEFAULT '',
            dns_server TEXT NOT NULL DEFAULT '',
            seek_name TEXT NOT NULL DEFAULT '',
            seek_end_name TEXT NOT NULL DEFAULT '',
            seek_offset TEXT NOT NULL DEFAULT '',
            default_timezone TEXT NOT NULL DEFAULT '',
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0,
            last_fetch_at_ms INTEGER,
            last_fetch_ok INTEGER,
            last_fetch_error TEXT NOT NULL DEFAULT '',
            last_fetch_summary TEXT NOT NULL DEFAULT '',
            last_fetch_channels INTEGER NOT NULL DEFAULT 0,
            last_success_at_ms INTEGER,
            last_success_summary TEXT NOT NULL DEFAULT '',
            last_success_channels INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Data-driven operator portal profiles and the province/city/operator
    // support catalog. The engine code only implements generic auth/transport
    // primitives (`auth_kind`); concrete operators live in these rows and can
    // be edited from the console without rebuilding the binary.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS portal_profiles (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            operator TEXT NOT NULL DEFAULT 'telecom',
            platform TEXT NOT NULL DEFAULT '',
            auth_kind TEXT NOT NULL DEFAULT 'eds_oauth_des3',
            province_code TEXT NOT NULL DEFAULT '',
            config TEXT NOT NULL DEFAULT '{}',
            enabled INTEGER NOT NULL DEFAULT 1,
            builtin INTEGER NOT NULL DEFAULT 0,
            customized INTEGER NOT NULL DEFAULT 0,
            notes TEXT NOT NULL DEFAULT '',
            revision INTEGER NOT NULL DEFAULT 1,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;
    let pcols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('portal_profiles')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    if !pcols.iter().any(|c| c == "customized") {
        let _ = sqlx::query(
            "ALTER TABLE portal_profiles ADD COLUMN customized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(pool)
        .await;
    }
    let rcols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('portal_regions')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    if !rcols.iter().any(|c| c == "customized") {
        let _ = sqlx::query(
            "ALTER TABLE portal_regions ADD COLUMN customized INTEGER NOT NULL DEFAULT 0",
        )
        .execute(pool)
        .await;
    }
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS portal_regions (
            province_code TEXT NOT NULL,
            province_name TEXT NOT NULL,
            city_code TEXT NOT NULL,
            city_alias TEXT NOT NULL DEFAULT '',
            city_name TEXT NOT NULL,
            operator TEXT NOT NULL DEFAULT 'telecom',
            profile_id TEXT NOT NULL DEFAULT '',
            supported INTEGER NOT NULL DEFAULT 0,
            customized INTEGER NOT NULL DEFAULT 0,
            notes TEXT NOT NULL DEFAULT '',
            updated_at_ms INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (province_code, city_code, operator)
        )
        "#,
    )
    .execute(pool)
    .await?;
    // Data-driven line -> network interface bindings (province + city + operator).
    // `interface` is the primary egress; the optional per-role columns override
    // it for portal capture, multicast, unicast and FCC respectively.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS line_bindings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            line_key TEXT NOT NULL DEFAULT '',
            name TEXT NOT NULL DEFAULT '',
            province_code TEXT NOT NULL,
            city_code TEXT NOT NULL,
            operator TEXT NOT NULL DEFAULT 'telecom',
            level TEXT NOT NULL DEFAULT 'city',
            profile_id TEXT NOT NULL DEFAULT '',
            interface TEXT NOT NULL DEFAULT '',
            portal_interface TEXT NOT NULL DEFAULT '',
            multicast_interface TEXT NOT NULL DEFAULT '',
            unicast_interface TEXT NOT NULL DEFAULT '',
            fcc_interface TEXT NOT NULL DEFAULT '',
            priority INTEGER NOT NULL DEFAULT 100,
            enabled INTEGER NOT NULL DEFAULT 1,
            fallback_policy TEXT NOT NULL DEFAULT 'global',
            notes TEXT NOT NULL DEFAULT '',
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;
    // Additive columns for databases created by the first line-binding draft.
    let lcols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('line_bindings')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (col, ddl) in [
        ("line_key", "TEXT NOT NULL DEFAULT ''"),
        ("name", "TEXT NOT NULL DEFAULT ''"),
        ("fallback_policy", "TEXT NOT NULL DEFAULT 'global'"),
    ] {
        if !lcols.iter().any(|c| c == col) {
            let _ = sqlx::query(&format!("ALTER TABLE line_bindings ADD COLUMN {} {}", col, ddl))
                .execute(pool)
                .await;
        }
    }
    let _ = sqlx::query(
        "UPDATE line_bindings SET line_key = province_code || '-' || city_code || '-' || operator || '-' || level WHERE line_key = ''",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query("DROP INDEX IF EXISTS idx_line_bindings_key")
        .execute(pool)
        .await;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_line_bindings_key2
         ON line_bindings(line_key, level)",
    )
    .execute(pool)
    .await?;
    // Read-only national province/city catalog for the console's two-level
    // selectors (independent of which operators are currently supported).
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS region_catalog (
            province_code TEXT NOT NULL,
            province_name TEXT NOT NULL,
            city_code TEXT NOT NULL,
            city_name TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (province_code, city_code)
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS portal_profile_revisions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            profile_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            snapshot TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_portal_profile_revisions_pid
         ON portal_profile_revisions(profile_id, revision DESC)",
    )
    .execute(pool)
    .await?;
    // ── Operator data standard v3.2 schema (additive; six-tuple region key) ──
    // Dictionary tables + relation tables + profile metadata columns. Existing
    // rows keep working with empty defaults; old 3-key queries resolve the
    // default row (variant = '').
    let col_specs: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("portal_profiles", vec![
            ("canonical_id", "TEXT NOT NULL DEFAULT ''"),
            ("variant", "TEXT NOT NULL DEFAULT ''"),
            ("protocol_code", "TEXT NOT NULL DEFAULT ''"),
            ("brand", "TEXT NOT NULL DEFAULT ''"),
            ("status", "TEXT NOT NULL DEFAULT 'configured'"),
            ("config_ready", "INTEGER NOT NULL DEFAULT 1"),
            ("auth_kind_override", "INTEGER NOT NULL DEFAULT 0"),
            ("override_reason", "TEXT NOT NULL DEFAULT ''"),
            ("default_city_code", "TEXT NOT NULL DEFAULT ''"),
            ("seed_version", "INTEGER NOT NULL DEFAULT 0"),
            ("source_hash", "TEXT NOT NULL DEFAULT ''"),
        ]),
        ("portal_regions", vec![
            ("brand", "TEXT NOT NULL DEFAULT ''"),
            ("protocol_code", "TEXT NOT NULL DEFAULT ''"),
            ("variant", "TEXT NOT NULL DEFAULT ''"),
            ("placeholder", "INTEGER NOT NULL DEFAULT 0"),
            ("suggested_profile_id", "TEXT NOT NULL DEFAULT ''"),
        ]),
    ];
    for (table, cols) in col_specs {
        let cols_now: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT name FROM pragma_table_info('{table}')"
        ))
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for (col, ddl) in cols {
            if !cols_now.iter().any(|c| c == col) {
                let _ = sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"))
                    .execute(pool)
                    .await;
            }
        }
    }
    for ddl in [
        "CREATE TABLE IF NOT EXISTS protocols (
            code TEXT PRIMARY KEY,
            name TEXT NOT NULL DEFAULT '',
            auth_kind TEXT NOT NULL DEFAULT '',
            capabilities TEXT NOT NULL DEFAULT '[]',
            description TEXT NOT NULL DEFAULT '',
            deprecated INTEGER NOT NULL DEFAULT 0
        )",
        "CREATE TABLE IF NOT EXISTS hardware (
            code TEXT PRIMARY KEY,
            vendor TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            stb_type TEXT NOT NULL DEFAULT '',
            scope TEXT NOT NULL DEFAULT 'listed',
            description TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT ''
        )",
        "CREATE TABLE IF NOT EXISTS profile_protocols (
            profile_id TEXT NOT NULL,
            protocol_code TEXT NOT NULL,
            is_primary INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (profile_id, protocol_code)
        )",
        "CREATE TABLE IF NOT EXISTS profile_hardware (
            profile_id TEXT NOT NULL,
            hardware_code TEXT NOT NULL,
            PRIMARY KEY (profile_id, hardware_code)
        )",
        "CREATE TABLE IF NOT EXISTS profile_aliases (
            old_id TEXT PRIMARY KEY,
            new_id TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS portal_load_errors (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_path TEXT NOT NULL DEFAULT '',
            message TEXT NOT NULL DEFAULT '',
            created_at_ms INTEGER NOT NULL DEFAULT 0
        )",
    ] {
        let _ = sqlx::query(ddl).execute(pool).await;
    }
    // Upgrade portal_regions primary key from 3-tuple to 6-tuple when needed.
    {
    let mut conn = pool.acquire().await?;
    let region_sql: String = sqlx::query_scalar(
        "SELECT COALESCE(sql, '') FROM sqlite_master WHERE type='table' AND name='portal_regions'",
    )
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    if region_sql.contains("CREATE TABLE")
        && !region_sql.contains("PRIMARY KEY (province_code, city_code, operator, brand, protocol_code, variant)")
    {
        sqlx::query("DROP TABLE IF EXISTS portal_regions_new").execute(&mut *conn).await?;
        sqlx::query("DROP TABLE IF EXISTS portal_regions_old").execute(&mut *conn).await?;
        sqlx::query(
            "CREATE TABLE portal_regions_new (
                province_code TEXT NOT NULL,
                province_name TEXT NOT NULL,
                city_code TEXT NOT NULL,
                city_alias TEXT NOT NULL DEFAULT '',
                city_name TEXT NOT NULL,
                operator TEXT NOT NULL DEFAULT 'telecom',
                profile_id TEXT NOT NULL DEFAULT '',
                supported INTEGER NOT NULL DEFAULT 0,
                customized INTEGER NOT NULL DEFAULT 0,
                notes TEXT NOT NULL DEFAULT '',
                updated_at_ms INTEGER NOT NULL DEFAULT 0,
                brand TEXT NOT NULL DEFAULT '',
                protocol_code TEXT NOT NULL DEFAULT '',
                variant TEXT NOT NULL DEFAULT '',
                placeholder INTEGER NOT NULL DEFAULT 0,
                suggested_profile_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (province_code, city_code, operator, brand, protocol_code, variant)
            )",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO portal_regions_new
             (province_code, province_name, city_code, city_alias, city_name, operator, profile_id,
              supported, customized, notes, updated_at_ms, brand, protocol_code, variant, placeholder, suggested_profile_id)
             SELECT province_code, province_name, city_code, city_alias, city_name, operator, profile_id,
                    supported, customized, notes, updated_at_ms, brand, protocol_code, variant, placeholder, suggested_profile_id
             FROM portal_regions",
        )
        .execute(&mut *conn)
        .await?;
        sqlx::query("ALTER TABLE portal_regions RENAME TO portal_regions_old")
            .execute(&mut *conn)
            .await?;
        sqlx::query("ALTER TABLE portal_regions_new RENAME TO portal_regions")
            .execute(&mut *conn)
            .await?;
        sqlx::query("DROP TABLE portal_regions_old").execute(&mut *conn).await?;
    }
    }
    // Older builds created `iptv_interfaces` without the operator-auth columns;
    // SQLite has no `ADD COLUMN IF NOT EXISTS`, so migrate them in place.
    for (column, ddl) in [
        ("auth_mode", "TEXT NOT NULL DEFAULT 'simple'"),
        ("account", "TEXT NOT NULL DEFAULT ''"),
        ("password", "TEXT NOT NULL DEFAULT ''"),
        ("stb_mac", "TEXT NOT NULL DEFAULT ''"),
        ("stb_sn", "TEXT NOT NULL DEFAULT ''"),
        ("stb_ip", "TEXT NOT NULL DEFAULT ''"),
        ("stb_type", "TEXT NOT NULL DEFAULT ''"),
        ("stb_authenticator", "TEXT NOT NULL DEFAULT ''"),
        ("eds_url", "TEXT NOT NULL DEFAULT ''"),
        ("bind_interface", "TEXT NOT NULL DEFAULT ''"),
        // Portal hostname resolver: the router's own /etc/resolv.conf is owned by
        // other daemons (dnsmasq / Tailscale / VPN) and a broken one fails the
        // capture with an opaque "error sending request".
        ("dns_server", "TEXT NOT NULL DEFAULT ''"),
        ("label_template", "TEXT NOT NULL DEFAULT '{mode}-{quality}'"),
        ("fps_hd", "INTEGER NOT NULL DEFAULT 50"),
        ("fps_sd", "INTEGER NOT NULL DEFAULT 25"),
        ("replace_sources", "INTEGER NOT NULL DEFAULT 1"),
        // FCC server for multicast playback (`?fcc=<ip:port>`). Present in the
        // CREATE above, but databases created before the column existed need it
        // backfilled too or every interface read fails on the missing column.
        ("fcc_server", "TEXT NOT NULL DEFAULT ''"),
        // Optional broadcast region of the captured lineup. Empty keeps the
        // historical global/official behaviour; scoped imports are additive.
        ("region", "TEXT NOT NULL DEFAULT ''"),
        // Service region belongs to the account and selects which playlist
        // exports its sources feed. Existing rows inherit their captured region.
        ("service_region", "TEXT NOT NULL DEFAULT ''"),
        // Official portal profile: `gd` (Guangdong Telecom Huawei CTC
        // EDS/OAuth, the historical behaviour) or `hn` (Hunan Telecom Changde
        // ZTE/Mango private-network JSON portal). Existing rows keep `gd`.
        ("portal_region", "TEXT NOT NULL DEFAULT 'gd'"),
        // An interface is either an official portal account or a supplementary
        // regional playlist. The role determines source ownership during import.
        ("role", "TEXT NOT NULL DEFAULT 'official'"),
        // Refresh attempts can fail or be previews only; the last successful
        // applied snapshot must survive both without being overwritten.
        ("last_success_at_ms", "INTEGER"),
        ("last_success_summary", "TEXT NOT NULL DEFAULT ''"),
        ("last_success_channels", "INTEGER NOT NULL DEFAULT 0"),
        // Province / city / operator binding for the official portal profile.
        // Empty on legacy rows: resolved from `portal_region` at runtime.
        ("province_code", "TEXT NOT NULL DEFAULT ''"),
        ("city_code", "TEXT NOT NULL DEFAULT ''"),
        ("operator", "TEXT NOT NULL DEFAULT ''"),
        ("line_id", "INTEGER NOT NULL DEFAULT 0"),
        // Per-interface catch-up rewrite profile (P1-2): empty = inherit the
        // global `[timeshift]` value.
        ("seek_name", "TEXT NOT NULL DEFAULT ''"),
        ("seek_end_name", "TEXT NOT NULL DEFAULT ''"),
        ("seek_offset", "TEXT NOT NULL DEFAULT ''"),
        ("default_timezone", "TEXT NOT NULL DEFAULT ''"),
    ] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('iptv_interfaces') WHERE name = ?",
        )
        .bind(column)
        .fetch_one(pool)
        .await?;
        if exists == 0 {
            sqlx::query(&format!(
                "ALTER TABLE iptv_interfaces ADD COLUMN {} {}",
                column, ddl
            ))
            .execute(pool)
            .await?;
        }
    }
    // Supplement sources are external playlists: the capture egress is always
    // the public/default route. Earlier builds inherited the line's private
    // portal NIC (and portal DNS) into these rows, which made every fetch time
    // out. Clear those stale values; the line_id binding stays intact so
    // playback still uses the operator's private multicast/unicast/FCC NICs.
    sqlx::query(
        "UPDATE iptv_interfaces
            SET bind_interface = '', dns_server = ''
          WHERE LOWER(TRIM(role)) = 'supplement'
            AND (TRIM(bind_interface) <> '' OR TRIM(dns_server) <> '')",
    )
    .execute(pool)
    .await?;
    // Earlier builds recorded both previews and applied imports as a successful
    // fetch. Only the summaries below prove that an import was committed.
    sqlx::query(
        "UPDATE iptv_interfaces
            SET last_success_at_ms = last_fetch_at_ms,
                last_success_summary = last_fetch_summary,
                last_success_channels = last_fetch_channels
          WHERE last_fetch_ok = 1
            AND last_success_at_ms IS NULL
            AND (last_fetch_summary LIKE 'import:%' OR last_fetch_summary LIKE 'auto:%')",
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
        "CREATE INDEX IF NOT EXISTS idx_epg_channel_time ON epg_cache(channel_id, start_time)",
    )
    .execute(pool)
    .await?;

    // EPG/localization schema (iteration 1, additive & dormant until
    // `[epg].enabled` is on): provider/date columns on epg_cache for
    // multi-source bookkeeping and the per-(channel_id, provider, start_time)
    // uniqueness that backs the idempotent batch upsert; plus the runtime
    // provider registry, the manual/auto alias table and the logo registry.
    // Guarded ALTERs keep pre-existing databases booting (epg_cache is never
    // written today, so the unique index cannot hit legacy duplicates).
    let epg_cols: Vec<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('epg_cache')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (col, decl) in [("provider", "TEXT"), ("date", "TEXT")] {
        if !epg_cols.iter().any(|c| c == col) {
            let _ = sqlx::query(&format!(
                "ALTER TABLE epg_cache ADD COLUMN {} {}",
                col, decl
            ))
            .execute(pool)
            .await;
        }
    }
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_epg_cache_dedup
         ON epg_cache(channel_id, provider, start_time)",
    )
    .execute(pool)
    .await?;

    // EPG/logos data-source providers, editable at runtime (SQLite), never
    // read from the config file.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS epg_providers (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            kind TEXT NOT NULL DEFAULT 'xmltv',
            url TEXT NOT NULL,
            priority INTEGER NOT NULL DEFAULT 0,
            enabled INTEGER NOT NULL DEFAULT 1,
            timezone TEXT,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Conditional-request state per provider (iteration-1 close): last ETag /
    // Last-Modified from the upstream feed so a 304 short-circuits re-ingest.
    let prov_cols: Vec<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('epg_providers')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    for (col, decl) in [
        ("etag", "TEXT"),
        ("last_modified", "TEXT"),
        // Provider failure cooldown (iteration-3 #2): epoch ms until which the
        // auto round skips this mirror after a failed fetch (manual retries
        // ignore it). NULL/0 = no cooldown.
        ("cooldown_until_ms", "INTEGER"),
        // Per-provider schedule + source-sync linkage:
        // interval_min: 0 = manual/global daily times only; >0 = auto fetch
        // every N minutes. sync_after_source: third-party providers that
        // should run right after the operator EPG pass triggered by an
        // official source capture.
        ("interval_min", "INTEGER NOT NULL DEFAULT 0"),
        ("sync_after_source", "INTEGER NOT NULL DEFAULT 1"),
        ("last_fetch_at_ms", "INTEGER"),
        ("last_success_at_ms", "INTEGER"),
    ] {
        if !prov_cols.iter().any(|c| c == col) {
            let _ = sqlx::query(&format!(
                "ALTER TABLE epg_providers ADD COLUMN {} {}",
                col, decl
            ))
            .execute(pool)
            .await;
        }
    }

    // Channel -> upstream EPG key bindings (one channel may map to different
    // keys per provider, e.g. 湖南卫视 vs CCTV1 sources); manual rows written
    // by the console override matcher auto rows.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS epg_aliases (
            channel_pk INTEGER NOT NULL,
            provider TEXT NOT NULL,
            epg_key TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT 'auto',
            confidence REAL,
            at_ms INTEGER,
            PRIMARY KEY (channel_pk, provider, epg_key)
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Per-channel logo download state: avoids a stat() per request and lets
    // the channel list join out a status badge without touching the filesystem.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS logo_registry (
            channel_pk INTEGER PRIMARY KEY,
            std_key TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            src_url TEXT,
            bytes INTEGER,
            err TEXT,
            at_ms INTEGER
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Runtime settings (key/value), e.g. toggles persisted from the console.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Symbolic playback keys (additive; old binaries ignore these tables).
    // Keys are assigned once and persisted so re-imports, source reordering and
    // account-token rotation never change an already-exported URL:
    // - playback_channel_keys: channel_id -> channel key (`key` is the URL-safe
    //   unique route identity, see web_api::playback_catalog);
    // - playback_source_keys: (channel_id, fingerprint) -> source key, where the
    //   fingerprint covers scheme/host/port/path and non-sensitive identity
    //   fields but NOT volatile query values (accountinfo/fcc).
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS playback_channel_keys (
            channel_id INTEGER PRIMARY KEY,
            key TEXT NOT NULL UNIQUE,
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        )
        "#,
    )
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS playback_source_keys (
            channel_id INTEGER NOT NULL,
            fingerprint TEXT NOT NULL,
            source_key TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (channel_id, fingerprint),
            UNIQUE (channel_id, source_key)
        )
        "#,
    )
    .execute(pool)
    .await?;

    // Channel metadata for the console: display group and logo URL.
    // SQLite has no "ADD COLUMN IF NOT EXISTS", so inspect the table first.
    let cols: Vec<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM pragma_table_info('logical_channels')")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    if !cols.iter().any(|c| c == "group_name") {
        sqlx::query("ALTER TABLE logical_channels ADD COLUMN group_name TEXT")
            .execute(pool)
            .await?;
    }
    if !cols.iter().any(|c| c == "logo") {
        sqlx::query("ALTER TABLE logical_channels ADD COLUMN logo TEXT")
            .execute(pool)
            .await?;
    }
    // Import identity key (tvg-id → tvg-name → name, normalized) used by the
    // importer to match a channel across re-imports and overwrite it in place
    // instead of appending duplicates. NULL = legacy row (pre-column import).
    if !cols.iter().any(|c| c == "import_key") {
        sqlx::query("ALTER TABLE logical_channels ADD COLUMN import_key TEXT")
            .execute(pool)
            .await?;
    }
    // Per-channel FCC server for multicast playback (`?fcc=<ip:port>`). The
    // import/re-import path derives it from the captured URLs; the console edit
    // dialog can override it, which restamps the stored sources.
    if !cols.iter().any(|c| c == "fcc_server") {
        sqlx::query("ALTER TABLE logical_channels ADD COLUMN fcc_server TEXT NOT NULL DEFAULT ''")
            .execute(pool)
            .await?;
    }
    // User-protected channel metadata: a JSON array of canonical field names
    // (name/group/logo/tvg_id). Unlocked fields keep the historical refresh
    // semantics; locked fields survive official and manual playlist imports.
    if !cols.iter().any(|c| c == "meta_locks") {
        sqlx::query(
            "ALTER TABLE logical_channels ADD COLUMN meta_locks TEXT NOT NULL DEFAULT '[]'",
        )
        .execute(pool)
        .await?;
    }

    // Deletes target `number` (see delete_channel / delete_channels_batch);
    // index it so removal is a point lookup instead of a full table scan.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_logical_channels_number ON logical_channels(number)",
    )
    .execute(pool)
    .await?;

    normalize_legacy_quality_tags(pool).await?;

    info!("Database migrations completed");
    Ok(())
}

/// Normalize the pre-2026-12-27 default-source quality tail in stored channel
/// metadata: `组播-HD-50fps` / `单播-SD-25fps` become `组播-HD` / `单播-SD`.
///
/// Only the exact legacy default shape (`<组播|单播>-<UHD|HD|SD>-<digits>fps`)
/// is touched, so custom templates are left alone. The original text is kept
/// in `extra.portal_tag` when that key is still empty, and the retired
/// `extra.fps` metric is removed. Idempotent: a second run changes nothing.
/// Rows whose `sources` JSON is malformed are left untouched for the API's
/// normal tolerant parsing to handle.
async fn normalize_legacy_quality_tags(pool: &Pool<Sqlite>) -> Result<(), sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, sources FROM logical_channels
          WHERE sources LIKE '%fps%'",
    )
    .fetch_all(pool)
    .await?;
    let mut changed_rows = 0usize;
    for (id, raw) in rows {
        let Ok(mut sources) = serde_json::from_str::<Vec<Value>>(&raw) else {
            continue;
        };
        let mut changed = false;
        for source in &mut sources {
            let Some(extra) = source.get_mut("extra").and_then(Value::as_object_mut) else {
                continue;
            };
            if extra.remove("fps").is_some() {
                changed = true;
            }
            let Some(tag) = extra.get("tag").and_then(Value::as_str) else {
                continue;
            };
            let Some(normalized) = normalize_legacy_quality_tag(tag) else {
                continue;
            };
            let original = tag.trim();
            if original == normalized {
                continue;
            }
            let portal_empty = extra
                .get("portal_tag")
                .and_then(Value::as_str)
                .map(|v| v.trim().is_empty())
                .unwrap_or(true);
            if portal_empty {
                extra.insert("portal_tag".to_string(), json!(original));
            }
            extra.insert("tag".to_string(), json!(normalized));
            changed = true;
        }
        if !changed {
            continue;
        }
        let Ok(payload) = serde_json::to_string(&sources) else {
            continue;
        };
        sqlx::query("UPDATE logical_channels SET sources = ? WHERE id = ?")
            .bind(payload)
            .bind(id)
            .execute(pool)
            .await?;
        changed_rows += 1;
    }
    if changed_rows > 0 {
        info!(
            "Normalized legacy quality tags on {} channel(s)",
            changed_rows
        );
    }
    Ok(())
}

/// Strip the frame-rate suffix from the exact legacy default quality tail.
fn normalize_legacy_quality_tag(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let (prefix, suffix) = tag.rsplit_once('-')?;
    let digits = suffix.strip_suffix("fps")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut parts = prefix.split('-');
    let mode = parts.next()?;
    let quality = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    (matches!(mode, "组播" | "单播") && matches!(quality, "UHD" | "HD" | "SD"))
        .then(|| prefix.to_string())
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

    #[tokio::test]
    async fn supplement_rows_clear_private_fetch_egress_but_keep_line_binding() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("Failed to create test pool");
        run_migrations(&pool).await.expect("Migration failed");
        for (name, role) in [("supp", "supplement"), ("off", "official")] {
            sqlx::query(
                "INSERT INTO iptv_interfaces
                    (name, role, bind_interface, dns_server, line_id, updated_at_ms)
                 VALUES (?, ?, 'pppoe-IPTV', '10.0.0.1', 7, 1)",
            )
            .bind(name)
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        }
        run_migrations(&pool).await.expect("Second migration failed");
        let rows = sqlx::query_as::<_, (String, String, String, i64)>(
            "SELECT name, bind_interface, dns_server, line_id
               FROM iptv_interfaces ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("off".to_string(), "pppoe-IPTV".to_string(), "10.0.0.1".to_string(), 7),
                ("supp".to_string(), String::new(), String::new(), 7),
            ]
        );
    }

    #[tokio::test]
    async fn refresh_history_migration_backfills_only_applied_successes() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("Failed to create test pool");
        sqlx::query(
            "CREATE TABLE iptv_interfaces (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                last_fetch_at_ms INTEGER,
                last_fetch_ok INTEGER,
                last_fetch_error TEXT NOT NULL DEFAULT '',
                last_fetch_summary TEXT NOT NULL DEFAULT '',
                last_fetch_channels INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (at, ok, summary, channels) in [
            (1_000i64, 1i64, "import: added two channels", 2i64),
            (2_000, 1, "captured three channels", 3),
            (3_000, 0, "", 0),
        ] {
            sqlx::query(
                "INSERT INTO iptv_interfaces
                    (last_fetch_at_ms, last_fetch_ok, last_fetch_summary, last_fetch_channels)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(at)
            .bind(ok)
            .bind(summary)
            .bind(channels)
            .execute(&pool)
            .await
            .unwrap();
        }

        run_migrations(&pool).await.unwrap();
        run_migrations(&pool).await.unwrap();
        let rows = sqlx::query_as::<_, (i64, Option<i64>, String, i64)>(
            "SELECT id, last_success_at_ms, last_success_summary, last_success_channels
               FROM iptv_interfaces ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (1, Some(1_000), "import: added two channels".into(), 2),
                (2, None, String::new(), 0),
                (3, None, String::new(), 0),
            ]
        );
    }

    #[test]
    fn corruption_is_recognised_from_the_sqlx_text() {
        // The exact string a router produced:
        // `error returned from database: (code: 11) database disk image is malformed`
        let err = sqlx::Error::RowNotFound;
        assert!(!is_corruption(&err));
        assert!(is_corruption(&sqlx::Error::Protocol(
            "error returned from database: (code: 11) database disk image is malformed".into()
        )));
        assert!(is_corruption(&sqlx::Error::Protocol(
            "file is not a database".into()
        )));
    }

    #[test]
    fn journal_and_sync_settings_are_validated() {
        let mut cfg = DatabaseConfig::sqlite("/tmp/x.db");
        assert!(cfg.validate().is_ok()); // wal + normal
        cfg.journal_mode = "truncate".into();
        cfg.synchronous = "full".into();
        assert!(cfg.validate().is_ok());
        // A typo must not silently fall back to WAL — that is the very setting a
        // JFFS2 user is trying to leave behind.
        cfg.journal_mode = "wal2".into();
        assert!(cfg.validate().is_err());
        cfg.journal_mode = "wal".into();
        cfg.synchronous = "sometimes".into();
        assert!(cfg.validate().is_err());
        assert_eq!(cfg.journal(), SqliteJournalMode::Wal);
        assert_eq!(cfg.sync(), SqliteSynchronous::Normal);
    }

    /// The salvage path end to end: a sound database is rewritten into a fresh
    /// file, the original is kept aside, and the data survives.
    #[tokio::test]
    async fn recovery_salvages_a_readable_database_and_quarantines_the_original() {
        let dir = std::env::temp_dir().join(format!("omni-db-recover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omni.db");
        let p = path.to_str().unwrap();

        {
            let pool = create_pool(&DatabaseConfig::sqlite(p)).await.unwrap();
            run_migrations(&pool).await.unwrap();
            sqlx::query(
                "INSERT INTO logical_channels (channel_id, name, number, sources) \
                 VALUES ('c1', 'CCTV-1', 1, '[]')",
            )
            .execute(&pool)
            .await
            .unwrap();
            pool.close().await;
        }

        match recover_corrupt_file(p).await.unwrap() {
            Recovery::Salvaged { quarantined, bytes } => {
                assert!(bytes > 0);
                assert!(std::path::Path::new(&quarantined).exists());
            }
            other => panic!("expected a salvage, got {other:?}"),
        }

        // The database in place is usable and kept its row.
        let pool = create_pool(&DatabaseConfig::sqlite(p)).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM logical_channels")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file SQLite cannot read at all is quarantined so the engine can start
    /// on a fresh database instead of failing forever.
    #[tokio::test]
    async fn recovery_quarantines_an_unreadable_file() {
        let dir = std::env::temp_dir().join(format!("omni-db-garbage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("omni.db");
        let p = path.to_str().unwrap();
        std::fs::write(p, vec![0x5A; 64 * 1024]).unwrap();

        match recover_corrupt_file(p).await.unwrap() {
            Recovery::Quarantined { quarantined } => {
                assert!(std::path::Path::new(&quarantined).exists());
                // The path itself is now free for a fresh database.
                assert!(!std::path::Path::new(p).exists());
            }
            other => panic!("expected quarantine, got {other:?}"),
        }
        let pool = create_pool(&DatabaseConfig::sqlite(p)).await.unwrap();
        run_migrations(&pool).await.unwrap();
        pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legacy_default_quality_tags_drop_fps_and_keep_portal_tag() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("Failed to create test pool");
        run_migrations(&pool).await.expect("Migration failed");
        let sources = json!([
            {
                "url": "rtp://239.76.253.151:9000",
                "extra": {"tag": "组播-HD-50fps", "fps": 50.0, "width": 1920, "height": 1080}
            },
            {
                "url": "http://10.0.0.5:8080/live.m3u8",
                "extra": {"tag": "单播-SD-25fps", "portal_tag": "单播-SD-25fps"}
            },
            {
                "url": "rtsp://h/live.smil",
                "extra": {"tag": "自定义-HD-30fps"}
            },
            {
                "url": "http://h/custom",
                "extra": {"tag": "组播-UHD"}
            }
        ]);
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, sources) VALUES (?, ?, ?, ?)",
        )
        .bind("legacy-tags")
        .bind("测试频道")
        .bind(999i64)
        .bind(sources.to_string())
        .execute(&pool)
        .await
        .unwrap();
        // A malformed row must not abort the migration.
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, sources) VALUES (?, ?, ?, ?)",
        )
        .bind("bad-json")
        .bind("坏数据")
        .bind(998i64)
        .bind("not json fps")
        .execute(&pool)
        .await
        .unwrap();

        run_migrations(&pool).await.expect("second migration");
        let stored: String =
            sqlx::query_scalar("SELECT sources FROM logical_channels WHERE number = 999")
                .fetch_one(&pool)
                .await
                .unwrap();
        let parsed: Vec<Value> = serde_json::from_str(&stored).unwrap();
        // Legacy default tail loses the FPS suffix; the original wording is kept once.
        assert_eq!(parsed[0]["extra"]["tag"], json!("组播-HD"));
        assert_eq!(parsed[0]["extra"]["portal_tag"], json!("组播-HD-50fps"));
        assert!(parsed[0]["extra"].get("fps").is_none());
        assert_eq!(parsed[0]["extra"]["width"], json!(1920));
        // An existing portal_tag is never overwritten.
        assert_eq!(parsed[1]["extra"]["tag"], json!("单播-SD"));
        assert_eq!(parsed[1]["extra"]["portal_tag"], json!("单播-SD-25fps"));
        // Non-default wording is untouched.
        assert_eq!(parsed[2]["extra"]["tag"], json!("自定义-HD-30fps"));
        assert_eq!(parsed[3]["extra"]["tag"], json!("组播-UHD"));
        // Idempotent.
        run_migrations(&pool).await.expect("third migration");
        let again: String =
            sqlx::query_scalar("SELECT sources FROM logical_channels WHERE number = 999")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reparsed: Vec<Value> = serde_json::from_str(&again).unwrap();
        assert_eq!(reparsed, parsed);
    }
}
