//! CLI binary entry point for `dtnpm`.

use clap::{Parser, Subcommand};
use dtnpm::{ExposeSecret, HamConfig, InternalStorage, LogBuffer, LogBufferLayer, SecretString};
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "dtnpm",
    author,
    version,
    about = "DTN Postmaster: Delay Tolerant Networking BPv7 agent for amateur radio and emergency communications"
)]
struct Cli {
    /// Path to YAML/TOML configuration file
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Override local node EID (e.g. 'dtn://n0call/' or 'ipn:1.0')
    #[arg(short, long)]
    node_id: Option<String>,

    /// Run with in-memory volatile storage (overrides config)
    #[arg(long)]
    in_memory: bool,

    /// Connect WebUI to a remote headless BPA node over gRPC (e.g. 'http://127.0.0.1:50051')
    #[cfg(feature = "web-core")]
    #[arg(long, value_name = "GRPC_URL")]
    remote_bpa: Option<String>,

    /// Bearer token for authenticating to a remote gRPC BPA node
    #[arg(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Path to a file containing the Bearer token for a remote gRPC BPA node (0600 recommended)
    #[arg(long, value_name = "FILE", env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<PathBuf>,

    /// Unix Domain Socket path for connecting to a protected local gRPC BPA node
    #[arg(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,

    /// Increase verbosity level (-v: debug, -vv: trace)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,

