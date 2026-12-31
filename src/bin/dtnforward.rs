use anyhow::Context;
use bytes::Bytes;
use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::{ExposeSecret, NoopSenderCla, SecretString, normalize_eid, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service as BpaService, ServiceSink};
use hardy_bpv7::builder::Builder;
use hardy_bpv7::creation_timestamp::CreationTimestamp;
use hardy_bpv7::eid::{Eid, Service};
use std::sync::Arc;
use tokio::sync::OnceCell;

const DEFAULT_MAX_BUNDLE_SIZE_MB: u64 = 64;

/// Decodes a standard BIBE-PDU administrative record (`[64443, [tx_id, retx_time, bundle_bytes]]`)
/// and extracts the encapsulated inner bundle bytes.
fn parse_bibe_pdu(payload_data: &[u8]) -> Result<Vec<u8>, hardy_cbor::decode::Error> {
    let (inner_bundle_bytes, _) = hardy_cbor::decode::parse_array(payload_data, |arr, _, _| {
        let record_type: u32 = arr.parse::<(u32, bool)>().map(|(v, _)| v)?;
        if record_type != 64443 {
            return Err(hardy_cbor::decode::Error::UnexpectedTag);
        }

        let arr_offset = arr.offset();
        arr.parse_array(|content_arr, _, _| {
            let _transmission_id: u64 = content_arr.parse::<(u64, bool)>().map(|(v, _)| v)?;
            let _retransmission_time: u64 = content_arr.parse::<(u64, bool)>().map(|(v, _)| v)?;

            let content_arr_offset = content_arr.offset();
            content_arr.parse_value(|value, _, _| match value {
                hardy_cbor::decode::Value::Bytes(r) => {
                    let base = arr_offset
                        .checked_add(content_arr_offset)
                        .ok_or(hardy_cbor::decode::Error::TooBig)?;
                    let absolute_start = base
                        .checked_add(r.start)
                        .ok_or(hardy_cbor::decode::Error::TooBig)?;
                    let absolute_end = base
                        .checked_add(r.end)
                        .ok_or(hardy_cbor::decode::Error::TooBig)?;
                    payload_data
                        .get(absolute_start..absolute_end)
                        .map(|s| s.to_vec())
                        .ok_or(hardy_cbor::decode::Error::NeedMoreData(1))
                }
                hardy_cbor::decode::Value::ByteStream(ranges) => {
                    let base = arr_offset
                        .checked_add(content_arr_offset)
                        .ok_or(hardy_cbor::decode::Error::TooBig)?;
                    let mut acc = Vec::new();
                    for r in ranges {
                        let absolute_start = base
                            .checked_add(r.start)
                            .ok_or(hardy_cbor::decode::Error::TooBig)?;
                        let absolute_end = base
                            .checked_add(r.end)
                            .ok_or(hardy_cbor::decode::Error::TooBig)?;
                        let slice = payload_data
                            .get(absolute_start..absolute_end)
                            .ok_or(hardy_cbor::decode::Error::NeedMoreData(1))?;
                        acc.extend_from_slice(slice);
                    }
                    Ok(acc)
                }
                _ => Err(hardy_cbor::decode::Error::IncorrectType(
                    "Byte String",
                    value.item_type(&[]),
                )),
            })
        })
    })?;
    Ok(inner_bundle_bytes)
}

/// Check the nesting depth of a CBOR bundle payload (including BIBE-PDU 64443 wrappers)
/// to prevent infinite BIBE forwarding loops.
fn get_bundle_depth(data: &[u8]) -> usize {
    let mut depth = 0;
    let mut current_bytes = Bytes::copy_from_slice(data);
    while let Ok(parsed) = hardy_bpv7::parse::parse(current_bytes.clone()) {
        depth += 1;
        let Some(payload) = parsed
            .bundle
            .blocks
            .get(&1)
            .and_then(|block| block.payload(&parsed.data))
        else {
            break;
        };
        let next_bytes = match parse_bibe_pdu(payload) {
            Ok(inner) => Bytes::from(inner),
            Err(_) => Bytes::copy_from_slice(payload),
        };
        if next_bytes.len() >= current_bytes.len() {
            break;
        }
        current_bytes = next_bytes;
    }
    depth
}

