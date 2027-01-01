use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::{ExposeSecret, SecretString, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service as BpaService, ServiceSink};
use hardy_bpv7::eid::{Eid, Service};
use std::io::Write;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::sync::OnceCell;

const DEFAULT_MAX_BUNDLE_SIZE_MB: u64 = 16;

/// A Bundle Protocol 7 Incoming Trigger Utility for Delay Tolerant Networking interacting with Hardy
#[derive(Parser, Debug)]
#[command(author, version, about = "Incoming trigger utility for Hardy BPA", long_about = None)]
struct Args {
    /// Local gRPC port of Hardy BPA (default = 50051)
    #[arg(short, long)]
    port: Option<u16>,

    /// Use IPv6
    #[arg(short = '6', long)]
    ipv6: bool,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    /// Specify local endpoint, e.g. 'incoming', or a group endpoint '7'
    #[arg(short, long)]
    endpoint: String,

    /// Just print the message
    #[arg(long)]
    print: bool,

    /// Command to execute for incoming bundles, param1 = source, param2 = payload file.
    /// Also exports DTN_SOURCE, DTN_DESTINATION, DTN_PAYLOAD_FILE, DTN_RETURN_PATH,
    /// DTN_TREB_TRACE, DTN_APRS_PATH, DTN_SPRAY_QUOTA, DTN_GRPC_PORT, and DTN_HDY_SOCKET.
    #[arg(short, long, default_value = "echo")]
    command: String,

    /// Path to keystore configuration file (defaults to ~/.config/dtn/keystore.toml)
    #[arg(long = "keystore")]
    keystore: Option<std::path::PathBuf>,

    /// Inline verification key material (string or hex)
    #[arg(long = "verify-key")]
    verify_key: Option<SecretString>,

    /// Path to single verification key file
    #[arg(long = "verify-key-file")]
    verify_key_file: Option<std::path::PathBuf>,

    /// Verification policy for received bundles (strict, warn, or ignore) (default = "strict")
    #[arg(long = "verify-policy", default_value = "strict")]
    verify_policy: VerifyPolicy,

    /// Maximum accepted bundle size in MiB before buffering (default = 16, 0 = unlimited)
    #[arg(long = "max-size-mb", default_value_t = DEFAULT_MAX_BUNDLE_SIZE_MB)]
    max_size_mb: u64,

    /// Optional Bearer authentication token for protected gRPC BPA endpoints
    #[arg(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Path to a file containing the Bearer authentication token (0600 recommended)
    #[arg(long = "token-file", value_name = "FILE", env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<std::path::PathBuf>,

    /// Optional Unix Domain Socket path for connecting to a protected local BPA
    #[arg(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,
}

struct TriggerApp {
    sink: OnceCell<Box<dyn ServiceSink>>,
    local_eid: OnceCell<Eid>,
    grpc_port: String,
    socket: Option<String>,
    token_file: Option<String>,
    verbose: bool,
    print: bool,
    command: String,
    keystore: KeyStore,
    policy: VerifyPolicy,
    max_size_bytes: u64,
    shutting_down: std::sync::atomic::AtomicBool,
    exec_semaphore: Arc<tokio::sync::Semaphore>,
}

impl TriggerApp {
    fn verify_incoming(
        &self,
        data: &[u8],
        source: &Eid,
        err_out: &mut impl std::io::Write,
    ) -> dtnpm::CliVerifyOutcome {
        dtnpm::verify_cli_bundle_with_writer(
            data,
            source,
            &self.keystore,
            self.policy,
            self.verbose,
            err_out,
        )
    }