    /// Suppress verbose logging (warnings and errors only)
    #[arg(short = 'q', long = "quiet")]
    quiet: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigOutputFormat {
    Toml,
    Yaml,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print an annotated example configuration file
    GenerateConfig {
        /// Output format (toml or yaml)
        #[arg(long, value_enum, default_value_t = ConfigOutputFormat::Toml)]
        format: ConfigOutputFormat,
    },
    /// Convert a YAML configuration file to TOML format
    ConvertConfig {
        /// Path to the input YAML configuration file (falls back to global --config if omitted)
        input: Option<PathBuf>,
        /// Optional output TOML file path (prints to stdout if omitted)
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Overwrite the output file if it already exists
        #[arg(short, long)]
        force: bool,
    },
    /// Validate configuration file without creating spool directories or starting the BPA
    CheckConfig,
    /// Run the interactive configuration wizard
    Init {
        /// Optional path where to save the configuration file
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Manage local WebUI operator/administrator accounts (Argon2id)
    User {
        #[command(subcommand)]
        action: UserCommands,
    },
    /// Manage gRPC / WebUI Bearer API tokens
    Token {
        #[command(subcommand)]
        action: TokenCommands,
    },
}

#[derive(Subcommand, Debug)]
enum UserCommands {
    /// Create or update an operator/administrator account
    Add {
        /// Username (typically callsign, e.g. f4abc)
        username: String,
        /// Assigned role (Admin or Operator)
        #[arg(long, default_value = "Operator")]
        role: String,
        /// Deprecated: plaintext password on CLI (visible via ps); prefer --password-stdin
        #[arg(long)]
        password: Option<SecretString>,
        /// Read password cleanly from standard input
        #[arg(long = "password-stdin")]
        password_stdin: bool,
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Change the password of an existing local user
    Passwd {
        /// Username
        username: String,
        /// Deprecated: plaintext password on CLI (visible via ps); prefer --password-stdin
        #[arg(long)]
        password: Option<SecretString>,
        /// Read new password cleanly from standard input
        #[arg(long = "password-stdin")]
        password_stdin: bool,
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// List configured local IAM accounts
    List {
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum TokenCommands {
    /// Issue a new persistent Bearer API token (prints raw secret once)
    Add {
        /// Human-readable description (e.g. ltp-kiss-cla)
        name: String,
        /// Assigned role (Admin or Operator)
        #[arg(long, default_value = "Admin")]
        role: String,
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// List active API tokens (metadata only; secrets are hashed at rest)
    List {
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Revoke an API token by its ID or name
    Revoke {
        /// Token ID or description/name
        id_or_name: String,
        /// Optional storage directory override
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
}

const EXAMPLE_CONFIG_TOML: &str = include_str!("../config.example.toml");
const EXAMPLE_CONFIG_YAML: &str = include_str!("../config.example.yaml");

#[cfg(feature = "web-core")]
fn apply_remote_webui_auth_default(config: &mut HamConfig) {
    if config.auth.apply_remote_webui_default() {
        info!(
            "Remote WebUI profile defaulting to [auth].mode = \"local\" \
             (set [auth].mode explicitly in configuration to override)"
        );
    }
}

#[cfg(feature = "web-core")]
fn remote_webui_listen_addr(config: &HamConfig) -> std::net::SocketAddr {
    config
        .web
        .as_ref()
        .map(|w| w.address)
        .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 8088)))
}

#[cfg(feature = "web-core")]
#[allow(clippy::vec_init_then_push)]
async fn run_remote_webui(
    mut config: HamConfig,
    grpc_url: String,
    token: Option<SecretString>,
    socket: Option<String>,
) -> anyhow::Result<()> {
    use dtnpm_core::{
        BpaClient, GrpcBpaClient, InternalStorage, ServiceTracker, cla_manager::ClaManager,
        routing::RouteManager, security::DirectionalKeyStore,
    };
    use dtnpm_web_core::{
        ModuleContext, WebBundleInjector, WebModule, register_modules, start_web_server,
    };
    use hardy_bpa::{bpa::BpaRegistration, cla::ClaInit};
    use std::sync::Arc;

    apply_remote_webui_auth_default(&mut config);

    let listen_addr = remote_webui_listen_addr(&config);

    let internal_storage = if config.storage.in_memory {
        InternalStorage::new_in_memory_with_quota(config.application.quota.max_storage)?
    } else {
        let data_dir = config.storage.effective_data_dir();
        let _ = std::fs::create_dir_all(&data_dir);
        InternalStorage::new_disk_with_quota(&data_dir, config.application.quota.max_storage)?
    };

    let grpc_bpa = Arc::new(GrpcBpaClient::with_auth(
        grpc_url,
        token.as_ref().map(ExposeSecret::expose_secret),
        socket.as_deref(),
    ));
    let bpa_reg: Arc<dyn BpaRegistration> = grpc_bpa.clone().as_registration();
    let bpa: Arc<dyn BpaClient> = grpc_bpa;
    let service_tracker = ServiceTracker::new(bpa_reg.clone());
    let injector = WebBundleInjector::new();
    bpa_reg
        .register_cla(
            "web-sender".to_string(),
            Arc::new(injector.clone()),
            None,
            ClaInit::default(),
        )
        .await
        .map_err(|e| {
            tracing::error!("Failed to register web-sender CLA: {e}");
            anyhow::anyhow!("Failed to register web-sender CLA: {e}")
        })?;

    #[allow(unused_mut)]
    let mut modules: Vec<Arc<dyn WebModule>> = Vec::new();
    #[cfg(feature = "mod-chat")]
    modules.push(Arc::new(dtnpm_mod_chat::ChatModule::new()));
    #[cfg(feature = "mod-files")]
    modules.push(Arc::new(dtnpm_mod_files::FilesModule::new()));
    #[cfg(feature = "mod-senml")]
    modules.push(Arc::new(dtnpm_mod_senml::SenmlModule::with_config_path(
        config.config_path.clone(),
    )));
    #[cfg(feature = "mod-rego-routing")]
    modules.push(Arc::new(dtnpm_mod_rego_routing::RegoRoutingModule::new()?));

    let keystore = Arc::new(DirectionalKeyStore::empty());
    let ctx = ModuleContext::new(
        Arc::new(config.clone()),
        bpa,
        injector,
        service_tracker,
        internal_storage,
        ClaManager::new(),
        Arc::new(RouteManager::new(config.routes, config.config_path)),
        LogBuffer::global(),
        keystore,
    )
    .with_capabilities(&modules);

    register_modules(&ctx, &modules).await?;
    let _web_handle = start_web_server(ctx, modules, listen_addr).await?;

    info!("Remote WebUI listening on http://{listen_addr}");
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if let Some(Commands::GenerateConfig { format }) = cli.command {
        match format {
            ConfigOutputFormat::Toml => print!("{EXAMPLE_CONFIG_TOML}"),
            ConfigOutputFormat::Yaml => print!("{EXAMPLE_CONFIG_YAML}"),
        }
        return Ok(());
    }

    if let Some(Commands::ConvertConfig {
        input,
        output,
        force,
    }) = cli.command
    {
        return handle_convert_config_command(
            input.as_deref(),
            cli.config.as_deref(),
            output.as_deref(),
            force,
        );
    }

    let env_filter = if std::env::var("RUST_LOG").is_ok() {
        EnvFilter::from_default_env()
    } else if cli.quiet {
        EnvFilter::new("warn")
    } else {
        match cli.verbose {
            0 => EnvFilter::new("info"),
            1 => EnvFilter::new(
                "info,dtnpm=debug,hardy=debug,hardy_bpa=debug,hardy_tcpclv4=debug,hardy_ltp=debug",
            ),
            _ => EnvFilter::new(
                "debug,dtnpm=trace,hardy=trace,hardy_bpa=trace,hardy_tcpclv4=trace,hardy_ltp=trace",
            ),
        }
    };

    let log_buffer = LogBuffer::init_global(500);
    let log_layer = LogBufferLayer::new(log_buffer);

    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    tracing_subscriber::registry()
        .with(env_filter)
        .with(tracing_subscriber::fmt::layer())
        .with(log_layer)
        .init();

    if let Some(Commands::CheckConfig) = cli.command {
        return handle_check_config_command(cli.config.as_deref(), cli.node_id.as_deref());
    }

    if let Some(Commands::Init { output }) = cli.command {
        dtnpm::run_interactive_wizard(output.or(cli.config))?;
        return Ok(());
    }

    if let Some(Commands::User { action }) = cli.command {
        return handle_user_command(cli.config.as_deref(), action);
    }

    if let Some(Commands::Token { action }) = cli.command {
        return handle_token_command(cli.config.as_deref(), action);
    }

    let mut config = if let Some(config_file) = HamConfig::find_config(cli.config.as_deref()) {
        HamConfig::load(Some(&config_file))?
    } else {
        dtnpm::run_interactive_wizard(cli.config.clone())?
    };

    if let Some(nid) = cli.node_id {
        config.node_id = nid;
    }
    if cli.in_memory {
        config.storage.in_memory = true;
    }

    #[cfg(feature = "web-core")]
    let resolved_token = dtnpm::resolve_bearer_token(cli.token, cli.token_file.as_deref())?;

    #[cfg(feature = "web-core")]
    if let Some(grpc_url) = cli.remote_bpa {
        return run_remote_webui(config, grpc_url, resolved_token, cli.socket).await;
    }

    #[cfg(feature = "node")]
    {
        info!(
            "Starting DTN Postmaster BPA with node-id: {}",
            config.node_id
        );
        let server = dtnpm::HamServer::new(config).await?;
        server.run().await?;
        return Ok(());
    }

    #[cfg(all(not(feature = "node"), feature = "web-core"))]
    {
        let grpc_addr = config.grpc.address.to_string();
        let grpc_url = format!("http://{grpc_addr}");
        return run_remote_webui(config, grpc_url, resolved_token, cli.socket).await;
    }

    #[cfg(all(not(feature = "node"), not(feature = "web-core")))]
    {
        anyhow::bail!("Binary built without 'node' or 'web-core' features enabled");
    }
}

fn open_iam_storage(
    config_path: Option<&Path>,
    data_dir_override: Option<&Path>,
) -> anyhow::Result<InternalStorage> {
    let config = if let Some(found) = HamConfig::find_config(config_path) {
        HamConfig::load(Some(&found))?
    } else {
        HamConfig::default()
    };
    let dir = match data_dir_override {
        Some(p) => p.to_path_buf(),
        None => config.storage.effective_data_dir(),
    };
    std::fs::create_dir_all(&dir)?;
    InternalStorage::new_disk_with_quota(&dir, config.application.quota.max_storage)
}

fn read_password_arg(
    explicit: Option<SecretString>,
    password_stdin: bool,
    prompt: &str,
) -> anyhow::Result<SecretString> {
    if password_stdin {
        if explicit.is_some() {
            anyhow::bail!("Cannot specify both --password and --password-stdin");
        }
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        let secret = SecretString::from(line);
        if secret.expose_secret().is_empty() {
            anyhow::bail!("Password read from stdin cannot be empty");
        }
        return Ok(secret);
    }
    if let Some(pw) = explicit {
        eprintln!(
            "WARNING: --password on the command line is deprecated and visible in process listings; prefer --password-stdin or interactive prompt."
        );
        if pw.expose_secret().is_empty() {
            anyhow::bail!("Password cannot be empty");
        }
        return Ok(pw);
    }
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    let secret = SecretString::from(line);
    if secret.expose_secret().is_empty() {
        anyhow::bail!("Password cannot be empty (use --password-stdin or pipe via stdin)");
    }
    Ok(secret)
}

fn handle_user_command(config_path: Option<&Path>, action: UserCommands) -> anyhow::Result<()> {
    match action {
        UserCommands::Add {
            username,
            role,
            password,
            password_stdin,
            data_dir,
        } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            let pw = read_password_arg(
                password,
                password_stdin,
                &format!("Password for user '{username}': "),
            )?;
            let rec = storage.upsert_iam_user(&username, pw.expose_secret(), &role)?;
            println!("User '{}' saved with role '{}'", rec.username, rec.role);
        }
        UserCommands::Passwd {
            username,
            password,
            password_stdin,
            data_dir,
        } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            let pw = read_password_arg(
                password,
                password_stdin,
                &format!("New password for user '{username}': "),
            )?;
            if storage.update_iam_user_password(&username, pw.expose_secret())? {
                println!("Password updated for user '{username}'");
            } else {
                anyhow::bail!("User '{username}' not found");
            }
        }
        UserCommands::List { data_dir } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            let users = storage.list_iam_users()?;
            if users.is_empty() {
                println!("No local IAM users registered.");
            } else {
                for u in users {
                    println!("{}\t{}", u.username, u.role);
                }
            }
        }
    }
    Ok(())
}

fn handle_token_command(config_path: Option<&Path>, action: TokenCommands) -> anyhow::Result<()> {
    match action {
        TokenCommands::Add {
            name,
            role,
            data_dir,
        } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            let (raw_secret, rec) = storage.create_iam_api_token(&name, &role)?;
            let raw_secret = SecretString::from(raw_secret);
            println!(
                "Created API token id='{}' name='{}' role='{}'",
                rec.id, rec.name, rec.role
            );
            println!(
                "Token (save now — never shown again): {}",
                raw_secret.expose_secret()
            );
        }
        TokenCommands::List { data_dir } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            let tokens = storage.list_iam_api_tokens()?;
            if tokens.is_empty() {
                println!("No API tokens registered.");
            } else {
                for t in tokens {
                    println!("{}\t{}\t{}", t.id, t.name, t.role);
                }
            }
        }
        TokenCommands::Revoke {
            id_or_name,
            data_dir,
        } => {
            let storage = open_iam_storage(config_path, data_dir.as_deref())?;
            if storage.revoke_iam_api_token(&id_or_name)? {
                println!("Revoked token '{id_or_name}'");
            } else {
                anyhow::bail!("Token '{id_or_name}' not found");
            }
        }
    }
    Ok(())
}

fn handle_convert_config_command(
    input: Option<&Path>,
    global_config: Option<&Path>,
    output: Option<&Path>,
    force: bool,
) -> anyhow::Result<()> {
    let input_path = input.or(global_config).ok_or_else(|| {
        anyhow::anyhow!("No input YAML file specified (pass <INPUT> or --config <FILE>)")
    })?;

    let toml_out = HamConfig::convert_yaml_file_to_toml(input_path)?;

    if let Some(out_path) = output {
        if out_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
        {
            anyhow::bail!(
                "Output path '{}' has a YAML extension; specify a .toml output path",
                out_path.display()
            );
        }

        if let (Ok(in_canon), Ok(out_canon)) = (
            std::fs::canonicalize(input_path),
            std::fs::canonicalize(out_path),
        ) && in_canon == out_canon
        {
            anyhow::bail!(
                "Output path '{}' must not be the same file as the input YAML",
                out_path.display()
            );
        }

        match std::fs::symlink_metadata(out_path) {
            Ok(meta) => {
                if meta.is_dir() {
                    anyhow::bail!("Output path is a directory: {}", out_path.display());
                }
                if !force {
                    anyhow::bail!(
                        "Output file already exists: {} (pass --force to overwrite)",
                        out_path.display()
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        HamConfig::atomic_write_file_0600(out_path, &toml_out)?;
        println!(
            "Converted {} -> {}",
            input_path.display(),
            out_path.display()
        );
    } else {
        print!("{toml_out}");
    }

    Ok(())
}

fn handle_check_config_command(
    config_path: Option<&Path>,
    node_id_override: Option<&str>,
) -> anyhow::Result<()> {
    let target = if let Some(explicit) = config_path {
        explicit.to_path_buf()
    } else {
        HamConfig::find_config(None).ok_or_else(|| {
            anyhow::anyhow!("No configuration file found to validate (pass -c <FILE>)")
        })?
    };

    let mut config = HamConfig::load(Some(&target))?;
    if let Some(nid) = node_id_override {
        config.node_id = nid.to_string();
    }

    let mut endpoints = Vec::with_capacity(1 + config.admin_endpoints.len());
    endpoints.push(
        config
            .node_id
            .parse::<hardy_bpv7::eid::NodeId>()
            .map_err(|e| anyhow::anyhow!("Invalid primary node-id '{}': {e}", config.node_id))?,
    );
    for ep in &config.admin_endpoints {
        endpoints.push(
            ep.parse::<hardy_bpv7::eid::NodeId>()
                .map_err(|e| anyhow::anyhow!("Invalid admin-endpoint '{ep}': {e}"))?,
        );
    }
    hardy_bpa::node_ids::NodeIds::try_from(endpoints.as_slice())
        .map_err(|e| anyhow::anyhow!("Invalid node-ids configuration: {e}"))?;

    #[cfg(feature = "cla-file")]
    {
        for w in dtnpm::file_cla::validate_file_clas_dry_run(&config)? {
            eprintln!("WARN: {w}");
        }
    }

    println!(
        "Configuration OK ({}): node-id={}, clas={}, routes={}",
        target.display(),
        config.node_id,
        config.clas.len(),
        config.routes.len()
    );
    for cla in &config.clas {
        println!(
            "  - CLA '{}' (type={}, aliases={:?})",
            cla.name,
            cla.cla_type.type_name(),
            cla.effective_aliases()
        );
    }
    Ok(())
}

#[cfg(test)]
mod cli_config_tests {
    use super::*;

    #[test]
    fn test_example_configs_parse_as_ham_config() {
        let toml_cfg: HamConfig = config::Config::builder()
            .add_source(config::File::from_str(
                EXAMPLE_CONFIG_TOML,
                config::FileFormat::Toml,
            ))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        assert_eq!(toml_cfg.node_id, "dtn://n0call/");

        let yaml_cfg: HamConfig = config::Config::builder()
            .add_source(config::File::from_str(
                EXAMPLE_CONFIG_YAML,
                config::FileFormat::Yaml,
            ))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        assert_eq!(yaml_cfg.node_id, "dtn://n0call/");
    }

    #[test]
    fn test_convert_config_command_writes_toml_and_respects_force() {
        let dir = tempfile::tempdir().unwrap();
        let in_yaml = dir.path().join("station.yaml");
        std::fs::write(&in_yaml, EXAMPLE_CONFIG_YAML).unwrap();

        let out_toml = dir.path().join("station.toml");
        handle_convert_config_command(Some(&in_yaml), None, Some(&out_toml), false).unwrap();
        assert!(out_toml.exists());

        // Refuses overwrite without --force
        let err = handle_convert_config_command(Some(&in_yaml), None, Some(&out_toml), false)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));

        // Overwrites with --force
        handle_convert_config_command(Some(&in_yaml), None, Some(&out_toml), true).unwrap();

        // Output parses back cleanly as HamConfig
        let loaded = HamConfig::load(Some(&out_toml)).unwrap();
        assert_eq!(loaded.node_id, "dtn://n0call/");
    }

    #[test]
    fn test_convert_config_command_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let in_yaml = dir.path().join("station.yaml");
        std::fs::write(&in_yaml, "callsign: \"F4TEST\"\n").unwrap();

        // Missing input (neither positional nor --config)
        let err_missing = handle_convert_config_command(None, None, None, false).unwrap_err();
        assert!(err_missing.to_string().contains("No input YAML file"));

        // Output is an existing directory (even with --force)
        let out_dir = dir.path().join("existing_dir");
        std::fs::create_dir(&out_dir).unwrap();
        let err_dir =
            handle_convert_config_command(Some(&in_yaml), None, Some(&out_dir), true).unwrap_err();
        assert!(err_dir.to_string().contains("directory"));

        // Output with .yaml extension rejected
        let out_yaml = dir.path().join("other.yaml");
        let err_yaml =
            handle_convert_config_command(Some(&in_yaml), None, Some(&out_yaml), true).unwrap_err();
        assert!(err_yaml.to_string().contains("YAML extension"));

        // Same-file overwrite rejected even without .yaml extension (e.g. station.conf)
        let in_conf = dir.path().join("station.conf");
        std::fs::write(&in_conf, "callsign: \"F4TEST\"\n").unwrap();
        let err_same =
            handle_convert_config_command(Some(&in_conf), None, Some(&in_conf), true).unwrap_err();
        assert!(err_same.to_string().contains("same file"));

        // Broken symlink refused without --force, replaced with --force
        #[cfg(unix)]
        {
            let broken_link = dir.path().join("broken.toml");
            std::os::unix::fs::symlink(dir.path().join("nonexistent.toml"), &broken_link).unwrap();
            let err_link =
                handle_convert_config_command(Some(&in_yaml), None, Some(&broken_link), false)
                    .unwrap_err();
            assert!(err_link.to_string().contains("already exists"));

            handle_convert_config_command(Some(&in_yaml), None, Some(&broken_link), true).unwrap();
            let loaded = HamConfig::load(Some(&broken_link)).unwrap();
            assert_eq!(loaded.callsign.as_deref(), Some("F4TEST"));
        }
    }

    #[test]
    fn test_cli_debug_redacts_token_and_password() {
        let cli = Cli::try_parse_from([
            "dtnpm",
            "--token",
            "top-secret-bearer-token",
            "user",
            "add",
            "f4abc",
            "--password",
            "top-secret-password",
        ])
        .unwrap();
        let dbg = format!("{cli:?}");
        assert!(!dbg.contains("top-secret-bearer-token"));
        assert!(!dbg.contains("top-secret-password"));
        assert!(dbg.contains("REDACTED"));
    }
}

#[cfg(all(test, feature = "web-core"))]
mod tests {
    use super::*;
    use dtnpm_core::config::AuthMode;

    #[test]
    fn test_remote_webui_defaults_to_local_auth_unless_explicitly_configured() {
        let dir = tempfile::tempdir().unwrap();

        let no_auth_path = dir.path().join("no_auth.toml");
        std::fs::write(&no_auth_path, "callsign = \"F4REM\"\n").unwrap();
        let mut cfg = HamConfig::load(Some(&no_auth_path)).unwrap();
        assert_eq!(cfg.auth.mode, AuthMode::None);
        apply_remote_webui_auth_default(&mut cfg);
        assert_eq!(cfg.auth.mode, AuthMode::Local);

        let explicit_none_path = dir.path().join("explicit_none.toml");
        std::fs::write(
            &explicit_none_path,
            "callsign = \"F4REM\"\n[auth]\nmode = \"none\"\n",
        )
        .unwrap();
        let mut cfg_none = HamConfig::load(Some(&explicit_none_path)).unwrap();
        apply_remote_webui_auth_default(&mut cfg_none);
        assert_eq!(cfg_none.auth.mode, AuthMode::None);

        let explicit_proxy_path = dir.path().join("explicit_proxy.yaml");
        std::fs::write(
            &explicit_proxy_path,
            "callsign: \"F4REM\"\nauth:\n  mode: \"proxy\"\n",
        )
        .unwrap();
        let mut cfg_proxy = HamConfig::load(Some(&explicit_proxy_path)).unwrap();
        apply_remote_webui_auth_default(&mut cfg_proxy);
        assert_eq!(cfg_proxy.auth.mode, AuthMode::Proxy);
    }

    #[test]
    fn test_remote_webui_listen_addr_defaults_to_8088() {
        let mut cfg = HamConfig {
            web: None,
            ..Default::default()
        };
        assert_eq!(
            remote_webui_listen_addr(&cfg),
            std::net::SocketAddr::from(([127, 0, 0, 1], 8088))
        );

        let custom: std::net::SocketAddr = "127.0.0.1:9090".parse().unwrap();
        cfg.web = Some(dtnpm_core::config::WebConfig {
            address: custom,
            ..Default::default()
        });
        assert_eq!(remote_webui_listen_addr(&cfg), custom);
    }
}
