//! CLI utility to query local or remote DTN Postmaster `/atlas` services
//! over BPv7 (CBOR by default for compact HF links, or `--text`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use dtnpm_core::atlas::{
    AtlasQueryKind, AtlasRequest, AtlasSnapshot, MAX_ATLAS_RESPONSE_BYTES, decode_cbor_response,
    encode_cbor_request,
};
use dtnpm_core::duration::{format_duration, parse_duration};
use dtnpm_core::heard_store::now_unix_ms;
use dtnpm_core::mesh_blocks::{apply_routing_extensions, attach_empty_treb};
use dtnpm_core::{ExposeSecret, SecretString, normalize_eid, resolve_grpc_port};
use hardy_bpa::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Application, ApplicationSink, StatusNotify};
use hardy_bpa::stream::{Receiver, Segment, buffer_stream};
use hardy_bpv7::builder::Builder;
use hardy_bpv7::bundle::Id;
use hardy_bpv7::creation_timestamp::CreationTimestamp;
use hardy_bpv7::eid::{Eid, Service};
use hardy_bpv7::status_report::ReasonCode;
use time::OffsetDateTime;
use tokio::sync::{OnceCell, mpsc};

#[derive(Parser, Debug)]
#[clap(
    name = "dtnatlas",
    version,
    author,
    about = "Query local or remote DTN Postmaster /atlas neighbor, alias, and contact directories"
)]
struct Args {
    /// Positional arguments:
    /// - Remote: `<TARGET_EID> [COMMAND] [QUERY_ARG]`
    /// - Local (`--local`): `[COMMAND] [QUERY_ARG]`
    #[clap(value_name = "ARG")]
    positionals: Vec<String>,

    /// Query the local node's own `/atlas` endpoint
    #[clap(long)]
    local: bool,

    /// Maximum observation age filter (e.g. `30m`, `6h`, `2d`)
    #[clap(long = "max-age")]
    max_age: Option<String>,

    /// Maximum entries per section (CBOR mode only)
    #[clap(long, conflicts_with = "text")]
    limit: Option<u16>,

    /// Send and display raw UTF-8 text instead of compact CBOR
    #[clap(long, conflicts_with = "cbor")]
    text: bool,

    /// Force compact CBOR wire encoding (default)
    #[clap(long, conflicts_with = "text")]
    cbor: bool,

    /// Response timeout (e.g. `30s`, `2m`)
    #[clap(short = 'W', long, default_value = "60s")]
    timeout: String,

    /// Local gRPC port (default = 50051)
    #[clap(short, long)]
    port: Option<u16>,

    /// Use IPv6 for gRPC connection
    #[clap(short = '6', long)]
    ipv6: bool,

    /// Optional Bearer authentication token for protected gRPC BPA endpoints
    #[clap(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Path to a file containing the Bearer authentication token
    #[clap(long = "token-file", value_name = "FILE", env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<std::path::PathBuf>,

    /// Optional Unix Domain Socket path for connecting to a protected local BPA
    #[clap(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,

    /// Comma-separated APRS New n-N future path (e.g. `VHF2-2,TCPCL1-1`)
    #[clap(long = "aprs-path")]
    aprs_path: Option<String>,

    /// Inline key material for BPSec BIB bundle signing
    #[clap(long = "sign-key")]
    sign_key: Option<SecretString>,

    /// Path to file containing key material for BPSec BIB bundle signing
    #[clap(long = "sign-key-file")]
    sign_key_file: Option<std::path::PathBuf>,

    /// Security Source EID for BPSec BIB
    #[clap(long = "security-source")]
    security_source: Option<String>,
}

const MAX_ATLAS_REPLY_BYTES: u64 = MAX_ATLAS_RESPONSE_BYTES as u64;

fn node_eid_matches(source: &Eid, expected_target: &Eid) -> bool {
    match (source, expected_target) {
        (Eid::Dtn { node_name: s, .. }, Eid::Dtn { node_name: t, .. }) => {
            s.node_name.eq_ignore_ascii_case(&t.node_name)
        }
        (Eid::Ipn { fqnn: s, .. }, Eid::Ipn { fqnn: t, .. }) => s == t,
        _ => false,
    }
}

