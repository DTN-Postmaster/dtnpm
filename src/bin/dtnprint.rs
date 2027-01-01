use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::{ExposeSecret, SecretString, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service as BpaService, ServiceSink};
use hardy_bpv7::eid::{Eid, Service};
use std::sync::Arc;
use tokio::sync::OnceCell;

const DEFAULT_MAX_BUNDLE_SIZE_MB: u64 = 16;

/// A simple utility to receive textual BPv7 bundles from a Hardy BPA instance and print them to stdout.
#[derive(Parser, Debug)]
#[command(author, version, about = "Simple application to print received textual DTN bundles", long_about = None)]
struct Args {
    /// Local gRPC port of Hardy BPA (default = 50051)
    #[arg(short, long)]
    port: Option<u16>,

    /// Use IPv6 for connecting to Hardy
    #[arg(short = '6', long)]
    ipv6: bool,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    /// Service number or name to listen on (default = "incoming")
    #[arg(short, long, default_value = "incoming")]
    service: String,

    /// Path to keystore configuration file (defaults to ~/.config/dtn/keystore.toml)
    #[arg(long = "keystore")]
    keystore: Option<std::path::PathBuf>,

    /// Inline verification key material (string or hex)
    #[arg(long = "verify-key")]
    verify_key: Option<SecretString>,

    /// Path to single verification key file
    #[arg(long = "verify-key-file")]
    verify_key_file: Option<std::path::PathBuf>,