/// Calculate remaining lifetime of a bundle based on age block or creation timestamp.
fn get_remaining_lifetime(bundle: &hardy_bpv7::bundle::Bundle) -> Option<std::time::Duration> {
    if let Some(created_at) = bundle.primary.id.timestamp.as_datetime() {
        let now = time::OffsetDateTime::now_utc();
        let age_since_creation = now - created_at;
        if age_since_creation.is_negative() {
            Some(bundle.primary.lifetime)
        } else {
            let age_duration =
                std::time::Duration::from_secs(age_since_creation.whole_seconds() as u64);
            bundle.primary.lifetime.checked_sub(age_duration)
        }
    } else {
        None
    }
}

/// A Delay Tolerant Networking forwarder that encapsulates incoming bundles inside outer bundles (BIBE).
#[derive(Parser, Debug)]
#[command(author, version, about = "Forward received DTN bundles wrapped in an outer bundle (BIBE)", long_about = None)]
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

    /// Destination EID to forward the outer bundle to (e.g. 'dtn://f4jxq-9/bibe')
    #[arg(short, long)]
    target: String,

    /// Custom sender EID for the outer bundle (defaults to local node EID)
    #[arg(short = 'S', long)]
    sender: Option<String>,

    /// Path to keystore configuration file for verifying inner bundles (defaults to ~/.config/dtn/keystore.toml)
    #[arg(long = "keystore")]
    keystore: Option<std::path::PathBuf>,

    /// Inline verification key material (string or hex) for inner bundles
    #[arg(long = "verify-key")]
    verify_key: Option<SecretString>,

    /// Path to single verification key file for inner bundles
    #[arg(long = "verify-key-file")]
    verify_key_file: Option<std::path::PathBuf>,

    /// Verification policy for received inner bundles (strict, warn, or ignore) (default = "warn")
    #[arg(long = "verify-policy", default_value = "warn")]
    verify_policy: VerifyPolicy,

    /// Inline key material for signing the outer bundle (string or hex)
    #[arg(long = "sign-key")]
    sign_key: Option<SecretString>,

    /// Path to file containing key material for signing the outer bundle
    #[arg(long = "sign-key-file")]
    sign_key_file: Option<std::path::PathBuf>,

    /// Security Source EID for BPSec BIB on the outer bundle (defaults to outer bundle source EID)
    #[arg(long = "security-source")]
    security_source: Option<String>,

    /// Outer bundle lifetime in seconds. If not set, defaults to inner bundle remaining lifetime.
    #[arg(short, long)]
    lifetime: Option<u64>,

    /// Fallback lifetime for the outer bundle if inner lifetime cannot be resolved (default = 3600)
    #[arg(long = "lifetime-default", default_value_t = 3600)]
    lifetime_default: u64,

    /// Maximum encapsulation depth to prevent forwarding loops (default = 10, set to 0 to disable)
    #[arg(long = "max-depth", default_value_t = 10)]
    max_depth: u32,

    /// Wrap as raw bundle-in-bundle without standard BIBE PDU header (admin record 64443)
    #[arg(long = "raw")]
    raw: bool,

    /// Maximum accepted bundle size in MiB before buffering (default = 64, 0 = unlimited)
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

struct ForwardService {
    service_sink: OnceCell<Box<dyn ServiceSink>>,
    sender_cla: Arc<NoopSenderCla>,
    target_destination: Eid,
    sender_eid: Eid,
    keystore: KeyStore,
    policy: VerifyPolicy,
    verbose: bool,
    lifetime: Option<u64>,
    lifetime_default: u64,
    max_depth: u32,
    outer_sign_key: Option<SecretString>,
    outer_sign_key_file: Option<std::path::PathBuf>,
    outer_security_source: Option<String>,
    raw: bool,
    max_size_bytes: u64,
}

