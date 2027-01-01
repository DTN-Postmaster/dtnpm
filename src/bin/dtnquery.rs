use clap::{Parser, Subcommand};
#[cfg(test)]
use hardy_bpa::bundle::StoredBundleRef;
use hardy_bpa::bundle::{BundleStatus, StoredBundle};
use hardy_bpv7::bundle::Id as Bpv7Id;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::path::PathBuf;

/// A simple Bundle Protocol 7 Query Utility for Delay Tolerant Networking interacting with Hardy
#[derive(Parser, Debug)]
#[clap(version, author, long_about = None)]
struct Args {
    /// Local gRPC/web port (unused, kept for dtn7 CLI compatibility)
    #[clap(short, long, default_value_t = 3000)]
    port: u16,

    /// Use IPv6 (unused, kept for dtn7 CLI compatibility)
    #[clap(short = '6', long)]
    ipv6: bool,

    /// Path to the Hardy config file, overriding default location
    #[clap(short, long)]
    config: Option<PathBuf>,

    #[clap(subcommand)]
    cmd: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// List registered endpoint IDs
    Eids,
    /// List known peers
    Peers,
    /// List bundles on node
    Bundles {
        /// Verbose output includes bundle destination
        #[clap(short, long)]
        verbose: bool,
        /// Just print hash digest of bundles known
        #[clap(short, long)]
        digest: bool,
        /// Filter for bundles with source or destination address
        #[clap(short, long)]
        addr: Option<String>,
        /// Maximum number of matching bundles to return
        #[clap(long)]
        limit: Option<usize>,
    },
    /// List bundles status in store
    Store {
        /// Maximum number of bundles to return
        #[clap(long)]
        limit: Option<usize>,
    },
    /// General dtnd info
    Info,
    /// Local node id
    Nodeid,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct HardyConfig {
    #[serde(default)]
    node_ids: Vec<String>,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    callsign: Option<String>,
    #[serde(default)]
    storage: StorageConfig,
}

impl Default for HardyConfig {
    fn default() -> Self {
        Self {
            node_ids: vec!["ipn:1.0".to_string(), "dtn://localhost/".to_string()],
            node_id: None,
            callsign: None,
            storage: StorageConfig::default(),
        }
    }
}

impl HardyConfig {
    fn effective_node_id(&self) -> Option<String> {
        if let Some(ref id) = self.node_id {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(first) = self.node_ids.first() {
            return Some(first.clone());
        }
        if let Some(ref cs) = self.callsign {
            let trimmed = cs.trim();
            if !trimmed.is_empty() {
                return Some(format!("dtn://{}/", trimmed.to_ascii_lowercase()));
            }
        }
        None
    }
}

#[derive(Debug, serde::Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
struct StorageConfig {
    #[serde(default)]
    metadata: Option<MetadataConfig>,
    #[serde(flatten)]
    ham: dtnpm_core::config::StorageConfig,
}

fn sqlite_from_path(path: PathBuf) -> MetadataConfig {
    let db_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let db_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bundles.db")
        .to_string();
    MetadataConfig::Sqlite { db_dir, db_name }
}

impl StorageConfig {
    fn effective_metadata(&self) -> MetadataConfig {
        if let Some(ref m) = self.metadata {
            return match m {
                MetadataConfig::Sqlite { db_dir, db_name } => MetadataConfig::Sqlite {
                    db_dir: dtnpm_core::config::expand_tilde(db_dir),
                    db_name: db_name.clone(),
                },
                other => other.clone(),
            };
        }
        if self.ham.in_memory {
            return MetadataConfig::Memory;
        }
        if self.ham.data_dir.is_some() || self.ham.sqlite_path.is_some() {
            let mut ham = self.ham.clone();
            if let Some(ref mut d) = ham.data_dir {
                *d = dtnpm_core::config::expand_tilde(d);
            }
            if let Some(ref mut p) = ham.sqlite_path {
                *p = dtnpm_core::config::expand_tilde(p);
            }
            return sqlite_from_path(ham.effective_db_path());
        }
        let default_db = dtnpm_core::config::StorageConfig::default().effective_db_path();
        if default_db.exists() {
            return sqlite_from_path(default_db);
        }
        MetadataConfig::default()
    }
}

#[derive(Clone, serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum MetadataConfig {
    #[serde(rename = "memory")]
    Memory,
    #[serde(rename = "sqlite")]
    Sqlite {
        #[serde(default = "default_db_dir", rename = "db-dir")]
        db_dir: PathBuf,
        #[serde(default = "default_db_name", rename = "db-name")]
        db_name: String,
    },
    #[serde(rename = "postgres")]
    Postgres {
        #[serde(rename = "database-url")]
        database_url: String,
    },
}

impl std::fmt::Debug for MetadataConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory => f.write_str("Memory"),
            Self::Sqlite { db_dir, db_name } => f
                .debug_struct("Sqlite")
                .field("db_dir", db_dir)
                .field("db_name", db_name)
                .finish(),
            Self::Postgres { .. } => f
                .debug_struct("Postgres")
                .field("database_url", &"[REDACTED]")
                .finish(),
        }
    }
}