struct AtlasClientApp {
    local_eid: OnceCell<Eid>,
    expected_target: OnceCell<Eid>,
    sink: OnceCell<Box<dyn ApplicationSink>>,
    reply_tx: mpsc::Sender<Vec<u8>>,
}

#[async_trait]
impl Application for AtlasClientApp {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ApplicationSink>) {
        let _ = self.local_eid.set(source.clone());
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
        if total_len > MAX_ATLAS_REPLY_BYTES {
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: MAX_ATLAS_REPLY_BYTES,
            });
        }
        if let Some(expected) = self.expected_target.get()
            && !node_eid_matches(&bundle_id.source, expected)
        {
            return Ok(());
        }
        let data = buffer_stream(stream, total_len).await?;
        let _ = self.reply_tx.send(data.to_vec()).await;
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

fn resolve_positional_args(
    local: bool,
    positionals: &[String],
) -> anyhow::Result<(Option<String>, String, Option<String>)> {
    if local {
        if positionals.len() > 2 {
            anyhow::bail!("Too many arguments for --local (expected `[COMMAND] [QUERY_ARG]`)");
        }
        let command = positionals
            .first()
            .cloned()
            .unwrap_or_else(|| "summary".to_string());
        let query_arg = positionals.get(1).cloned();
        Ok((None, command, query_arg))
    } else {
        let Some(target) = positionals.first().cloned() else {
            anyhow::bail!("Target EID is required unless --local is set");
        };
        if positionals.len() > 3 {
            anyhow::bail!(
                "Too many positional arguments (expected `<TARGET_EID> [COMMAND] [QUERY_ARG]`)"
            );
        }
        let command = positionals
            .get(1)
            .cloned()
            .unwrap_or_else(|| "summary".to_string());
        let query_arg = positionals.get(2).cloned();
        Ok((Some(target), command, query_arg))
    }
}

struct ParsedCliQuery {
    target: Option<String>,
    kind: AtlasQueryKind,
    max_age_sec: Option<u64>,
    filter: Option<String>,
}

fn parse_cli_query(args: &Args) -> anyhow::Result<ParsedCliQuery> {
    let (target, raw_cmd, query_arg) = resolve_positional_args(args.local, &args.positionals)?;
    let max_age_sec = if let Some(ref raw) = args.max_age {
        Some(
            parse_duration(raw)
                .map_err(|e| anyhow::anyhow!("Invalid --max-age '{raw}': {e}"))?
                .as_secs(),
        )
    } else {
        None
    };

    let cmd = raw_cmd.trim().to_ascii_uppercase();
    let kind = match cmd.as_str() {
        "SUMMARY" => AtlasQueryKind::Summary,
        "HEARD" => AtlasQueryKind::Heard,
        "ALIASES" | "ALIAS" => AtlasQueryKind::Aliases,
        "CONTACTS" | "PEERS" => AtlasQueryKind::Contacts,
        "GROUPS" | "ANSRVR" => AtlasQueryKind::Groups,
        "FIND" => {
            if query_arg.as_deref().is_none_or(|s| s.trim().is_empty()) {
                anyhow::bail!("`find` requires a search term");
            }
            AtlasQueryKind::Find
        }
        "ALL" => AtlasQueryKind::All,
        "HELP" => AtlasQueryKind::Help,
        other => anyhow::bail!(
            "Unknown command '{other}' (expected summary, heard, aliases, contacts, groups, find, all, help)"
        ),
    };
    Ok(ParsedCliQuery {
        target,
        kind,
        max_age_sec,
        filter: query_arg,
    })
}