    /// Verification policy for received bundles (strict, warn, or ignore) (default = "warn")
    #[arg(long = "verify-policy", default_value = "warn")]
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

struct PrintService {
    sink: OnceCell<Box<dyn ServiceSink>>,
    disconnected: Arc<tokio::sync::Notify>,
    verbose: bool,
    keystore: KeyStore,
    policy: VerifyPolicy,
    max_size_bytes: u64,
}

impl PrintService {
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
}

#[async_trait]
impl BpaService for PrintService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if self.verbose {
            eprintln!("Service registered successfully with EID: {}", source);
        }
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {
        eprintln!("Error: Service unregistered (connection lost). Exiting.");
        self.disconnected.notify_one();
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
        let (source, text, routing_ext) = match hardy_bpv7::parse::parse(data.clone()) {
            Ok(parsed) => {
                let routing_ext = dtnpm_core::mesh_blocks::extract_routing_extensions(
                    &parsed.bundle,
                    &parsed.data,
                );
                let payload_text = parsed
                    .bundle
                    .blocks
                    .get(&1)
                    .and_then(|b| b.payload(&parsed.data))
                    .map(|bytes| String::from_utf8_lossy(bytes).to_string())
                    .unwrap_or_else(|| format!("<missing payload block: {} bytes>", data.len()));
                (
                    parsed.bundle.primary.id.source,
                    payload_text,
                    (!routing_ext.is_empty()).then_some(routing_ext),
                )
            }
            Err(_) => (
                Eid::Null,
                format!("<unparseable bundle: {} bytes>", data.len()),
                None,
            ),
        };

        if self.verify_incoming(&data, &source, &mut std::io::stderr())
            == dtnpm::CliVerifyOutcome::Drop
        {
            return Ok(());
        }

        let remaining_copies = routing_ext.as_ref().and_then(|ext| {
            ext.mesh_routing
                .as_ref()
                .and_then(|m| m.replication_control.as_ref().map(|r| r.quota))
                .or(ext.spray_permit)
        });
        if let Some(remaining) = remaining_copies {
            eprintln!("Spray-and-Wait remaining copies: {}", remaining);
        }

        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "From: {}", source);
        if let Some(ext) = routing_ext {
            if let Some(hc) = ext.hop_count {
                let _ = writeln!(stdout, "Hop-Count: {}/{}", hc.count, hc.limit);
            }
            if let Some(permit) = ext.spray_permit {
                let _ = writeln!(stdout, "Spray-Permit: {}", permit);
            }
            if let Some(ref mesh) = ext.mesh_routing
                && let Some(ref rep) = mesh.replication_control
            {
                let _ = writeln!(
                    stdout,
                    "Mesh-Replication: quota={}, mode={:?}, phase={:?}",
                    rep.quota, rep.mode, rep.phase
                );
            }
            if let Some(ref aprs) = ext.aprs_path_formatted {
                let _ = writeln!(stdout, "APRS-Path: {}", aprs);
            }
            if let Some(ref treb) = ext.treb {
                let hops = treb
                    .hops
                    .iter()
                    .map(|h| h.node_eid.as_str())
                    .collect::<Vec<_>>()
                    .join(" -> ");
                let _ = writeln!(stdout, "TREB-Trace ({} hops): {}", treb.hops.len(), hops);
            }
        }
        let _ = writeln!(stdout, "{}", text);
        Ok(())
    }

    async fn on_status_notify(
        &self,
        bundle_id: &hardy_bpv7::bundle::Id,
        from: &Eid,
        kind: hardy_bpa::services::StatusNotify,
        reason: hardy_bpv7::status_report::ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
        if self.verbose {
            eprintln!(
                "Status notify: bundle_id={}, from={}, kind={:?}, reason={:?}",
                bundle_id.to_key(),
                from,
                kind,
                reason
            );
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let localhost = if args.ipv6 { "[::1]" } else { "127.0.0.1" };
    let port_str = resolve_grpc_port(args.port);
    let grpc_addr = format!("http://{}:{}", localhost, port_str);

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

    let resolved_token = dtnpm::resolve_bearer_token(args.token, args.token_file.as_deref())?;
    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        resolved_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )?;
    let disconnected = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(PrintService {
        sink: OnceCell::new(),
        disconnected: disconnected.clone(),
        verbose: args.verbose,
        keystore,
        policy,
        max_size_bytes: args.max_size_mb.saturating_mul(1024 * 1024),
    });

    let service_id = if let Ok(num) = args.service.parse::<u32>() {
        Service::Ipn(num)
    } else {
        Service::Dtn(args.service.clone().into())
    };

    let registered_eid = remote_bpa
        .register_service(service_id, service.clone())
        .await
        .map_err(|e| anyhow::anyhow!("Service registration failed: {e}"))?;

    eprintln!("Listening for bundles on: {}", registered_eid);

    // Wait for Ctrl+C or unexpected BPA unregistration
    tokio::select! {
        res = tokio::signal::ctrl_c() => {
            res?;
            eprintln!("\nShutting down...");
            if let Some(sink) = service.sink.get() {
                sink.unregister().await;
            }
            Ok(())
        }
        _ = disconnected.notified() => {
            anyhow::bail!("Service unregistered by remote BPA");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardy_bpv7::builder::Builder;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use std::time::Duration;

    fn make_service(policy: VerifyPolicy, verbose: bool) -> PrintService {
        PrintService {
            sink: OnceCell::new(),
            disconnected: Arc::new(tokio::sync::Notify::new()),
            verbose,
            keystore: KeyStore::empty(),
            policy,
            max_size_bytes: DEFAULT_MAX_BUNDLE_SIZE_MB * 1024 * 1024,
        }
    }

    fn build_unsigned_bundle() -> anyhow::Result<(Eid, Vec<u8>)> {
        let source: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/incoming".parse()?;
        let (_, raw) = Builder::new(source.clone(), dest)
            .with_payload(b"hello".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;
        Ok((source, raw.into_vec()))
    }

    #[test]
    fn test_default_verify_policy_is_warn() -> anyhow::Result<()> {
        let args = Args::try_parse_from(["dtnprint"])?;
        assert_eq!(args.verify_policy, VerifyPolicy::Warn);
        Ok(())
    }

    #[test]
    fn test_verify_policy_unsigned_behavior() -> anyhow::Result<()> {
        let (source, unsigned) = build_unsigned_bundle()?;

        // Warn emits WARNING unconditionally even when verbose = false.
        let mut buf = Vec::new();
        let warn_svc = make_service(VerifyPolicy::Warn, false);
        assert_eq!(
            warn_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert_eq!(
            String::from_utf8(buf)?,
            format!("WARNING: Unsigned bundle received from {source}\n")
        );

        // Ignore remains silent.
        let mut buf = Vec::new();
        let ignore_svc = make_service(VerifyPolicy::Ignore, false);
        assert_eq!(
            ignore_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert!(buf.is_empty());

        // Strict fails closed.
        let mut buf = Vec::new();
        let strict_svc = make_service(VerifyPolicy::Strict, false);
        assert_eq!(
            strict_svc.verify_incoming(&unsigned, &source, &mut buf),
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
        let svc = make_service(VerifyPolicy::Ignore, false);
        let recv_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut stream = TrackingRejectStream {
            recv_called: recv_called.clone(),
        };
        let bundle_id = hardy_bpv7::bundle::Id {
            source: "dtn://node1/sender".parse().unwrap(),
            timestamp: CreationTimestamp::now(),
            fragment_info: None,
        };

        let res = svc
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
}