impl Default for MetadataConfig {
    fn default() -> Self {
        MetadataConfig::Sqlite {
            db_dir: default_db_dir(),
            db_name: default_db_name(),
        }
    }
}

fn default_db_name() -> String {
    "metadata.db".to_string()
}

fn default_db_dir() -> PathBuf {
    directories::ProjectDirs::from("dtn", "Hardy", "hardy-sqlite-storage").map_or_else(
        || {
            #[cfg(unix)]
            return PathBuf::from("/var/spool/hardy-sqlite-storage");
            #[cfg(not(unix))]
            return PathBuf::from(".");
        },
        |dirs| dirs.cache_dir().to_path_buf(),
    )
}

fn resolve_config(explicit_path: Option<PathBuf>) -> HardyConfig {
    let (config_file, is_required) = if let Some(path) = explicit_path {
        (path, true)
    } else if let Ok(env_val) = std::env::var("HARDY_BPA_SERVER_CONFIG_FILE") {
        (PathBuf::from(env_val), true)
    } else if let Ok(env_val) = std::env::var("DTNPM_CONFIG") {
        (PathBuf::from(env_val), true)
    } else if let Some(dtnpm_cfg) = dtnpm_core::config::HamConfig::find_config(None) {
        (dtnpm_cfg, false)
    } else {
        #[cfg(unix)]
        let path = PathBuf::from("/etc/hardy/bpa");
        #[cfg(not(unix))]
        let path = PathBuf::from("bpa");
        (path, false)
    };

    let builder = ::config::Config::builder();
    let builder = if config_file.extension().is_some() {
        builder.add_source(::config::File::from(config_file).required(is_required))
    } else {
        builder.add_source(
            ::config::File::with_name(&config_file.to_string_lossy()).required(is_required),
        )
    };

    let builder = builder.add_source(
        ::config::Environment::with_prefix("HARDY_BPA_SERVER")
            .prefix_separator("_")
            .separator("__")
            .convert_case(::config::Case::Kebab)
            .try_parsing(true),
    );

    match builder.build() {
        Ok(config_val) => match config_val.try_deserialize::<HardyConfig>() {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("Warning: Failed to deserialize config: {e}. Using defaults.");
                HardyConfig::default()
            }
        },
        Err(e) => {
            if is_required {
                eprintln!("Error: Failed to load required config file: {e}");
                std::process::exit(1);
            } else {
                HardyConfig::default()
            }
        }
    }
}

#[derive(Debug, Clone)]
struct BundleInfo {
    id: String,
    source: String,
    destination: String,
    creation_time: u64,
    size: usize,
    status: &'static str,
}

fn escape_sql_like(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 4);
    escaped.push('%');
    for ch in raw.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped.push('%');
    escaped
}

fn map_sqlite_status(status_code: i64) -> &'static str {
    match status_code {
        0 => "New",
        1 => "Waiting",
        2 => "ForwardPending",
        3 => "AduFragment",
        4 => "Dispatching",
        5 => "WaitingForService",
        _ => "Unknown",
    }
}

