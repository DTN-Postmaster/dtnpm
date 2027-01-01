use anyhow::{Context, Result};
use bytes::Bytes;
use clap::Parser;
use dtnpm_core::cli_security::{KeyStore, VerifyPolicy};
use dtnpm_core::{ExposeSecret, NoopSenderCla, SecretString, normalize_eid, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service as BpaService, ServiceSink};
use hardy_bpv7::{
    builder::Builder,
    eid::{Eid, NodeId, Service},
};
use std::sync::Arc;
use tokio::sync::OnceCell;

const DEFAULT_MAX_BUNDLE_SIZE_MB: u64 = 64;

/// Receive and decapsulate BIBE bundles, optionally rewriting EID aliases and preserving signatures.
#[derive(Parser, Debug)]
#[command(name = "dtnbib", version, about)]
struct Args {
    /// Local service to listen on for outer BIBE bundles (default = "bibe")
    #[arg(short, long, default_value = "bibe")]
    service: String,

    /// Target EID alias mappings (e.g. "dtn://f4jxq/=dtn://f4jxq-2/" or "dtn://f4jxq/").
    /// If only the alias prefix is provided, it is automatically mapped to the local node EID.
    #[arg(short, long, value_delimiter = ',')]
    alias: Vec<String>,

    /// Disable transit decapsulation and forwarding to third-party destinations.
    #[arg(long)]
    no_transit: bool,

    /// Keystore TOML file for signature verification
    #[arg(long)]
    keystore: Option<std::path::PathBuf>,

    /// Inline verification key (string or hex)
    #[arg(long)]
    verify_key: Option<SecretString>,

    /// Path to file containing verification key material
    #[arg(long)]
    verify_key_file: Option<std::path::PathBuf>,

    /// Verification policy for inner bundle signature (strict, warn, ignore)
    #[arg(long = "verify-policy", value_enum, default_value_t = VerifyPolicy::Warn)]
    verify_policy: VerifyPolicy,

    /// Inline key material for signing the re-injected inner bundle (string or hex)
    #[arg(long = "sign-key")]
    sign_key: Option<SecretString>,

    /// Path to file containing key material for signing the re-injected inner bundle
    #[arg(long = "sign-key-file")]
    sign_key_file: Option<std::path::PathBuf>,

    /// Security Source EID for the new BPSec signature (defaults to local node EID)
    #[arg(long = "security-source")]
    security_source: Option<String>,

    /// Maximum accepted outer bundle size in MiB before buffering (default = 64, 0 = unlimited)
    #[arg(long = "max-size-mb", default_value_t = DEFAULT_MAX_BUNDLE_SIZE_MB)]
    max_size_mb: u64,

    /// Enable verbose logging to stderr
    #[arg(short, long)]
    verbose: bool,

    /// Hardy gRPC daemon port
    #[arg(short, long)]
    port: Option<u16>,

    /// Use IPv6 address for local connection
    #[arg(short = '6', long)]
    ipv6: bool,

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

struct BibService {
    service_sink: OnceCell<Box<dyn ServiceSink>>,
    sender_cla: Arc<NoopSenderCla>,
    local_node_eid: Eid,
    alias_mappings: Vec<(String, String)>,
    no_transit: bool,
    keystore: KeyStore,
    policy: VerifyPolicy,
    verbose: bool,
    sign_key: Option<SecretString>,
    sign_key_file: Option<std::path::PathBuf>,
    security_source: Option<String>,
    max_size_bytes: u64,
}

impl BibService {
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