    fn dispatch_trigger_command<F>(
        &self,
        payload: &[u8],
        source: &Eid,
        trigger_env: TriggerEnv,
        write_fn: F,
    ) where
        F: FnOnce(&[u8], bool) -> anyhow::Result<NamedTempFile>,
    {
        let verbose = self.verbose;
        let command_str = self.command.clone();
        let source_str = source.to_string();

        // Acquire concurrency permit BEFORE creating any temporary file in /tmp.
        let Ok(permit) = self.exec_semaphore.clone().try_acquire_owned() else {
            eprintln!(
                "[!] Dropping trigger command execution for {}: concurrency limit reached",
                source
            );
            return;
        };

        // Write temporary file
        let data_file = match write_fn(payload, verbose) {
            Ok(df) => df,
            Err(e) => {
                eprintln!("[!] Error creating temporary file: {}", e);
                return;
            }
        };

        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) =
                execute_cmd(&command_str, data_file, &source_str, &trigger_env, verbose).await
            {
                eprintln!("[!] Error executing command: {}", e);
            }
        });
    }
}

#[derive(Debug, Default)]
struct TriggerEnv {
    destination: String,
    return_path: Option<String>,
    treb_trace: Option<String>,
    aprs_path: Option<String>,
    spray_quota: Option<u32>,
    grpc_port: String,
    socket: Option<String>,
    token_file: Option<String>,
}

fn extract_trigger_env(
    bundle: &hardy_bpv7::bundle::Bundle,
    raw: &[u8],
    local_eid: &Eid,
    grpc_port: &str,
    socket: Option<&str>,
    token_file: Option<&str>,
) -> TriggerEnv {
    let ext = dtnpm_core::mesh_blocks::extract_routing_extensions(bundle, raw);
    let reply_plan =
        dtnpm_core::mesh_blocks::derive_reply_routing_from_summary(bundle, raw, &ext, local_eid);
    let return_path = reply_plan
        .return_trajectory
        .as_ref()
        .map(|traj| dtnpm_core::mesh_blocks::format_aprs_path(&traj.path_elements));
    let treb_trace = ext.treb.as_ref().and_then(|treb| {
        if treb.hops.is_empty() {
            None
        } else {
            Some(
                treb.hops
                    .iter()
                    .map(|h| h.node_eid.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            )
        }
    });
    let spray_quota = ext.spray_permit.or_else(|| {
        ext.mesh_routing
            .as_ref()
            .and_then(|m| m.replication_control.as_ref())
            .map(|r| r.quota)
    });

    TriggerEnv {
        destination: bundle.primary.destination.to_string(),
        return_path,
        treb_trace,
        aprs_path: ext.aprs_path_formatted,
        spray_quota,
        grpc_port: grpc_port.to_string(),
        socket: socket.map(ToString::to_string),
        token_file: token_file.map(ToString::to_string),
    }
}

fn write_temp_file(data: &[u8], verbose: bool) -> anyhow::Result<NamedTempFile> {
    let mut data_file = NamedTempFile::new()?;
    data_file.write_all(data)?;
    data_file.flush()?;
    if verbose {
        eprintln!("[*] data file: {}", data_file.path().display());
    }
    Ok(data_file)
}

/// Validates that a trigger command is non-empty and free of embedded NUL bytes.
fn validate_command(command: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !command.contains('\0'),
        "Trigger command must not contain NUL bytes"
    );
    anyhow::ensure!(
        !command.trim().is_empty(),
        "Trigger command must not be empty"
    );
    Ok(())
}

/// Splits a trigger command string into executable and static arguments by
/// whitespace, rejecting empty commands or embedded NUL bytes while preserving
/// path separators verbatim (no shell / `cmd /C` interpretation).
#[cfg_attr(not(windows), allow(dead_code))]
fn split_command_line(command: &str) -> anyhow::Result<(String, Vec<String>)> {
    validate_command(command)?;
    let mut parts = command.split_whitespace();
    let exe = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("Trigger command must not be empty"))?
        .to_string();
    let args = parts.map(ToString::to_string).collect();
    Ok((exe, args))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn build_direct_command(
    command: &str,
    source: &str,
    payload_path: &std::path::Path,
) -> anyhow::Result<tokio::process::Command> {
    let (exe, args) = split_command_line(command)?;
    let mut cmd = tokio::process::Command::new(&exe);
    cmd.args(&args);
    cmd.arg(source);
    cmd.arg(payload_path);
    Ok(cmd)
}