fn map_pg_status(status_str: &str) -> &'static str {
    match status_str {
        "new" => "New",
        "waiting" => "Waiting",
        "forward_pending" => "ForwardPending",
        "adu_fragment" => "AduFragment",
        "dispatching" => "Dispatching",
        "waiting_for_service" => "WaitingForService",
        _ => "Unknown",
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonCounts {
    incoming: usize,
    outgoing: usize,
}

fn query_sqlite_counts(db_path: &std::path::Path) -> anyhow::Result<DaemonCounts> {
    let conn = Connection::open(db_path)?;
    let mut stmt = conn.prepare(
        "SELECT status_code, COUNT(*) FROM bundles WHERE bundle IS NOT NULL GROUP BY status_code",
    )?;
    let rows = stmt.query_map([], |row| {
        let code: i64 = row.get(0)?;
        let cnt: i64 = row.get(1)?;
        Ok((code, cnt))
    })?;

    let mut counts = DaemonCounts::default();
    for r in rows {
        let (code, cnt) = r?;
        let n = usize::try_from(cnt.max(0)).unwrap_or(usize::MAX);
        match map_sqlite_status(code) {
            "New" | "Waiting" | "WaitingForService" => {
                counts.incoming = counts.incoming.saturating_add(n);
            }
            "ForwardPending" | "Dispatching" => {
                counts.outgoing = counts.outgoing.saturating_add(n);
            }
            _ => {}
        }
    }
    Ok(counts)
}

async fn query_postgres_counts(database_url: &str) -> anyhow::Result<DaemonCounts> {
    let pool = PgPool::connect(database_url).await?;
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT metadata.status::text, COUNT(*) FROM bundles JOIN metadata ON bundles.id = metadata.id GROUP BY metadata.status",
    )
    .fetch_all(&pool)
    .await?;

    let mut counts = DaemonCounts::default();
    for (status_str, cnt) in rows {
        let n = usize::try_from(cnt.max(0)).unwrap_or(usize::MAX);
        match map_pg_status(&status_str) {
            "New" | "Waiting" | "WaitingForService" => {
                counts.incoming = counts.incoming.saturating_add(n);
            }
            "ForwardPending" | "Dispatching" => {
                counts.outgoing = counts.outgoing.saturating_add(n);
            }
            _ => {}
        }
    }
    Ok(counts)
}

fn query_sqlite(
    db_path: &std::path::Path,
    addr_filter: Option<&str>,
    limit: Option<usize>,
) -> anyhow::Result<Vec<BundleInfo>> {
    let conn = Connection::open(db_path)?;
    let mut list = Vec::new();

    let parse_row =
        |id_bytes: Vec<u8>, bundle_bytes: Vec<u8>, status_code: i64| -> Option<BundleInfo> {
            let bpv7_id: Bpv7Id = serde_json::from_slice(&id_bytes).ok()?;
            let stored: StoredBundle = serde_json::from_slice(&bundle_bytes).ok()?;
            let bpa_bundle = stored.into_bundle(BundleStatus::New);
            let source = bpv7_id.source.to_string();
            let dest_eid = bpa_bundle.bpv7.primary.destination.to_string();
            if let Some(filter_addr) = addr_filter
                && !source.contains(filter_addr)
                && !dest_eid.contains(filter_addr)
            {
                return None;
            }
            let size = bpa_bundle
                .bpv7
                .blocks
                .values()
                .map(|b| b.extent.end)
                .max()
                .unwrap_or(0);
            let creation_time = bpv7_id
                .timestamp
                .creation_time()
                .map_or(0, |t| t.millisecs());
            Some(BundleInfo {
                id: bpv7_id.to_key(),
                source,
                destination: dest_eid,
                creation_time,
                size: usize::try_from(size).unwrap_or(usize::MAX),
                status: map_sqlite_status(status_code),
            })
        };

    if let Some(addr) = addr_filter {
        let pattern = escape_sql_like(addr);
        let mut stmt = conn.prepare(
            "SELECT bundle_id, bundle, status_code FROM bundles \
             WHERE bundle IS NOT NULL \
             AND (CAST(bundle_id AS TEXT) LIKE ?1 ESCAPE '\\' OR CAST(bundle AS TEXT) LIKE ?1 ESCAPE '\\')",
        )?;
        let rows = stmt.query_map([pattern], |row| {
            let id_bytes: Vec<u8> = row.get(0)?;
            let bundle_bytes: Vec<u8> = row.get(1)?;
            let status_code: i64 = row.get(2)?;
            Ok((id_bytes, bundle_bytes, status_code))
        })?;
        for r in rows {
            let (id_bytes, bundle_bytes, status_code) = r?;
            if let Some(info) = parse_row(id_bytes, bundle_bytes, status_code) {
                list.push(info);
                if limit.is_some_and(|max| list.len() >= max) {
                    break;
                }
            }
        }
    } else if let Some(max) = limit {
        let sql_limit = i64::try_from(max).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(
            "SELECT bundle_id, bundle, status_code FROM bundles WHERE bundle IS NOT NULL LIMIT ?1",
        )?;
        let rows = stmt.query_map([sql_limit], |row| {
            let id_bytes: Vec<u8> = row.get(0)?;
            let bundle_bytes: Vec<u8> = row.get(1)?;
            let status_code: i64 = row.get(2)?;
            Ok((id_bytes, bundle_bytes, status_code))
        })?;
        for r in rows {
            let (id_bytes, bundle_bytes, status_code) = r?;
            if let Some(info) = parse_row(id_bytes, bundle_bytes, status_code) {
                list.push(info);
            }
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT bundle_id, bundle, status_code FROM bundles WHERE bundle IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            let id_bytes: Vec<u8> = row.get(0)?;
            let bundle_bytes: Vec<u8> = row.get(1)?;
            let status_code: i64 = row.get(2)?;
            Ok((id_bytes, bundle_bytes, status_code))
        })?;
        for r in rows {
            let (id_bytes, bundle_bytes, status_code) = r?;
            if let Some(info) = parse_row(id_bytes, bundle_bytes, status_code) {
                list.push(info);
            }
        }
    }

    Ok(list)
}