impl ForwardService {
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
impl BpaService for ForwardService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if self.verbose {
            eprintln!("Service registered successfully with EID: {}", source);
        }
        let _ = self.service_sink.set(sink);
    }

    async fn on_unregister(&self) {
        eprintln!("Error: Service unregistered (connection lost). Exiting.");
        std::process::exit(1);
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
        let inner_parsed = hardy_bpv7::parse::parse(data.clone());

        let inner_source = match &inner_parsed {
            Ok(parsed) => parsed.bundle.primary.id.source.clone(),
            Err(_) => Eid::Null,
        };

        if self.verbose {
            eprintln!(
                "Received bundle of size {} bytes from inner source: {}",
                data.len(),
                inner_source
            );
        }

        if self.verify_incoming(&data, &inner_source, &mut std::io::stderr())
            == dtnpm::CliVerifyOutcome::Drop
        {
            return Ok(());
        }

        // Check nesting depth
        if self.max_depth > 0 {
            let depth = get_bundle_depth(&data);
            if depth >= self.max_depth as usize {
                eprintln!(
                    "WARNING: Drop bundle from {} due to nesting depth {} exceeding max-depth {}",
                    inner_source, depth, self.max_depth
                );
                return Ok(());
            }
        }

        let outer_lifetime = if let Some(lt) = self.lifetime {
            std::time::Duration::from_secs(lt)
        } else {
            inner_parsed
                .as_ref()
                .ok()
                .and_then(|parsed| get_remaining_lifetime(&parsed.bundle))
                .filter(|&rem| rem > std::time::Duration::ZERO)
                .unwrap_or_else(|| std::time::Duration::from_secs(self.lifetime_default))
        };

        let outer_payload = if self.raw {
            std::borrow::Cow::Borrowed(&data[..])
        } else {
            // Build standard BIBE-PDU CBOR payload
            let transmission_id: u32 = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                data.hash(&mut hasher);
                (hasher.finish() & 0x7FFFFFFF) as u32
            };
            let pdu_content = (transmission_id, 0u32, hardy_cbor::encode::Bytes(&data));
            let pdu = (64443u32, pdu_content);

            let mut encoder = hardy_cbor::encode::Encoder::new();
            encoder.emit(&pdu);
            std::borrow::Cow::Owned(encoder.build())
        };

        let (outer_bundle, outer_binbundle) =
            match Builder::new(self.sender_eid.clone(), self.target_destination.clone())
                .with_payload(outer_payload)
                .with_lifetime(outer_lifetime)
                .build(CreationTimestamp::now())
            {
                Ok(res) => res,
                Err(e) => {
                    eprintln!("ERROR: Failed to build outer bundle: {}", e);
                    return Ok(());
                }
            };

        let (outer_bundle, outer_binbundle) = match dtnpm::maybe_sign_cli_bundle(
            outer_bundle,
            outer_binbundle.into_vec(),
            self.outer_sign_key.as_ref(),
            self.outer_sign_key_file.as_deref(),
            self.outer_security_source.as_deref(),
            self.verbose,
        ) {
            Ok(res) => res,
            Err(e) => {
                eprintln!("ERROR: Failed to sign outer bundle: {}", e);
                return Ok(());
            }
        };

        if self.verbose {
            eprintln!(
                "Forwarding bundle: inner_id={} (len={}) -> outer_id={} (len={}) to {} with lifetime {}s",
                match &inner_parsed {
                    Ok(p) => p.bundle.primary.id.to_key(),
                    Err(_) => "unknown".to_string(),
                },
                data.len(),
                outer_bundle.primary.id.to_key(),
                outer_binbundle.len(),
                self.target_destination,
                outer_lifetime.as_secs()
            );
        }

        if let Some(sink) = self.sender_cla.sink.get() {
            match sink
                .dispatch(None, None, &mut Bytes::from(outer_binbundle))
                .await
            {
                Ok(_) => {
                    eprintln!(
                        "Forwarded bundle: inner_id={} -> outer_id={} to {}",
                        match &inner_parsed {
                            Ok(p) => p.bundle.primary.id.to_key(),
                            Err(_) => "unknown".to_string(),
                        },
                        outer_bundle.primary.id.to_key(),
                        self.target_destination
                    );
                }
                Err(e) => {
                    eprintln!("ERROR: Failed to dispatch outer bundle: {}", e);
                }
            }
        } else {
            eprintln!("ERROR: CLA sink not available to dispatch outer bundle.");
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

    let resolved_token = dtnpm::resolve_bearer_token(args.token, args.token_file.as_deref())?;
    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        resolved_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )?;
    let sender_cla = Arc::new(NoopSenderCla::default());

    // Register dynamically as a CLA to get node EIDs and send outer bundles
    let cla_name = format!("dtnforward-cla-{}", std::process::id());
    let node_ids = remote_bpa
        .register_cla(
            cla_name,
            sender_cla.clone(),
            None,
            hardy_bpa::cla::ClaInit::default(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("CLA registration failed: {e}"))?;

    if args.verbose {
        eprintln!("Registered CLA with BPA node IDs: {:?}", node_ids);
    }

    // Resolve target EID
    let target_destination = normalize_eid(&args.target)
        .parse::<Eid>()
        .context("invalid target EID")?;

    // Resolve sender EID
    let sender_eid = if let Some(ref sender_str) = args.sender {
        normalize_eid(sender_str)
            .parse::<Eid>()
            .context("invalid sender EID")?
    } else {
        match node_ids.first() {
            Some(hardy_bpv7::eid::NodeId::Dtn(node_name)) => Eid::Dtn {
                node_name: node_name.clone(),
                service_name: "".into(),
            },
            Some(hardy_bpv7::eid::NodeId::Ipn(fqnn)) => Eid::Ipn {
                fqnn: *fqnn,
                service_number: 0,
            },
            _ => {
                return Err(anyhow::anyhow!(
                    "Could not determine local node EID and no custom sender EID was specified"
                ));
            }
        }
    };

    if args.verbose {
        eprintln!("Using sender EID: {}", sender_eid);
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

    if let Some(ref sign_key_file) = args.sign_key_file {
        dtnpm::validate_secret_file(
            sign_key_file,
            "Signing key file",
            dtnpm::MAX_CLI_SECRET_FILE_BYTES,
        )?;
    }

    let service = Arc::new(ForwardService {
        service_sink: OnceCell::new(),
        sender_cla: sender_cla.clone(),
        target_destination: target_destination.clone(),
        sender_eid,
        keystore,
        policy: args.verify_policy,
        verbose: args.verbose,
        lifetime: args.lifetime,
        lifetime_default: args.lifetime_default,
        max_depth: args.max_depth,
        outer_sign_key: args.sign_key,
        outer_sign_key_file: args.sign_key_file,
        outer_security_source: args.security_source,
        raw: args.raw,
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
    eprintln!("Forwarding target EID: {}", target_destination);

    // Wait for Ctrl+C to exit
    tokio::signal::ctrl_c().await?;
    eprintln!("\nShutting down...");

    // Unregister service
    if let Some(sink) = service.service_sink.get() {
        sink.unregister().await;
    }
    // Unregister CLA
    if let Some(sink) = sender_cla.sink.get() {
        sink.unregister().await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use std::time::Duration;

    #[test]
    fn test_get_bundle_depth() {
        let src = "dtn://node1/service".parse::<Eid>().unwrap();
        let dst = "dtn://node2/service".parse::<Eid>().unwrap();

        // 1. Unsigned payload
        let payload = b"hello".to_vec();
        // Depth of non-bundle payload should be 0
        assert_eq!(get_bundle_depth(&payload), 0);

        // 2. Build one level bundle
        let (_, bundle1_bytes) = Builder::new(src.clone(), dst.clone())
            .with_payload(payload.into())
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .unwrap();

        // Depth of bundle1 should be 1
        assert_eq!(get_bundle_depth(&bundle1_bytes), 1);

        // 3. Nest bundle1 inside bundle2
        let (_, bundle2_bytes) = Builder::new(src.clone(), dst.clone())
            .with_payload(std::borrow::Cow::Borrowed(&bundle1_bytes))
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .unwrap();

        // Depth of bundle2 should be 2
        assert_eq!(get_bundle_depth(&bundle2_bytes), 2);
    }

    #[test]
    fn test_get_bundle_depth_unwraps_bibe_pdu_64443() {
        let src = "dtn://node1/service".parse::<Eid>().unwrap();
        let dst = "dtn://node2/bibe".parse::<Eid>().unwrap();

        let wrap_bibe = |inner: &[u8], tx_id: u32| -> Vec<u8> {
            let pdu_content = (tx_id, 0u32, hardy_cbor::encode::Bytes(inner));
            let pdu = (64443u32, pdu_content);
            let mut encoder = hardy_cbor::encode::Encoder::new();
            encoder.emit(&pdu);
            let bibe_payload = encoder.build();

            let (_, outer_bytes) = Builder::new(src.clone(), dst.clone())
                .with_payload(bibe_payload.into())
                .with_lifetime(Duration::from_secs(3600))
                .build(CreationTimestamp::now())
                .unwrap();
            outer_bytes.into_vec()
        };

        // Level 1: innermost application bundle
        let (_, lvl1) = Builder::new(src.clone(), dst.clone())
            .with_payload(b"deep-payload".to_vec().into())
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .unwrap();
        assert_eq!(get_bundle_depth(&lvl1), 1);

        // Level 2: BIBE-PDU (64443) wrapping lvl1
        let lvl2 = wrap_bibe(&lvl1, 1);
        assert_eq!(get_bundle_depth(&lvl2), 2);

        // Level 3: BIBE-PDU (64443) wrapping lvl2
        let lvl3 = wrap_bibe(&lvl2, 2);
        assert_eq!(get_bundle_depth(&lvl3), 3);

        // Mixed: raw bundle wrapping lvl3 -> depth 4
        let (_, lvl4_mixed) = Builder::new(src, dst)
            .with_payload(std::borrow::Cow::Borrowed(&lvl3))
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .unwrap();
        assert_eq!(get_bundle_depth(&lvl4_mixed), 4);
    }

    #[test]
    fn test_get_remaining_lifetime() {
        let src = "dtn://node1/service".parse::<Eid>().unwrap();
        let dst = "dtn://node2/service".parse::<Eid>().unwrap();

        // Create a bundle with lifetime 3600s
        let (bundle, _) = Builder::new(src, dst)
            .with_payload(b"hello".to_vec().into())
            .with_lifetime(Duration::from_secs(3600))
            .build(CreationTimestamp::now())
            .unwrap();

        // Remaining lifetime should be roughly 3600s
        let rem = get_remaining_lifetime(&bundle).unwrap();
        assert!(rem.as_secs() <= 3600);
        assert!(rem.as_secs() >= 3590); // Allow slight execution latency
    }

    fn make_forward_service(
        policy: VerifyPolicy,
        verbose: bool,
        target: Eid,
        sender: Eid,
    ) -> ForwardService {
        ForwardService {
            service_sink: OnceCell::new(),
            sender_cla: Arc::new(NoopSenderCla::default()),
            target_destination: target,
            sender_eid: sender,
            keystore: KeyStore::empty(),
            policy,
            verbose,
            lifetime: None,
            lifetime_default: 3600,
            max_depth: 10,
            outer_sign_key: None,
            outer_sign_key_file: None,
            outer_security_source: None,
            raw: false,
            max_size_bytes: DEFAULT_MAX_BUNDLE_SIZE_MB * 1024 * 1024,
        }
    }

    #[test]
    fn test_verify_policy_unsigned_behavior() -> anyhow::Result<()> {
        let args = Args::try_parse_from(["dtnforward", "-t", "dtn://relay/bibe"])?;
        assert_eq!(args.verify_policy, VerifyPolicy::Warn);

        let source: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/incoming".parse()?;
        let target: Eid = "dtn://relay/bibe".parse()?;
        let (_, unsigned) = Builder::new(source.clone(), dest.clone())
            .with_payload(b"inner".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;

        // Warn emits WARNING unconditionally even when verbose = false.
        let mut buf = Vec::new();
        let warn_svc =
            make_forward_service(VerifyPolicy::Warn, false, target.clone(), dest.clone());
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

        // Ignore stays silent.
        let mut buf = Vec::new();
        let ignore_svc =
            make_forward_service(VerifyPolicy::Ignore, false, target.clone(), dest.clone());
        assert_eq!(
            ignore_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert!(buf.is_empty());

        // Strict rejects unsigned bundles.
        let mut buf = Vec::new();
        let strict_svc = make_forward_service(VerifyPolicy::Strict, false, target, dest);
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
        let target: Eid = "dtn://relay/bibe".parse().unwrap();
        let sender: Eid = "dtn://node2/".parse().unwrap();
        let svc = make_forward_service(VerifyPolicy::Ignore, false, target, sender);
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