async fn execute_cmd(
    command: &str,
    data_file: NamedTempFile,
    source: &str,
    env: &TriggerEnv,
    verbose: bool,
) -> anyhow::Result<()> {
    let payload_path = data_file.path();

    #[cfg(not(windows))]
    let mut cmd = {
        validate_command(command)?;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c");
        let full_script = format!("{} \"$1\" \"$2\"", command);
        cmd.arg(full_script);
        cmd.arg("--"); // placeholder for $0
        cmd.arg(source);
        cmd.arg(payload_path);
        if verbose {
            eprintln!(
                "[*] Executing: /bin/sh -c {:?} -- {} {}",
                command,
                source,
                payload_path.display()
            );
        }
        cmd
    };

    #[cfg(windows)]
    let mut cmd = {
        let cmd = build_direct_command(command, source, payload_path)?;
        if verbose {
            let std_cmd = cmd.as_std();
            let args: Vec<_> = std_cmd.get_args().collect();
            eprintln!("[*] Executing: {:?} {:?}", std_cmd.get_program(), args);
        }
        cmd
    };

    cmd.env("DTN_SOURCE", source);
    cmd.env("DTN_DESTINATION", &env.destination);
    cmd.env("DTN_PAYLOAD_FILE", payload_path);
    cmd.env("DTN_RETURN_PATH", env.return_path.as_deref().unwrap_or(""));
    cmd.env("DTN_TREB_TRACE", env.treb_trace.as_deref().unwrap_or(""));
    cmd.env("DTN_APRS_PATH", env.aprs_path.as_deref().unwrap_or(""));
    cmd.env(
        "DTN_SPRAY_QUOTA",
        env.spray_quota.map(|q| q.to_string()).unwrap_or_default(),
    );
    cmd.env("DTN_GRPC_PORT", &env.grpc_port);
    if let Some(ref sock) = env.socket {
        cmd.env("DTN_HDY_SOCKET", sock);
    }
    if let Some(ref tok_file) = env.token_file {
        cmd.env("DTN_HDY_TOKEN_FILE", tok_file);
    }
    cmd.kill_on_drop(true);

    let output = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("Trigger command timed out after 60s"))??;

    if !output.status.success() || verbose {
        eprintln!("[*] status: {}", output.status);
        std::io::stdout().lock().write_all(&output.stdout)?;
        std::io::stderr().lock().write_all(&output.stderr)?;
    }
    Ok(())
}