async fn query_postgres(
    database_url: &str,
    addr_filter: Option<&str>,
    limit: Option<usize>,
) -> anyhow::Result<Vec<BundleInfo>> {
    let pool = PgPool::connect(database_url).await?;
    let rows = if let Some(addr) = addr_filter {
        let pattern = escape_sql_like(addr);
        sqlx::query_as::<_, (String, String, Vec<u8>)>(
            "SELECT bundles.bundle_id, metadata.status::text, metadata.bundle \
             FROM bundles \
             JOIN metadata ON bundles.id = metadata.id \
             WHERE bundles.bundle_id LIKE $1 ESCAPE '\\' OR convert_from(metadata.bundle, 'UTF8') LIKE $1 ESCAPE '\\'",
        )
        .bind(pattern)
        .fetch_all(&pool)
        .await?
    } else if let Some(max) = limit {
        let sql_limit = i64::try_from(max).unwrap_or(i64::MAX);
        sqlx::query_as::<_, (String, String, Vec<u8>)>(
            "SELECT bundles.bundle_id, metadata.status::text, metadata.bundle \
             FROM bundles \
             JOIN metadata ON bundles.id = metadata.id \
             LIMIT $1",
        )
        .bind(sql_limit)
        .fetch_all(&pool)
        .await?
    } else {
        sqlx::query_as::<_, (String, String, Vec<u8>)>(
            "SELECT bundles.bundle_id, metadata.status::text, metadata.bundle \
             FROM bundles \
             JOIN metadata ON bundles.id = metadata.id",
        )
        .fetch_all(&pool)
        .await?
    };

    let mut list = Vec::new();
    for (id_str, status_str, json_bytes) in rows {
        let bpv7_id = match Bpv7Id::from_key(&id_str) {
            Ok(parsed_id) => parsed_id,
            Err(_) => continue,
        };
        let stored: StoredBundle = match serde_json::from_slice(&json_bytes) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let bpa_bundle = stored.into_bundle(BundleStatus::New);
        let source = bpv7_id.source.to_string();
        let dest_eid = bpa_bundle.bpv7.primary.destination.to_string();
        if let Some(filter_addr) = addr_filter
            && !source.contains(filter_addr)
            && !dest_eid.contains(filter_addr)
        {
            continue;
        }
        let size = bpa_bundle
            .bpv7
            .blocks
            .values()
            .map(|b| b.extent.end)
            .max()
            .unwrap_or(0);

        let creation_time = bpv7_id
            .timestamp
            .creation_time()
            .map_or(0, |t| t.millisecs());

        list.push(BundleInfo {
            id: id_str,
            source,
            destination: dest_eid,
            creation_time,
            size: usize::try_from(size).unwrap_or(usize::MAX),
            status: map_pg_status(&status_str),
        });
        if limit.is_some_and(|max| list.len() >= max) {
            break;
        }
    }

    Ok(list)
}