    fn parse_bibe_pdu(&self, payload_data: &[u8]) -> Result<Vec<u8>, anyhow::Error> {
        let (inner_bundle_bytes, _) =
            hardy_cbor::decode::parse_array(payload_data, |arr, _, _| {
                let record_type: u32 = arr.parse::<(u32, bool)>().map(|(v, _)| v)?;
                if record_type != 64443 {
                    return Err(hardy_cbor::decode::Error::UnexpectedTag);
                }

                let arr_offset = arr.offset();
                arr.parse_array(|content_arr, _, _| {
                    let _transmission_id: u64 =
                        content_arr.parse::<(u64, bool)>().map(|(v, _)| v)?;
                    let _retransmission_time: u64 =
                        content_arr.parse::<(u64, bool)>().map(|(v, _)| v)?;

                    let content_arr_offset = content_arr.offset();
                    let res: Result<Vec<u8>, hardy_cbor::decode::Error> =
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
                        });
                    res
                })
            })?;
        Ok(inner_bundle_bytes)
    }

    fn select_keystore_resign_key(
        &self,
        inner_parsed: &hardy_bpv7::parse::Parsed,
        is_signature_valid: bool,
    ) -> Option<dtnpm_core::cli_security::KeyMaterial> {
        if !is_signature_valid {
            return None;
        }
        if !payload_bib_security_source_matches(inner_parsed) {
            eprintln!(
                "WARNING: Refusing to re-sign inner bundle from {} with keystore key: payload BIB security_source does not match primary source.",
                inner_parsed.bundle.primary.id.source
            );
            return None;
        }
        let matching_keys = self
            .keystore
            .find_keys(&inner_parsed.bundle.primary.id.source);
        if let Some(key) = matching_keys.first() {
            if let hardy_bpv7::bpsec::key::Type::OctetSequence { key } = &key.key_type {
                if self.verbose {
                    eprintln!(
                        "Found matching key for original sender {} in keystore. Using it to re-sign.",
                        inner_parsed.bundle.primary.id.source
                    );
                }
                return Some(dtnpm_core::cli_security::KeyMaterial {
                    raw: key.expose_secret().to_vec(),
                });
            }
        } else if self.verbose {
            eprintln!(
                "WARNING: No matching key for original sender {} found in keystore to re-sign inner bundle.",
                inner_parsed.bundle.primary.id.source
            );
        }
        None
    }

    fn rewrite_eid(&self, eid: &Eid) -> Result<(Eid, bool), anyhow::Error> {
        let eid_str = eid.to_string();
        for (alias, local) in &self.alias_mappings {
            if eid_str.starts_with(alias) {
                let rewritten_str = format!("{}{}", local, &eid_str[alias.len()..]);
                let rewritten_eid = rewritten_str.parse::<Eid>()?;
                return Ok((rewritten_eid, true));
            }
        }
        Ok((eid.clone(), false))
    }
}