#[async_trait]
impl BpaService for TriggerApp {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if self.verbose {
            eprintln!(
                "Trigger service registered successfully with EID: {}",
                source
            );
        }
        let _ = self.local_eid.set(source.clone());
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {
        if self.verbose {
            eprintln!("Trigger service unregistered");
        }
        if !self
            .shutting_down
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            eprintln!("Error: Trigger service unregistered (connection lost). Exiting.");
            std::process::exit(1);
        }
    }

    async fn on_deliver(
        &self,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment>,
    ) -> hardy_bpa::services::Result<()> {
        if self.max_size_bytes > 0 && total_len > self.max_size_bytes {
            eprintln!(
                "WARNING: Dropping oversized bundle ({} bytes > {} byte limit).",
                total_len, self.max_size_bytes
            );
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: self.max_size_bytes,
            });
        }
        let data = hardy_bpa::stream::buffer_stream(stream, total_len).await?;
        let (source, payload, trigger_env) = match hardy_bpv7::parse::parse(data.clone()) {
            Ok(parsed) => {
                let local_eid = self
                    .local_eid
                    .get()
                    .cloned()
                    .unwrap_or_else(|| parsed.bundle.primary.destination.clone());
                let env = extract_trigger_env(
                    &parsed.bundle,
                    &parsed.data,
                    &local_eid,
                    &self.grpc_port,
                    self.socket.as_deref(),
                    self.token_file.as_deref(),
                );
                let payload_bytes = parsed
                    .bundle
                    .blocks
                    .get(&1)
                    .and_then(|b| b.payload(&parsed.data))
                    .map(|bytes| bytes.to_vec())
                    .unwrap_or_else(|| data.to_vec());
                (parsed.bundle.primary.id.source, payload_bytes, env)
            }
            Err(_) => (
                Eid::Null,
                data.to_vec(),
                TriggerEnv {
                    grpc_port: self.grpc_port.clone(),
                    socket: self.socket.clone(),
                    token_file: self.token_file.clone(),
                    ..Default::default()
                },
            ),
        };

        if self.verify_incoming(&data, &source, &mut std::io::stderr())
            == dtnpm::CliVerifyOutcome::Drop
        {
            return Ok(());
        }

        if self.verbose {
            eprintln!("[<] Received bundle from {}", source);
        }

        if self.print {
            let now = match time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
            {
                Ok(t) => t,
                Err(_) => "unknown_time".to_string(),
            };
            let text = String::from_utf8_lossy(&payload);
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "[{}] {} → {}", now, source, text);
        } else {
            self.dispatch_trigger_command(&payload, &source, trigger_env, write_temp_file);
        }
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &hardy_bpv7::bundle::Id,
        _from: &Eid,
        _kind: hardy_bpa::services::StatusNotify,
        _reason: hardy_bpv7::status_report::ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
        // Ignored for triggering
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    if !args.print {
        validate_command(&args.command)?;
    }

    let port = resolve_grpc_port(args.port);

    let localhost = if args.ipv6 { "[::1]" } else { "127.0.0.1" };
    let grpc_addr = format!("http://{}:{}", localhost, port);

    if args.verbose {
        eprintln!("Connecting to Hardy BPA at {}", grpc_addr);
    }

    let mut keystore = dtnpm::load_cli_keystore(args.keystore.as_deref())?;

    if args.verify_key.is_some() || args.verify_key_file.is_some() {
        let key_mat = dtnpm::load_cli_key(
            args.verify_key.as_ref(),
            args.verify_key_file.as_deref(),
            "Verification key file",
        )?;
        keystore.add_key("*", &key_mat.raw);
    }

    let policy = args.verify_policy;

    let token_file_env = args
        .token_file
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let resolved_token = dtnpm::resolve_bearer_token(args.token, args.token_file.as_deref())?;
    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        resolved_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )?;
    let app = Arc::new(TriggerApp {
        sink: OnceCell::new(),
        local_eid: OnceCell::new(),
        grpc_port: port.clone(),
        socket: args.socket.clone(),
        token_file: token_file_env,
        verbose: args.verbose,
        print: args.print,
        command: args.command,
        keystore,
        policy,
        max_size_bytes: args.max_size_mb.saturating_mul(1024 * 1024),
        shutting_down: std::sync::atomic::AtomicBool::new(false),
        exec_semaphore: Arc::new(tokio::sync::Semaphore::new(8)),
    });

    let service_id = if let Ok(num) = args.endpoint.parse::<u32>() {
        Service::Ipn(num)
    } else {
        Service::Dtn(args.endpoint.clone().into())
    };

    let registered_eid = remote_bpa
        .register_service(service_id, app.clone())
        .await
        .map_err(|e| anyhow::anyhow!("Service registration failed: {e}"))?;

    eprintln!("Listening for trigger events on: {}", registered_eid);

    // Wait for Ctrl+C to exit
    tokio::signal::ctrl_c().await?;
    app.shutting_down
        .store(true, std::sync::atomic::Ordering::Relaxed);
    eprintln!("\nShutting down trigger application...");

    if let Some(sink) = app.sink.get() {
        sink.unregister().await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_temp_file() -> anyhow::Result<()> {
        let data = b"hello world";
        let temp = write_temp_file(data, true)?;

        let path = temp.path().to_path_buf();
        assert!(path.exists());

        let read_data = std::fs::read(&path)?;
        assert_eq!(read_data, data);

        // Dropping NamedTempFile deletes the file
        std::mem::drop(temp);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn test_split_command_line_rejects_empty_and_whitespace() {
        assert!(split_command_line("").is_err());
        assert!(split_command_line("   ").is_err());
        assert!(split_command_line("\t\r\n  ").is_err());
        assert!(split_command_line("echo\0bad").is_err());
    }

    #[test]
    fn test_split_command_line_single_executable() -> anyhow::Result<()> {
        let (exe, args) = split_command_line("echo")?;
        assert_eq!(exe, "echo");
        assert!(args.is_empty());

        let (win_exe, win_args) = split_command_line(r"C:\Tools\handler.exe")?;
        assert_eq!(win_exe, r"C:\Tools\handler.exe");
        assert!(win_args.is_empty());
        Ok(())
    }

    #[test]
    fn test_split_command_line_executable_and_args() -> anyhow::Result<()> {
        let (exe, args) = split_command_line("python.exe handler.py --verbose --mode fast")?;
        assert_eq!(exe, "python.exe");
        assert_eq!(args, vec!["handler.py", "--verbose", "--mode", "fast"]);
        Ok(())
    }

    #[test]
    fn test_split_command_line_extra_whitespace() -> anyhow::Result<()> {
        let (exe, args) = split_command_line("  \t /usr/bin/env   python3 \n  script.py  \t ")?;
        assert_eq!(exe, "/usr/bin/env");
        assert_eq!(args, vec!["python3", "script.py"]);
        Ok(())
    }

    #[test]
    fn test_split_command_line_preserves_windows_paths_and_metacharacters() -> anyhow::Result<()> {
        let (exe, args) = split_command_line(
            r"C:\ProgramFiles\dtnpm\hook.exe --out D:\spool\out.log --tag a&b|c",
        )?;
        assert_eq!(exe, r"C:\ProgramFiles\dtnpm\hook.exe");
        assert_eq!(args, vec!["--out", r"D:\spool\out.log", "--tag", "a&b|c"]);
        Ok(())
    }

    #[test]
    fn test_build_direct_command_appends_source_and_payload_file() -> anyhow::Result<()> {
        let source = "dtn://evil/node&calc.exe";
        let payload_path =
            std::path::Path::new(r"C:\Users\Alice Smith\AppData\Local\Temp\bundle.bin");
        let cmd = build_direct_command(
            r"C:\Tools\python.exe C:\Scripts\hook.py --strict",
            source,
            payload_path,
        )?;

        assert_eq!(
            cmd.as_std().get_program(),
            std::ffi::OsStr::new(r"C:\Tools\python.exe")
        );
        let argv: Vec<&std::ffi::OsStr> = cmd.as_std().get_args().collect();
        assert_eq!(
            argv,
            vec![
                std::ffi::OsStr::new(r"C:\Scripts\hook.py"),
                std::ffi::OsStr::new("--strict"),
                std::ffi::OsStr::new(source),
                payload_path.as_os_str(),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_cmd_rejects_empty_and_nul_command() -> anyhow::Result<()> {
        for invalid in ["", "   \t\n ", "echo\0bad"] {
            let temp = write_temp_file(b"payload", false)?;
            let res =
                execute_cmd(invalid, temp, "dtn://source", &TriggerEnv::default(), false).await;
            assert!(
                res.is_err(),
                "expected error for invalid command {invalid:?}"
            );
        }
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_execute_cmd_success() -> anyhow::Result<()> {
        let temp = write_temp_file(b"test data", false)?;
        // We will run a command like "true" which exits with 0
        let status = execute_cmd("true", temp, "dtn://source", &TriggerEnv::default(), false).await;
        assert!(status.is_ok());
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_execute_cmd_with_quotes() -> anyhow::Result<()> {
        let temp = write_temp_file(b"test data", false)?;
        let status = execute_cmd(
            "echo 'hello world'",
            temp,
            "dtn://source",
            &TriggerEnv::default(),
            false,
        )
        .await;
        assert!(status.is_ok());
        Ok(())
    }

    #[test]
    fn test_extract_trigger_env_derives_return_path_from_treb() {
        use dtnpm_core::mesh_blocks::{DEFAULT_BLOCK_TYPE_TREB, TrebData, TrebHopEntry};
        use hardy_bpv7::block;
        use hardy_bpv7::builder::Builder;
        use hardy_bpv7::creation_timestamp::CreationTimestamp;

        let src: Eid = "dtn://stata/client".parse().expect("src");
        let dst: Eid = "dtn://statd/fortune".parse().expect("dst");
        let treb = TrebData {
            hops: vec![
                TrebHopEntry {
                    node_eid: "dtn://stata/".to_string(),
                    arrival_time_ms: Some(1),
                    departure_time_ms: Some(2),
                    cla_info: None,
                },
                TrebHopEntry {
                    node_eid: "dtn://statb/".to_string(),
                    arrival_time_ms: Some(3),
                    departure_time_ms: Some(4),
                    cla_info: None,
                },
                TrebHopEntry {
                    node_eid: "dtn://statc/".to_string(),
                    arrival_time_ms: Some(5),
                    departure_time_ms: Some(6),
                    cla_info: None,
                },
            ],
        };
        let mut b = Builder::new(src, dst.clone()).with_payload(b"en".as_slice().into());
        b = dtnpm_core::mesh_blocks::apply_routing_extensions(
            b,
            Some(10),
            Some("STATB,STATC"),
            Some(8),
        )
        .expect("ext");
        b = b
            .add_extension_block(block::Type::Unrecognised(DEFAULT_BLOCK_TYPE_TREB))
            .expect("treb")
            .build(treb.encode_cbor().expect("encode").into_vec().into());
        let (_bundle, raw) = b.build(CreationTimestamp::now()).expect("build");
        let parsed = hardy_bpv7::parse::parse(raw.to_vec().into()).expect("parse");

        let env = extract_trigger_env(&parsed.bundle, &parsed.data, &dst, "35054", None, None);
        assert_eq!(env.destination, "dtn://statd/fortune");
        assert_eq!(
            env.return_path.as_deref(),
            Some("dtn://statc/,dtn://statb/")
        );
        assert_eq!(
            env.treb_trace.as_deref(),
            Some("dtn://stata/,dtn://statb/,dtn://statc/")
        );
        assert_eq!(env.aprs_path.as_deref(), Some("STATB,STATC"));
        assert_eq!(env.spray_quota, Some(8));
        assert_eq!(env.grpc_port, "35054");
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn test_execute_cmd_exports_return_path_and_port_env() -> anyhow::Result<()> {
        let temp = write_temp_file(b"hello", false)?;
        let out_file = NamedTempFile::new()?;
        let out_path = out_file.path().display().to_string();
        let env = TriggerEnv {
            destination: "dtn://statd/fortune".to_string(),
            return_path: Some("dtn://statc/,dtn://statb/".to_string()),
            treb_trace: Some("dtn://stata/,dtn://statb/,dtn://statc/".to_string()),
            aprs_path: Some("STATB,STATC".to_string()),
            spray_quota: Some(8),
            grpc_port: "35054".to_string(),
            socket: Some("/tmp/test.sock".to_string()),
            token_file: Some("/etc/dtnpm/token.secret".to_string()),
        };
        let script = format!(
            "printf '%s|%s|%s|%s|%s|%s' \"$DTN_SOURCE\" \"$DTN_RETURN_PATH\" \"$DTN_GRPC_PORT\" \"$DTN_SPRAY_QUOTA\" \"$DTN_HDY_SOCKET\" \"$DTN_HDY_TOKEN_FILE\" > '{}'; #",
            out_path
        );
        execute_cmd(&script, temp, "dtn://stata/client", &env, false).await?;
        let recorded = std::fs::read_to_string(&out_path)?;
        assert_eq!(
            recorded,
            "dtn://stata/client|dtn://statc/,dtn://statb/|35054|8|/tmp/test.sock|/etc/dtnpm/token.secret"
        );
        Ok(())
    }

    fn make_trigger_app(policy: VerifyPolicy, verbose: bool) -> TriggerApp {
        TriggerApp {
            sink: OnceCell::new(),
            local_eid: OnceCell::new(),
            grpc_port: "50051".to_string(),
            socket: None,
            token_file: None,
            verbose,
            print: false,
            command: "echo".to_string(),
            keystore: KeyStore::empty(),
            policy,
            max_size_bytes: DEFAULT_MAX_BUNDLE_SIZE_MB * 1024 * 1024,
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            exec_semaphore: Arc::new(tokio::sync::Semaphore::new(8)),
        }
    }

    #[test]
    fn test_verify_policy_unsigned_behavior() -> anyhow::Result<()> {
        use hardy_bpv7::builder::Builder;
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::time::Duration;

        let args = Args::try_parse_from(["dtntrigger", "-e", "incoming"])?;
        assert_eq!(args.verify_policy, VerifyPolicy::Strict);

        let warn_args =
            Args::try_parse_from(["dtntrigger", "-e", "incoming", "--verify-policy", "warn"])?;
        assert_eq!(warn_args.verify_policy, VerifyPolicy::Warn);

        let source: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/incoming".parse()?;
        let (_, unsigned) = Builder::new(source.clone(), dest)
            .with_payload(b"trigger".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;

        // Warn emits WARNING unconditionally even when verbose = false.
        let mut buf = Vec::new();
        let warn_app = make_trigger_app(VerifyPolicy::Warn, false);
        assert_eq!(
            warn_app.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("WARNING: Unsigned bundle received from {source}\n")
        );

        // Ignore stays silent.
        let mut buf = Vec::new();
        let ignore_app = make_trigger_app(VerifyPolicy::Ignore, false);
        assert_eq!(
            ignore_app.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert!(buf.is_empty());

        // Strict rejects unsigned bundles.
        let mut buf = Vec::new();
        let strict_app = make_trigger_app(VerifyPolicy::Strict, false);
        assert_eq!(
            strict_app.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Drop
        );
        assert!(String::from_utf8(buf)?.contains("WARNING: Unsigned bundle received from"));

        Ok(())
    }

    struct TrackingRejectStream {
        recv_called: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment> for TrackingRejectStream {
        async fn recv(
            &mut self,
        ) -> core::result::Result<hardy_bpa::stream::Segment, hardy_bpa::stream::RecvError>
        {
            self.recv_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Err(hardy_bpa::stream::RecvError)
        }
    }

    #[tokio::test]
    async fn on_deliver_rejects_oversized_bundle_before_buffering_stream() {
        let app = make_trigger_app(VerifyPolicy::Ignore, false);
        let recv_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut stream = TrackingRejectStream {
            recv_called: recv_called.clone(),
        };
        let bundle_id = hardy_bpv7::bundle::Id {
            source: "dtn://node1/sender".parse().unwrap(),
            timestamp: hardy_bpv7::creation_timestamp::CreationTimestamp::now(),
            fragment_info: None,
        };

        let res = app
            .on_deliver(
                &bundle_id,
                time::OffsetDateTime::now_utc(),
                128 * 1024 * 1024,
                &mut stream,
            )
            .await;

        assert!(
            matches!(res, Err(hardy_bpa::services::Error::PayloadTooLarge { .. })),
            "expected PayloadTooLarge, got {res:?}"
        );
        assert!(
            !recv_called.load(std::sync::atomic::Ordering::SeqCst),
            "buffer_stream must not pull segments when total_len exceeds limit"
        );
    }

    #[tokio::test]
    async fn dispatch_acquires_exec_semaphore_before_writing_temp_file() {
        let mut app = make_trigger_app(VerifyPolicy::Ignore, false);
        app.exec_semaphore = Arc::new(tokio::sync::Semaphore::new(0));
        let write_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write_called_clone = write_called.clone();
        let source: Eid = "dtn://node1/sender".parse().unwrap();

        app.dispatch_trigger_command(
            b"payload",
            &source,
            TriggerEnv::default(),
            move |data, verbose| {
                write_called_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                write_temp_file(data, verbose)
            },
        );

        assert!(
            !write_called.load(std::sync::atomic::Ordering::SeqCst),
            "write_temp_file must not be called when exec_semaphore has no permits"
        );
    }
}