async fn load_bundles_info(
    config: &HardyConfig,
    addr_filter: Option<&str>,
    limit: Option<usize>,
) -> Vec<BundleInfo> {
    match config.storage.effective_metadata() {
        MetadataConfig::Memory => {
            eprintln!("BPA is configured with in-memory storage. No offline database to query.");
            Vec::new()
        }
        MetadataConfig::Sqlite { db_dir, db_name } => {
            let db_path = db_dir.join(db_name);
            if !db_path.exists() {
                eprintln!(
                    "Warning: SQLite database file not found at {}. Returning empty.",
                    db_path.display()
                );
                Vec::new()
            } else {
                match query_sqlite(&db_path, addr_filter, limit) {
                    Ok(list) => list,
                    Err(e) => {
                        eprintln!("Error querying SQLite database: {e}");
                        Vec::new()
                    }
                }
            }
        }
        MetadataConfig::Postgres { database_url } => {
            match query_postgres(&database_url, addr_filter, limit).await {
                Ok(list) => list,
                Err(e) => {
                    eprintln!("Error querying PostgreSQL database: {e}");
                    Vec::new()
                }
            }
        }
    }
}

async fn load_daemon_counts(config: &HardyConfig) -> DaemonCounts {
    match config.storage.effective_metadata() {
        MetadataConfig::Memory => {
            eprintln!("BPA is configured with in-memory storage. No offline database to query.");
            DaemonCounts::default()
        }
        MetadataConfig::Sqlite { db_dir, db_name } => {
            let db_path = db_dir.join(db_name);
            if !db_path.exists() {
                eprintln!(
                    "Warning: SQLite database file not found at {}. Returning empty.",
                    db_path.display()
                );
                DaemonCounts::default()
            } else {
                match query_sqlite_counts(&db_path) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("Error querying SQLite database: {e}");
                        DaemonCounts::default()
                    }
                }
            }
        }
        MetadataConfig::Postgres { database_url } => {
            match query_postgres_counts(&database_url).await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Error querying PostgreSQL database: {e}");
                    DaemonCounts::default()
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = resolve_config(args.config);

    match &args.cmd {
        Commands::Nodeid => {
            println!("Local node ID:");
            if let Some(first_id) = config.effective_node_id() {
                println!("{}", first_id);
            } else {
                println!("dtn:none");
            }
        }
        Commands::Eids => {
            println!("Listing registered endpoint IDs:");
            println!(
                "Information not available: dynamic endpoint registrations are kept in memory by the Hardy BPA server."
            );
            println!(
                "Upstream Hardy BPA does not yet expose a gRPC query RPC for registered EIDs."
            );
        }
        Commands::Peers => {
            println!("Listing of known peers:");
            println!(
                "Information not available: active peer discovery tables are kept in memory by the Hardy BPA server."
            );
            println!("Upstream Hardy BPA does not yet expose a gRPC query RPC for active peers.");
        }
        Commands::Store { limit } => {
            let bundles_info = load_bundles_info(&config, None, *limit).await;
            println!("Listing of bundles status in store:");
            let status_list: Vec<String> = bundles_info
                .iter()
                .map(|b| format!("{} {{{}}}", b.id, b.status))
                .collect();
            println!("{}", serde_json::to_string_pretty(&status_list)?);
        }
        Commands::Info => {
            println!("Daemon info:");
            let counts = load_daemon_counts(&config).await;
            let stats = serde_json::json!({
                "incoming": counts.incoming,
                "dups": 0,
                "outgoing": counts.outgoing,
                "delivered": 0,
                "broken": 0
            });
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
        Commands::Bundles {
            verbose,
            digest,
            addr,
            limit,
        } => {
            let filtered = load_bundles_info(&config, addr.as_deref(), *limit).await;
            println!("Listing of bundles in store:");

            if *digest {
                let mut ids: Vec<String> = filtered.iter().map(|b| b.id.clone()).collect();
                ids.sort();
                let mut hasher = Sha256::new();
                for id in ids {
                    hasher.update(id.as_bytes());
                }
                let hash_str = format!("{:x}", hasher.finalize());
                println!("{}", hash_str);
            } else if *verbose {
                let meta_list: Vec<String> = filtered
                    .iter()
                    .map(|b| {
                        format!(
                            "{} {} {} {}",
                            b.source, b.destination, b.creation_time, b.size
                        )
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&meta_list)?);
            } else {
                let id_list: Vec<String> = filtered.iter().map(|b| b.id.clone()).collect();
                println!("{}", serde_json::to_string_pretty(&id_list)?);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_load_config(content: &str, name: &str) -> HardyConfig {
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, content).unwrap();
        let config = resolve_config(Some(path.clone()));
        let _ = std::fs::remove_file(path);
        config
    }

    #[test]
    fn test_sqlite_config_deserialization() {
        let yaml = r#"
storage:
  metadata:
    type: sqlite
    db-dir: /tmp/my-db-dir
    db-name: test.db
"#;
        let config = test_load_config(yaml, "test_sqlite_config.yaml");
        match config.storage.effective_metadata() {
            MetadataConfig::Sqlite { db_dir, db_name } => {
                assert_eq!(db_dir, std::path::PathBuf::from("/tmp/my-db-dir"));
                assert_eq!(db_name, "test.db");
            }
            _ => panic!("Expected Sqlite metadata config"),
        }
    }

    #[test]
    fn test_postgres_config_deserialization() {
        let yaml = r#"
storage:
  metadata:
    type: postgres
    database-url: "postgres://user:supersecret@localhost/db"
"#;
        let config = test_load_config(yaml, "test_postgres_config.yaml");
        let dbg = format!("{config:?}");
        assert!(!dbg.contains("supersecret"));
        assert!(dbg.contains("REDACTED"));
        match config.storage.effective_metadata() {
            MetadataConfig::Postgres { database_url } => {
                assert_eq!(database_url, "postgres://user:supersecret@localhost/db");
            }
            _ => panic!("Expected Postgres metadata config"),
        }
    }

    #[test]
    fn test_memory_config_deserialization() {
        let yaml = r#"
storage:
  metadata:
    type: memory
"#;
        let config = test_load_config(yaml, "test_memory_config.yaml");
        assert!(
            matches!(config.storage.effective_metadata(), MetadataConfig::Memory),
            "Expected Memory metadata config"
        );
    }

    #[test]
    fn test_dtnpm_data_dir_config_deserialization() {
        let yaml = r#"
node-id: "dtn://f4jxq/"
storage:
  data-dir: "/var/lib/dtnpm"
"#;
        let config = test_load_config(yaml, "test_dtnpm_data_dir_config.yaml");
        assert_eq!(config.effective_node_id().as_deref(), Some("dtn://f4jxq/"));
        match config.storage.effective_metadata() {
            MetadataConfig::Sqlite { db_dir, db_name } => {
                assert_eq!(db_dir, std::path::PathBuf::from("/var/lib/dtnpm"));
                assert_eq!(db_name, "bundles.db");
            }
            _ => panic!("Expected Sqlite metadata config for dtnpm data-dir"),
        }
    }

    #[test]
    fn test_dtnpm_in_memory_and_sqlite_path_config() {
        let yaml_mem = r#"
callsign: "F4JXQ"
storage:
  in-memory: true
"#;
        let cfg_mem = test_load_config(yaml_mem, "test_dtnpm_mem_config.yaml");
        assert_eq!(cfg_mem.effective_node_id().as_deref(), Some("dtn://f4jxq/"));
        assert!(matches!(
            cfg_mem.storage.effective_metadata(),
            MetadataConfig::Memory
        ));

        let yaml_sqlite = r#"
storage:
  sqlite-path: "/tmp/custom.db"
"#;
        let cfg_sqlite = test_load_config(yaml_sqlite, "test_dtnpm_sqlite_path_config.yaml");
        match cfg_sqlite.storage.effective_metadata() {
            MetadataConfig::Sqlite { db_dir, db_name } => {
                assert_eq!(db_dir, std::path::PathBuf::from("/tmp"));
                assert_eq!(db_name, "custom.db");
            }
            _ => panic!("Expected Sqlite metadata config for dtnpm sqlite-path"),
        }
    }

    #[test]
    fn test_dtnpm_config_parity_with_ham_config() {
        let cases = [
            (
                "parity_data_dir.yaml",
                "node-id: \"dtn://f4jxq/\"\nstorage:\n  data-dir: \"/var/lib/dtnpm\"\n",
            ),
            (
                "parity_callsign_sqlite.yaml",
                "callsign: \"F4JXQ\"\nstorage:\n  sqlite-path: \"/tmp/f4jxq-bundles.db\"\n",
            ),
        ];

        for (filename, content) in cases {
            let path = std::env::temp_dir().join(filename);
            std::fs::write(&path, content).unwrap();
            let ham_cfg = dtnpm_core::config::HamConfig::load(Some(&path)).unwrap();
            let query_cfg = resolve_config(Some(path.clone()));
            let _ = std::fs::remove_file(&path);

            assert_eq!(
                query_cfg.effective_node_id().as_deref(),
                Some(ham_cfg.node_id.as_str()),
                "node_id mismatch for {filename}"
            );
            match query_cfg.storage.effective_metadata() {
                MetadataConfig::Sqlite { db_dir, db_name } => {
                    assert_eq!(
                        db_dir.join(db_name),
                        ham_cfg.storage.effective_db_path(),
                        "db_path mismatch for {filename}"
                    );
                }
                other => panic!("Expected Sqlite for {filename}, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_query_sqlite_success() -> anyhow::Result<()> {
        let db_path = std::env::temp_dir().join("test_dtnquery_query.db");
        if db_path.exists() {
            let _ = std::fs::remove_file(&db_path);
        }

        let conn = Connection::open(&db_path)?;
        conn.execute(
            "CREATE TABLE bundles (
                id INTEGER PRIMARY KEY,
                bundle_id BLOB NOT NULL UNIQUE,
                expiry TEXT NOT NULL,
                received_at TEXT NOT NULL,
                status_code INTEGER,
                status_param1 INTEGER,
                status_param2 INTEGER,
                status_param3 TEXT,
                bundle BLOB
            ) STRICT;",
            [],
        )?;

        // Construct mock bundle IDs
        let bpv7_id = Bpv7Id {
            source: "dtn://my-source/".parse().unwrap(),
            timestamp: hardy_bpv7::creation_timestamp::CreationTimestamp::now(),
            fragment_info: None,
        };
        let id_bytes = serde_json::to_vec(&bpv7_id)?;

        // Construct mock bundle
        let mut bpa_bundle = hardy_bpa::bundle::Bundle {
            bpv7: hardy_bpv7::bundle::Bundle {
                primary: hardy_bpv7::primary_block::PrimaryBlock {
                    id: bpv7_id.clone(),
                    flags: Default::default(),
                    crc_type: hardy_bpv7::crc::CrcType::None,
                    destination: "dtn://my-destination/".parse().unwrap(),
                    report_to: "dtn://my-report/".parse().unwrap(),
                    lifetime: core::time::Duration::from_secs(3600),
                },
                blocks: std::collections::HashMap::new(),
            },
            metadata: hardy_bpa::bundle::BundleMetadata::originated(),
            status: BundleStatus::New,
        };

        // Add a dummy block to blocks map to verify size calculation
        let dummy_block = hardy_bpv7::block::Block {
            extent: 0..128,
            ..Default::default()
        };
        bpa_bundle.bpv7.blocks.insert(1, dummy_block);

        let bundle_bytes = serde_json::to_vec(&StoredBundleRef::from(&bpa_bundle))?;

        // Insert into database
        conn.execute(
            "INSERT INTO bundles (bundle_id, expiry, received_at, status_code, bundle) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id_bytes, "2026-06-18T12:00:00Z", "2026-06-18T11:00:00Z", 1, bundle_bytes],
        )?;

        // Run query_sqlite
        let results = query_sqlite(&db_path, None, None)?;
        assert_eq!(results.len(), 1);
        let info = &results[0];
        assert_eq!(info.id, bpv7_id.to_key());
        assert_eq!(info.source, "dtn://my-source/");
        assert_eq!(info.destination, "dtn://my-destination/");
        assert_eq!(info.size, 128);
        assert_eq!(info.status, "Waiting");

        // SQL pushdown by address should find matching source/destination and exclude non-matching
        let matched = query_sqlite(&db_path, Some("my-destination"), Some(10))?;
        assert_eq!(matched.len(), 1);
        let unmatched = query_sqlite(&db_path, Some("dtn://other/"), Some(10))?;
        assert!(unmatched.is_empty());

        // Aggregate counts without loading full bundles
        let counts = query_sqlite_counts(&db_path)?;
        assert_eq!(
            counts,
            DaemonCounts {
                incoming: 1,
                outgoing: 0
            }
        );

        // Clean up
        let _ = std::fs::remove_file(&db_path);
        Ok(())
    }
}