fn sanitize_term(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn sanitize_text_reply(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn build_text_command(
    kind: AtlasQueryKind,
    max_age_sec: Option<u64>,
    filter: Option<&str>,
) -> String {
    let age_suffix = max_age_sec.map(|s| format!(" {s}s")).unwrap_or_default();
    match kind {
        AtlasQueryKind::Summary => "SUMMARY".to_string(),
        AtlasQueryKind::Heard => format!("HEARD{age_suffix}"),
        AtlasQueryKind::Aliases => "ALIASES".to_string(),
        AtlasQueryKind::Contacts => "CONTACTS".to_string(),
        AtlasQueryKind::Groups => "GROUPS".to_string(),
        AtlasQueryKind::Find => format!("FIND {}", sanitize_term(filter.unwrap_or(""))),
        AtlasQueryKind::All => format!("ALL{age_suffix}"),
        AtlasQueryKind::Help => "HELP".to_string(),
    }
}

fn print_snapshot(snap: &AtlasSnapshot) {
    let call = snap
        .callsign
        .as_deref()
        .map(sanitize_term)
        .unwrap_or_else(|| "-".to_string());
    let grid = snap
        .grid
        .as_deref()
        .map(|g| format!(" [{}]", sanitize_term(g)))
        .unwrap_or_default();
    println!(
        "Atlas: {} ({})  digipeater={}{}  truncated={}",
        sanitize_term(&snap.node_eid),
        call,
        snap.is_digipeater,
        grid,
        snap.truncated
    );

    if let Some(ref al) = snap.aliases {
        if !al.supported_aliases.is_empty() {
            let clean: Vec<String> = al
                .supported_aliases
                .iter()
                .map(|s| sanitize_term(s))
                .collect();
            println!("  Node aliases : {}", clean.join(", "));
        }
        if !al.trapped_aliases.is_empty() {
            let clean: Vec<String> = al
                .trapped_aliases
                .iter()
                .map(|s| sanitize_term(s))
                .collect();
            println!("  Trapped      : {}", clean.join(", "));
        }
        for c in &al.cla_aliases {
            let clean: Vec<String> = c.aliases.iter().map(|s| sanitize_term(s)).collect();
            println!(
                "  CLA {:<12} ({:<11}): {}",
                sanitize_term(&c.cla_name),
                sanitize_term(&c.cla_type),
                clean.join(", ")
            );
        }
    }

    if !snap.groups.is_empty() {
        println!("\nANSRVR Groups ({}):", snap.groups.len());
        for g in &snap.groups {
            println!(
                "  {:<20} members={}",
                sanitize_term(&g.name),
                g.member_count
            );
        }
    }

    if !snap.heard.is_empty() {
        let now_ms = now_unix_ms();
        println!("\nHeard Stations ({}):", snap.heard.len());
        println!(
            "  {:<10} {:<18} {:<12} {:<13} {:<4} {:<8} {:<11} {:<6} {:<6} AGE",
            "CALL", "EID", "CLA", "SOURCE", "VER", "SNR", "FREQ(MHz)", "GRID", "BW"
        );
        for h in &snap.heard {
            let age_s =
                u64::try_from(now_ms.saturating_sub(h.last_seen_ms).max(0) / 1000).unwrap_or(0);
            let age_str = format_duration(Duration::from_secs(age_s));
            let eid = h
                .node_id
                .as_deref()
                .map(sanitize_term)
                .unwrap_or_else(|| "-".to_string());
            let ver = if h.verified { "yes" } else { "no" };
            let snr = h
                .snr_db
                .filter(|s| s.is_finite())
                .map(|s| format!("{s:.1}dB"))
                .unwrap_or_else(|| "-".to_string());
            let freq = h
                .freq_hz
                .map(|f| format!("{:.4}", (f as f64) / 1_000_000.0))
                .unwrap_or_else(|| "-".to_string());
            let grid = h
                .grid
                .as_deref()
                .map(sanitize_term)
                .unwrap_or_else(|| "-".to_string());
            let bw = h
                .bw_hz
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  {:<10} {:<18} {:<12} {:<13} {:<4} {:<8} {:<11} {:<6} {:<6} {}",
                sanitize_term(&h.callsign),
                eid,
                sanitize_term(&h.cla_name),
                h.source.as_str(),
                ver,
                snr,
                freq,
                grid,
                bw,
                age_str
            );
        }
    }

    if !snap.contacts.is_empty() {
        println!("\nContacts ({}):", snap.contacts.len());
        for c in &snap.contacts {
            let nid = c
                .node_id
                .as_deref()
                .map(sanitize_term)
                .unwrap_or_else(|| "-".to_string());
            let sched = c
                .schedule_expr
                .as_deref()
                .map(sanitize_term)
                .unwrap_or_default();
            println!(
                "  {:<14} {:<18} {:<12} {:<10} {:<10} {}",
                sanitize_term(&c.target),
                nid,
                sanitize_term(&c.cla),
                c.schedule_kind.as_str(),
                sanitize_term(&c.state),
                sched
            );
        }
    }

    if !snap.routes.is_empty() {
        println!("\nRoutes ({}):", snap.routes.len());
        for r in &snap.routes {
            println!(
                "  {} -> {} ({})",
                sanitize_term(&r.pattern),
                r.next_hop
                    .as_deref()
                    .map(sanitize_term)
                    .unwrap_or_else(|| "-".to_string()),
                sanitize_term(&r.action)
            );
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.token.is_some() && args.token_file.is_none() {
        eprintln!(
            "Warning: passing --token / DTN_HDY_TOKEN inline exposes secrets in process args/env; prefer --token-file"
        );
    }
    if args.sign_key.is_some() && args.sign_key_file.is_none() {
        eprintln!(
            "Warning: passing --sign-key inline exposes key material; prefer --sign-key-file"
        );
    }
    let ParsedCliQuery {
        target: target_arg,
        kind,
        max_age_sec,
        filter,
    } = parse_cli_query(&args)?;
    let timeout = parse_duration(&args.timeout)
        .map_err(|e| anyhow::anyhow!("Invalid --timeout '{}': {e}", args.timeout))?;

    let grpc_port = resolve_grpc_port(args.port);
    let grpc_addr = if args.ipv6 {
        format!("http://[::1]:{grpc_port}")
    } else {
        format!("http://127.0.0.1:{grpc_port}")
    };
    let resolved_token =
        dtnpm::resolve_bearer_token(args.token.clone(), args.token_file.as_deref())?;
    let (remote_bpa, _grpc_guard) = dtnpm_core::create_remote_bpa(
        &grpc_addr,
        resolved_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    )?;

    let (reply_tx, mut reply_rx) = mpsc::channel::<Vec<u8>>(4);
    let app = Arc::new(AtlasClientApp {
        local_eid: OnceCell::new(),
        expected_target: OnceCell::new(),
        sink: OnceCell::new(),
        reply_tx,
    });
    let service_id = Service::Dtn(format!("dtnatlas-{}", std::process::id()).into());
    let source_eid = remote_bpa
        .register_application(service_id, app.clone())
        .await
        .context("Failed to register dtnatlas client application with BPA")?;

    let sink = app
        .sink
        .get()
        .ok_or_else(|| anyhow::anyhow!("dtnatlas sink not initialized"))?;

    let result = async {
        let target_eid: Eid = if args.local {
            match &source_eid {
                Eid::Dtn { node_name, .. } => format!("dtn://{}/atlas", node_name.node_name)
                    .parse()
                    .context("Invalid derived local atlas EID")?,
                Eid::Ipn { fqnn, .. } => {
                    format!("ipn:{}.{}.0", fqnn.allocator_id, fqnn.node_number)
                        .parse()
                        .context("Invalid derived local IPN atlas EID")?
                }
                other => anyhow::bail!("Cannot derive local atlas EID from '{other}'"),
            }
        } else {
            let raw_target = target_arg
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("Target EID is required unless --local is set"))?;
            let mut normalized = normalize_eid(raw_target);
            if normalized.ends_with('/') {
                normalized.push_str("atlas");
            }
            normalized
                .parse()
                .with_context(|| format!("Invalid target EID '{raw_target}'"))?
        };
        let _ = app.expected_target.set(target_eid.clone());

        let use_text = args.text;
        let payload = if use_text {
            build_text_command(kind, max_age_sec, filter.as_deref()).into_bytes()
        } else {
            let req = AtlasRequest {
                kind,
                max_age_sec,
                filter,
                limit: args.limit,
            };
            encode_cbor_request(&req).map_err(|e| anyhow::anyhow!(e))?
        };

        if args.aprs_path.is_some() || args.sign_key.is_some() || args.sign_key_file.is_some() {
            let mut builder = Builder::new(source_eid.clone(), target_eid.clone())
                .with_lifetime(timeout.max(Duration::from_secs(60)));
            if let Some(ref aprs) = args.aprs_path {
                builder = apply_routing_extensions(builder, None, Some(aprs.as_str()), None)
                    .map_err(|e| anyhow::anyhow!("Invalid --aprs-path '{aprs}': {e}"))?;
                builder = attach_empty_treb(builder)
                    .map_err(|e| anyhow::anyhow!("Failed to attach TREB block: {e}"))?;
            }
            let (bundle, raw_bytes) = builder
                .with_payload(payload.into())
                .build(CreationTimestamp::now())
                .context("Failed to build Atlas query bundle")?;
            let (_bundle, wire_bytes) = dtnpm::maybe_sign_cli_bundle(
                bundle,
                raw_bytes.into_vec(),
                args.sign_key.as_ref(),
                args.sign_key_file.as_deref(),
                args.security_source.as_deref(),
                false,
            )?;
            let sender_cla = Arc::new(dtnpm_core::NoopSenderCla::default());
            remote_bpa
                .register_cla(
                    format!("dtnatlas-{}", std::process::id()),
                    sender_cla.clone(),
                    None,
                    Default::default(),
                )
                .await
                .context("Failed to register temporary sender CLA for APRS/BPSec Atlas query")?;
            let cla_sink = sender_cla
                .sink
                .get()
                .ok_or_else(|| anyhow::anyhow!("NoopSenderCla sink not initialized"))?;
            let dispatch_res = cla_sink
                .dispatch(None, None, &mut hardy_bpa::Bytes::from(wire_bytes))
                .await
                .context("Failed to dispatch Atlas query bundle");
            cla_sink.unregister().await;
            let _ = dispatch_res?;
        } else {
            sink.send(
                target_eid.clone(),
                hardy_bpa::Bytes::from(payload),
                timeout.max(Duration::from_secs(60)),
                None,
            )
            .await
            .context("Failed to send Atlas query bundle")?;
        }

        let reply = tokio::time::timeout(timeout, reply_rx.recv())
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "Timed out after {} waiting for reply from {target_eid}",
                    args.timeout
                )
            })?
            .ok_or_else(|| anyhow::anyhow!("Atlas client channel closed"))?;

        if use_text {
            println!("{}", sanitize_text_reply(&String::from_utf8_lossy(&reply)));
        } else {
            let snap = decode_cbor_response(&reply).map_err(|e| anyhow::anyhow!(e))?;
            print_snapshot(&snap);
        }

        Ok::<(), anyhow::Error>(())
    }
    .await;

    sink.unregister().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_query_and_text_command() {
        let args = Args::parse_from(["dtnatlas", "dtn://statb/atlas", "heard", "--max-age", "6h"]);
        let parsed = parse_cli_query(&args).unwrap();
        assert_eq!(parsed.target.as_deref(), Some("dtn://statb/atlas"));
        assert_eq!(parsed.kind, AtlasQueryKind::Heard);
        assert_eq!(parsed.max_age_sec, Some(6 * 3600));
        assert_eq!(parsed.filter, None);
        assert_eq!(
            build_text_command(parsed.kind, parsed.max_age_sec, parsed.filter.as_deref()),
            "HEARD 21600s"
        );
    }

    #[test]
    fn test_local_positional_args_and_ansi_sanitization() {
        let a1 = Args::parse_from(["dtnatlas", "--local"]);
        let p1 = parse_cli_query(&a1).unwrap();
        assert_eq!(p1.target, None);
        assert_eq!(p1.kind, AtlasQueryKind::Summary);

        let a2 = Args::parse_from(["dtnatlas", "--local", "heard"]);
        let p2 = parse_cli_query(&a2).unwrap();
        assert_eq!(p2.target, None);
        assert_eq!(p2.kind, AtlasQueryKind::Heard);

        let a3 = Args::parse_from(["dtnatlas", "--local", "find", "K6ORJ"]);
        let p3 = parse_cli_query(&a3).unwrap();
        assert_eq!(p3.target, None);
        assert_eq!(p3.kind, AtlasQueryKind::Find);
        assert_eq!(p3.filter.as_deref(), Some("K6ORJ"));

        assert_eq!(sanitize_term("K6ORJ\x1b[31m\n"), "K6ORJ [31m ");
        assert_eq!(
            sanitize_text_reply("LINE1\x1b\nLINE2\tOK"),
            "LINE1\nLINE2\tOK"
        );
    }

    #[test]
    fn test_args_debug_redacts_token_and_sign_key() {
        let args = Args::parse_from([
            "dtnatlas",
            "--local",
            "--token",
            "atlas-secret-token",
            "--sign-key",
            "atlas-secret-sign-key",
        ]);
        let dbg = format!("{args:?}");
        assert!(!dbg.contains("atlas-secret-token"));
        assert!(!dbg.contains("atlas-secret-sign-key"));
        assert!(dbg.contains("REDACTED"));
    }
}