#[async_trait]
impl BpaService for BibService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        if self.verbose {
            eprintln!("Registered service EID: {}", source);
        }
        let _ = self.service_sink.set(sink);
    }

    async fn on_unregister(&self) {
        eprintln!("Error: Service unregistered (connection lost). Exiting.");
        std::process::exit(1);
    }

    async fn on_deliver(
        &self,
        _id: &hardy_bpv7::bundle::Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::stream::Segment>,
    ) -> hardy_bpa::services::Result<()> {
        if self.max_size_bytes > 0 && total_len > self.max_size_bytes {
            eprintln!(
                "WARNING: Dropping oversized outer bundle ({} bytes > {} byte limit).",
                total_len, self.max_size_bytes
            );
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: self.max_size_bytes,
            });
        }
        let data = hardy_bpa::stream::buffer_stream(stream, total_len).await?;
        if self.verbose {
            eprintln!("Received outer bundle CBOR of size {} bytes.", data.len());
        }

        // 1. Parse the outer bundle structure
        let outer_parsed = match hardy_bpv7::parse::parse(data.clone()) {
            Ok(parsed) => parsed,
            Err(e) => {
                eprintln!("WARNING: Failed to parse outer bundle: {}", e);
                return Ok(());
            }
        };

        // 2. Extract outer bundle payload block content
        let outer_payload = match outer_parsed.bundle.blocks.get(&1) {
            Some(block) => match block.payload(&outer_parsed.data) {
                Some(payload) => payload,
                None => {
                    eprintln!("WARNING: Failed to extract payload from outer bundle.");
                    return Ok(());
                }
            },
            None => {
                eprintln!("WARNING: Outer bundle does not have a payload block.");
                return Ok(());
            }
        };

        // 3. Decapsulate BIBE PDU (64443) or fallback to raw bundle bytes
        let inner_bundle_bytes = match self.parse_bibe_pdu(outer_payload) {
            Ok(bytes) => {
                if self.verbose {
                    eprintln!(
                        "Successfully parsed standard BIBE PDU (Administrative Record 64443)."
                    );
                }
                bytes
            }
            Err(e) => {
                if self.verbose {
                    eprintln!(
                        "Payload is not a standard BIBE PDU ({e}). Falling back to raw bundle."
                    );
                }
                outer_payload.to_vec()
            }
        };

        // 2. Parse inner bundle structure
        let inner_parsed = match hardy_bpv7::parse::parse(Bytes::from(inner_bundle_bytes.clone())) {
            Ok(parsed) => parsed,
            Err(e) => {
                eprintln!("WARNING: Failed to parse inner bundle: {}", e);
                return Ok(());
            }
        };

        let inner_source = inner_parsed.bundle.primary.id.source.clone();
        let inner_dest = inner_parsed.bundle.primary.destination.clone();

        if self.verbose {
            eprintln!(
                "Decapsulated inner bundle: id={} source={} destination={}",
                inner_parsed.bundle.primary.id.to_key(),
                inner_source,
                inner_dest
            );
        }

        // 3. Verify original signature of the inner bundle
        let is_signature_valid = match self.verify_incoming(
            &inner_bundle_bytes,
            &inner_source,
            &mut std::io::stderr(),
        ) {
            dtnpm::CliVerifyOutcome::Accept { signature_valid } => signature_valid,
            dtnpm::CliVerifyOutcome::Drop => return Ok(()),
        };

        // 4. Resolve EID Aliases / Rewriting
        let (rewritten_dest, eid_was_rewritten) = match self.rewrite_eid(&inner_dest) {
            Ok(res) => res,
            Err(e) => {
                eprintln!("ERROR: Failed to rewrite EID: {}", e);
                return Ok(());
            }
        };

        if eid_was_rewritten && self.verbose {
            eprintln!("EID rewritten: {} -> {}", inner_dest, rewritten_dest);
        }

        // 5. Transit check (exact NodeId authority match rather than string prefix matching)
        let is_local = is_local_destination(&rewritten_dest, &self.local_node_eid);

        if !is_local && self.no_transit {
            if self.verbose {
                eprintln!(
                    "Dropped transit inner bundle destined for {} due to --no-transit.",
                    rewritten_dest
                );
            }
            return Ok(());
        }

        // 6. Build and re-sign if necessary
        let (final_bundle, final_binbundle) = if eid_was_rewritten {
            // Extract original payload bytes from inner bundle
            let inner_payload = match inner_parsed.bundle.blocks.get(&1) {
                Some(block) => match block.payload(&inner_parsed.data) {
                    Some(payload) => payload,
                    None => {
                        eprintln!("WARNING: Failed to extract payload from inner bundle.");
                        return Ok(());
                    }
                },
                None => {
                    eprintln!("WARNING: Inner bundle does not have a payload block.");
                    return Ok(());
                }
            };

            // Rebuild inner bundle structure with rewritten destination EID
            let (rebuilt_bundle, rebuilt_binbundle) = match Builder::new(
                inner_parsed.bundle.primary.id.source.clone(),
                rewritten_dest.clone(),
            )
            .with_lifetime(inner_parsed.bundle.primary.lifetime)
            .with_flags(inner_parsed.bundle.primary.flags.clone())
            .with_payload(std::borrow::Cow::Borrowed(inner_payload))
            .build(inner_parsed.bundle.primary.id.timestamp.clone())
            {
                Ok(res) => res,
                Err(e) => {
                    eprintln!("ERROR: Failed to rebuild inner bundle: {}", e);
                    return Ok(());
                }
            };

            // Determine key to use for re-signing
            let mut key_to_use = None;

            if is_signature_valid {
                if self.sign_key.is_some() || self.sign_key_file.is_some() {
                    // Specific key provided via CLI
                    match dtnpm::load_cli_key(
                        self.sign_key.as_ref(),
                        self.sign_key_file.as_deref(),
                        "Signing key file",
                    ) {
                        Ok(k) => key_to_use = Some(k),
                        Err(e) => {
                            eprintln!("ERROR: Failed to load sign-key: {}", e);
                            return Ok(());
                        }
                    }
                } else {
                    // Find key matching original sender in keystore (only when security_source matches primary.id.source)
                    key_to_use = self.select_keystore_resign_key(&inner_parsed, is_signature_valid);
                }
            }

            if let Some(key_mat) = key_to_use {
                let sec_source = self
                    .security_source
                    .as_ref()
                    .and_then(|s| s.parse::<Eid>().ok())
                    .or_else(|| Some(inner_parsed.bundle.primary.id.source.clone()));

                if self.verbose {
                    eprintln!("Re-signing rewritten inner bundle...");
                }
                match dtnpm_core::cli_security::sign_bundle(
                    &rebuilt_binbundle.into_vec(),
                    &key_mat,
                    sec_source,
                ) {
                    Ok(res) => res,
                    Err(e) => {
                        eprintln!("ERROR: Failed to sign rebuilt inner bundle: {}", e);
                        return Ok(());
                    }
                }
            } else {
                (rebuilt_bundle, rebuilt_binbundle.into_vec())
            }
        } else {
            // No EID rewrite, keep original signed bytes
            (inner_parsed.bundle, inner_bundle_bytes)
        };

        // 7. Re-inject into local BPA
        if let Some(sink) = self.sender_cla.sink.get() {
            let mut bundle_stream = Bytes::from(final_binbundle);
            match sink.dispatch(None, None, &mut bundle_stream).await {
                Ok(_) => {
                    eprintln!(
                        "Re-injected inner bundle: {} -> {}",
                        final_bundle.primary.id.to_key(),
                        rewritten_dest
                    );
                }
                Err(e) => {
                    eprintln!("ERROR: Failed to re-inject bundle: {}", e);
                }
            }
        } else {
            eprintln!("ERROR: CLA sink not available to re-inject bundle.");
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

fn eid_node_id(eid: &Eid) -> Option<NodeId> {
    match eid {
        Eid::LocalNode(_) => Some(NodeId::LocalNode),
        Eid::LegacyIpn { fqnn, .. } | Eid::Ipn { fqnn, .. } => Some(NodeId::Ipn(*fqnn)),
        Eid::Dtn { node_name, .. } => Some(NodeId::Dtn(node_name.clone())),
        Eid::Null | Eid::Unknown { .. } => None,
    }
}

fn is_local_destination(dest: &Eid, local: &Eid) -> bool {
    if matches!(dest, Eid::Null) {
        return false;
    }
    match (eid_node_id(dest), eid_node_id(local)) {
        (Some(NodeId::LocalNode), Some(_)) => true,
        (Some(dest_node), Some(local_node)) => dest_node == local_node,
        _ => dest == local,
    }
}

/// Returns `true` iff `parsed` contains at least one BPSec BIB targeting payload block `#1`
/// and every payload BIB's `security_source` belongs to the same node authority as
/// `bundle.primary.id.source`.
fn payload_bib_security_source_matches(parsed: &hardy_bpv7::parse::Parsed) -> bool {
    let Some(primary_node) = eid_node_id(&parsed.bundle.primary.id.source) else {
        return false;
    };
    let mut has_payload_bib = false;
    for ops in parsed.bibs.values() {
        if ops.operations().contains_key(&1) {
            has_payload_bib = true;
            if eid_node_id(ops.source()) != Some(primary_node.clone()) {
                return false;
            }
        }
    }
    has_payload_bib
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Validate custom security source EID at startup if provided
    if let Some(ref sec_source_str) = args.security_source {
        normalize_eid(sec_source_str)
            .parse::<Eid>()
            .context("Invalid --security-source EID format")?;
    }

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

    // Register dynamically as a CLA with a retry loop to withstand transient BPA restarts
    let cla_name = format!("dtnbib-cla-{}", std::process::id());
    let mut node_ids = None;
    for i in 0..5 {
        match remote_bpa
            .register_cla(
                cla_name.clone(),
                sender_cla.clone(),
                None,
                hardy_bpa::cla::ClaInit::default(),
            )
            .await
        {
            Ok(ids) => {
                node_ids = Some(ids);
                break;
            }
            Err(e) => {
                if i == 4 {
                    return Err(anyhow::anyhow!(
                        "CLA registration failed after 5 attempts: {e}"
                    ));
                }
                if args.verbose {
                    eprintln!(
                        "WARNING: CLA registration failed (attempt {}): {}. Retrying in 1s...",
                        i + 1,
                        e
                    );
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
    let node_ids = node_ids
        .ok_or_else(|| anyhow::anyhow!("Registration timed out or returned no node IDs"))?;

    if args.verbose {
        eprintln!("Registered CLA with BPA node IDs: {:?}", node_ids);
    }

    // Resolve local node EID
    let local_node_eid = match node_ids.first() {
        Some(hardy_bpv7::eid::NodeId::Dtn(node_name)) => Eid::Dtn {
            node_name: node_name.clone(),
            service_name: "".into(),
        },
        Some(hardy_bpv7::eid::NodeId::Ipn(fqnn)) => Eid::Ipn {
            fqnn: *fqnn,
            service_number: 0,
        },
        _ => {
            return Err(anyhow::anyhow!("Could not determine local node EID"));
        }
    };

    if args.verbose {
        eprintln!("Local node EID: {}", local_node_eid);
    }

    // Parse alias mappings
    let mut alias_mappings = Vec::new();
    for alias_arg in &args.alias {
        if let Some(pos) = alias_arg.find('=') {
            let (alias, local) = alias_arg.split_at(pos);
            let local = &local[1..]; // skip '='
            let normalized_alias = normalize_eid(alias);
            let normalized_local = normalize_eid(local);
            alias_mappings.push((normalized_alias, normalized_local));
        } else {
            // Auto-resolve local node EID base
            let normalized_alias = normalize_eid(alias_arg);
            let local_str = local_node_eid.to_string();
            alias_mappings.push((normalized_alias, local_str));
        }
    }

    if args.verbose && !alias_mappings.is_empty() {
        eprintln!("Alias mappings configured:");
        for (alias, local) in &alias_mappings {
            eprintln!("  {} => {}", alias, local);
        }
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

    let service = Arc::new(BibService {
        service_sink: OnceCell::new(),
        sender_cla: sender_cla.clone(),
        local_node_eid,
        alias_mappings,
        no_transit: args.no_transit,
        keystore,
        policy: args.verify_policy,
        verbose: args.verbose,
        sign_key: args.sign_key,
        sign_key_file: args.sign_key_file,
        security_source: args.security_source,
        max_size_bytes: args.max_size_mb.saturating_mul(1024 * 1024),
    });

    let service_id = if let Ok(num) = args.service.parse::<u32>() {
        Service::Ipn(num)
    } else {
        Service::Dtn(args.service.clone().into())
    };

    let mut registered_eid = None;
    for i in 0..5 {
        match remote_bpa
            .register_service(service_id.clone(), service.clone())
            .await
        {
            Ok(eid) => {
                registered_eid = Some(eid);
                break;
            }
            Err(e) => {
                if i == 4 {
                    return Err(anyhow::anyhow!(
                        "Service registration failed after 5 attempts: {e}"
                    ));
                }
                if args.verbose {
                    eprintln!(
                        "WARNING: Service registration failed (attempt {}): {}. Retrying in 1s...",
                        i + 1,
                        e
                    );
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    }
    let registered_eid = registered_eid
        .ok_or_else(|| anyhow::anyhow!("Registration timed out or failed to register endpoint"))?;

    eprintln!("Listening for BIBE bundles on: {}", registered_eid);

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

    #[test]
    fn test_cbor_bibe_pdu_roundtrip() {
        let inner_bundle_data = b"hello nested bundle".to_vec();

        // Build standard BIBE-PDU
        let transmission_id: u32 = 42;
        let pdu_content = (
            transmission_id,
            0u32,
            hardy_cbor::encode::Bytes(&inner_bundle_data),
        );
        let pdu = (64443u32, pdu_content);

        let mut encoder = hardy_cbor::encode::Encoder::new();
        encoder.emit(&pdu);
        let bibe_pdu_bytes = encoder.build();

        // Parse standard BIBE-PDU using our helper
        let service = BibService {
            service_sink: OnceCell::new(),
            sender_cla: Arc::new(NoopSenderCla::default()),
            local_node_eid: "dtn://node2/".parse().unwrap(),
            alias_mappings: vec![],
            no_transit: false,
            keystore: KeyStore::empty(),
            policy: VerifyPolicy::Ignore,
            verbose: false,
            sign_key: None,
            sign_key_file: None,
            security_source: None,
            max_size_bytes: DEFAULT_MAX_BUNDLE_SIZE_MB * 1024 * 1024,
        };

        let parsed_bytes = service.parse_bibe_pdu(&bibe_pdu_bytes).unwrap();
        assert_eq!(parsed_bytes, inner_bundle_data);
    }

    #[test]
    fn test_is_local_destination_uses_exact_node_authority() {
        let local_dtn: Eid = "dtn://node1/".parse().unwrap();
        let same_dtn: Eid = "dtn://node1/svc".parse().unwrap();
        let prefix_spoof_dtn: Eid = "dtn://node10/svc".parse().unwrap();
        assert!(is_local_destination(&same_dtn, &local_dtn));
        assert!(!is_local_destination(&prefix_spoof_dtn, &local_dtn));

        let local_ipn: Eid = "ipn:1.0".parse().unwrap();
        let same_ipn: Eid = "ipn:1.42".parse().unwrap();
        let other_ipn: Eid = "ipn:10.42".parse().unwrap();
        assert!(is_local_destination(&same_ipn, &local_ipn));
        assert!(!is_local_destination(&other_ipn, &local_ipn));
    }

    fn make_bib_service(
        policy: VerifyPolicy,
        verbose: bool,
        keystore: KeyStore,
        local_node_eid: Eid,
    ) -> BibService {
        BibService {
            service_sink: OnceCell::new(),
            sender_cla: Arc::new(NoopSenderCla::default()),
            local_node_eid,
            alias_mappings: vec![],
            no_transit: false,
            keystore,
            policy,
            verbose,
            sign_key: None,
            sign_key_file: None,
            security_source: None,
            max_size_bytes: DEFAULT_MAX_BUNDLE_SIZE_MB * 1024 * 1024,
        }
    }

    #[test]
    fn test_verify_policy_unsigned_and_valid_behavior() -> anyhow::Result<()> {
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::time::Duration;

        let args = Args::try_parse_from(["dtnbib"])?;
        assert_eq!(args.verify_policy, VerifyPolicy::Warn);

        let local: Eid = "dtn://node2/".parse()?;
        let source: Eid = "dtn://node1/sender".parse()?;
        let dest: Eid = "dtn://node2/incoming".parse()?;
        let (_, unsigned) = Builder::new(source.clone(), dest)
            .with_payload(b"inner-bibe".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;

        let secret = "bib-test-secret";
        let key_mat = dtnpm_core::cli_security::load_key(Some(secret), None)?;
        let (_, signed) = dtnpm_core::cli_security::sign_bundle(&unsigned, &key_mat, None)?;
        let mut ks = KeyStore::empty();
        ks.add_key("dtn://node1/*", secret.as_bytes());

        // Warn emits WARNING unconditionally even when verbose = false.
        let mut buf = Vec::new();
        let warn_svc = make_bib_service(VerifyPolicy::Warn, false, ks.clone(), local.clone());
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

        // Valid signed bundle reports signature_valid = true (needed for re-signing on alias rewrite).
        let mut buf = Vec::new();
        assert_eq!(
            warn_svc.verify_incoming(&signed, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: true
            }
        );
        assert!(buf.is_empty());

        // Ignore stays silent and does not claim signature_valid.
        let mut buf = Vec::new();
        let ignore_svc = make_bib_service(VerifyPolicy::Ignore, false, ks.clone(), local.clone());
        assert_eq!(
            ignore_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Accept {
                signature_valid: false
            }
        );
        assert!(buf.is_empty());

        // Strict fails closed on unsigned bundles.
        let mut buf = Vec::new();
        let strict_svc = make_bib_service(VerifyPolicy::Strict, false, ks, local);
        assert_eq!(
            strict_svc.verify_incoming(&unsigned, &source, &mut buf),
            dtnpm::CliVerifyOutcome::Drop
        );
        assert!(String::from_utf8(buf)?.contains("WARNING: Unsigned bundle received from"));

        Ok(())
    }

    #[test]
    fn test_select_keystore_resign_key_requires_security_source_concordance() -> anyhow::Result<()>
    {
        use hardy_bpv7::creation_timestamp::CreationTimestamp;
        use std::time::Duration;

        let local: Eid = "dtn://node2/".parse()?;
        let alice: Eid = "dtn://alice/sender".parse()?;
        let bob: Eid = "dtn://bob/signer".parse()?;
        let dest: Eid = "dtn://alias/incoming".parse()?;

        let (_, unsigned) = Builder::new(alice.clone(), dest)
            .with_payload(b"alias-rewrite-payload".to_vec().into())
            .with_lifetime(Duration::from_secs(60))
            .build(CreationTimestamp::now())
            .map_err(|e| anyhow::anyhow!("failed to build bundle: {e}"))?;

        let alice_secret = "alice-shared-secret";
        let bob_secret = "bob-shared-secret";
        let alice_key = dtnpm_core::cli_security::load_key(Some(alice_secret), None)?;
        let bob_key = dtnpm_core::cli_security::load_key(Some(bob_secret), None)?;

        let (_, valid_alice_signed) =
            dtnpm_core::cli_security::sign_bundle(&unsigned, &alice_key, Some(alice.clone()))?;
        let (_, spoofed_bob_signed) =
            dtnpm_core::cli_security::sign_bundle(&unsigned, &bob_key, Some(bob))?;

        let mut ks = KeyStore::empty();
        ks.add_key("dtn://alice/*", alice_secret.as_bytes());
        ks.add_key("dtn://bob/*", bob_secret.as_bytes());

        let svc = make_bib_service(VerifyPolicy::Warn, false, ks, local);

        // Concordant payload BIB (security_source node == primary.id.source node): allowed to re-sign.
        let valid_parsed = hardy_bpv7::parse::parse(Bytes::from(valid_alice_signed))
            .map_err(|e| anyhow::anyhow!("parse valid: {e}"))?;
        let resign_ok = svc.select_keystore_resign_key(&valid_parsed, true);
        assert_eq!(
            resign_ok.map(|k| k.raw),
            Some(alice_secret.as_bytes().to_vec())
        );

        // Mismatched security_source (bob signing alice's bundle): MUST refuse keystore re-signing
        // even if caller passed is_signature_valid = true.
        let spoofed_parsed = hardy_bpv7::parse::parse(Bytes::from(spoofed_bob_signed))
            .map_err(|e| anyhow::anyhow!("parse spoofed: {e}"))?;
        assert!(
            svc.select_keystore_resign_key(&spoofed_parsed, true)
                .is_none(),
            "dtnbib must never re-sign with alice's keystore key when security_source != primary.id.source"
        );

        // Unsigned bundle: MUST refuse keystore re-signing even if caller passed is_signature_valid = true.
        let unsigned_parsed = hardy_bpv7::parse::parse(Bytes::from(unsigned.into_vec()))
            .map_err(|e| anyhow::anyhow!("parse unsigned: {e}"))?;
        assert!(
            svc.select_keystore_resign_key(&unsigned_parsed, true)
                .is_none(),
            "dtnbib must not re-sign when no payload BIB exists"
        );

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
        let local: Eid = "dtn://node2/".parse().unwrap();
        let svc = make_bib_service(VerifyPolicy::Ignore, false, KeyStore::empty(), local);
        let recv_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut stream = TrackingRejectStream {
            recv_called: recv_called.clone(),
        };
        let bundle_id = hardy_bpv7::bundle::Id {
            source: "dtn://node1/sender".parse().unwrap(),
            timestamp: hardy_bpv7::creation_timestamp::CreationTimestamp::now(),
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
