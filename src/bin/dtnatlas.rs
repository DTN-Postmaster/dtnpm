//! CLI utility to query local or remote DTN Postmaster `/atlas` services
//! over BPv7 (CBOR by default for compact HF links, or `--text`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use dtnpm_core::atlas::{
    AtlasQueryKind, AtlasRequest, AtlasSnapshot, decode_cbor_response, encode_cbor_request,
};
use dtnpm_core::duration::{format_duration, parse_duration};
use dtnpm_core::heard_store::now_unix_ms;
use dtnpm_core::mesh_blocks::{apply_routing_extensions, attach_empty_treb};
use dtnpm_core::{normalize_eid, resolve_grpc_port};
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
    /// Target Atlas service EID (e.g. `dtn://statb/atlas`). Optional when `--local` is used.
    #[clap(index = 1)]
    target: Option<String>,

    /// Query command: summary | heard | aliases | contacts | groups | find | all | help
    #[clap(index = 2, default_value = "summary")]
    command: String,

    /// Optional search term for `find`
    #[clap(index = 3)]
    query_arg: Option<String>,

    /// Query the local node's own `/atlas` endpoint
    #[clap(long)]
    local: bool,

    /// Maximum observation age filter (e.g. `30m`, `6h`, `2d`)
    #[clap(long = "max-age")]
    max_age: Option<String>,

    /// Maximum entries per section
    #[clap(long)]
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
    token: Option<String>,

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
    sign_key: Option<String>,

    /// Path to file containing key material for BPSec BIB bundle signing
    #[clap(long = "sign-key-file")]
    sign_key_file: Option<String>,

    /// Security Source EID for BPSec BIB
    #[clap(long = "security-source")]
    security_source: Option<String>,
}

struct AtlasClientApp {
    local_eid: OnceCell<Eid>,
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
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _ack_requested: bool,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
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

fn parse_cli_query(args: &Args) -> anyhow::Result<(AtlasQueryKind, Option<u64>, Option<String>)> {
    let max_age_sec = if let Some(ref raw) = args.max_age {
        Some(
            parse_duration(raw)
                .map_err(|e| anyhow::anyhow!("Invalid --max-age '{raw}': {e}"))?
                .as_secs(),
        )
    } else {
        None
    };

    let cmd = args.command.trim().to_ascii_uppercase();
    let kind = match cmd.as_str() {
        "SUMMARY" => AtlasQueryKind::Summary,
        "HEARD" => AtlasQueryKind::Heard,
        "ALIASES" | "ALIAS" => AtlasQueryKind::Aliases,
        "CONTACTS" | "PEERS" => AtlasQueryKind::Contacts,
        "GROUPS" | "ANSRVR" => AtlasQueryKind::Groups,
        "FIND" => {
            if args
                .query_arg
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                anyhow::bail!("`find` requires a search term as the 3rd positional argument");
            }
            AtlasQueryKind::Find
        }
        "ALL" => AtlasQueryKind::All,
        "HELP" => AtlasQueryKind::Help,
        other => anyhow::bail!(
            "Unknown command '{other}' (expected summary, heard, aliases, contacts, groups, find, all, help)"
        ),
    };
    Ok((kind, max_age_sec, args.query_arg.clone()))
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
        AtlasQueryKind::Find => format!("FIND {}", filter.unwrap_or("")),
        AtlasQueryKind::All => format!("ALL{age_suffix}"),
        AtlasQueryKind::Help => "HELP".to_string(),
    }
}

fn print_snapshot(snap: &AtlasSnapshot) {
    let call = snap.callsign.as_deref().unwrap_or("-");
    let grid = snap
        .grid
        .as_deref()
        .map(|g| format!(" [{g}]"))
        .unwrap_or_default();
    println!(
        "Atlas: {} ({})  digipeater={}{}  truncated={}",
        snap.node_eid, call, snap.is_digipeater, grid, snap.truncated
    );

    if let Some(ref al) = snap.aliases {
        if !al.supported_aliases.is_empty() {
            println!("  Node aliases : {}", al.supported_aliases.join(", "));
        }
        if !al.trapped_aliases.is_empty() {
            println!("  Trapped      : {}", al.trapped_aliases.join(", "));
        }
        for c in &al.cla_aliases {
            println!(
                "  CLA {:<12} ({:<11}): {}",
                c.cla_name,
                c.cla_type,
                c.aliases.join(", ")
            );
        }
    }

    if !snap.groups.is_empty() {
        println!("\nANSRVR Groups ({}):", snap.groups.len());
        for g in &snap.groups {
            println!("  {:<20} members={}", g.name, g.member_count);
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
            let age_s = u64::try_from((now_ms - h.last_seen_ms).max(0) / 1000).unwrap_or(0);
            let age_str = format_duration(Duration::from_secs(age_s));
            let eid = h.node_id.as_deref().unwrap_or("-");
            let ver = if h.verified { "yes" } else { "no" };
            let snr = h
                .snr_db
                .map(|s| format!("{s:.1}dB"))
                .unwrap_or_else(|| "-".to_string());
            let freq = h
                .freq_hz
                .map(|f| format!("{:.4}", (f as f64) / 1_000_000.0))
                .unwrap_or_else(|| "-".to_string());
            let grid = h.grid.as_deref().unwrap_or("-");
            let bw = h
                .bw_hz
                .map(|b| b.to_string())
                .unwrap_or_else(|| "-".to_string());
            println!(
                "  {:<10} {:<18} {:<12} {:<13} {:<4} {:<8} {:<11} {:<6} {:<6} {}",
                h.callsign,
                eid,
                h.cla_name,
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
            let nid = c.node_id.as_deref().unwrap_or("-");
            let sched = c.schedule_expr.as_deref().unwrap_or("");
            println!(
                "  {:<14} {:<18} {:<12} {:<10} {:<10} {}",
                c.target,
                nid,
                c.cla,
                c.schedule_kind.as_str(),
                c.state,
                sched
            );
        }
    }

    if !snap.routes.is_empty() {
        println!("\nRoutes ({}):", snap.routes.len());
        for r in &snap.routes {
            println!(
                "  {} -> {} ({})",
                r.pattern,
                r.next_hop.as_deref().unwrap_or("-"),
                r.action
            );
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let (kind, max_age_sec, filter) = parse_cli_query(&args)?;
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
        resolved_token.as_deref(),
        args.socket.as_deref(),
    )?;

    let (reply_tx, mut reply_rx) = mpsc::channel::<Vec<u8>>(4);
    let app = Arc::new(AtlasClientApp {
        local_eid: OnceCell::new(),
        sink: OnceCell::new(),
        reply_tx,
    });
    let service_id = Service::Dtn(format!("dtnatlas-{}", std::process::id()).into());
    let source_eid = remote_bpa
        .register_application(service_id, app.clone())
        .await
        .context("Failed to register dtnatlas client application with BPA")?;

    let target_eid: Eid = if args.local {
        let base = source_eid.to_string();
        let node_part = base
            .strip_prefix("dtn://")
            .and_then(|r| r.split('/').next())
            .ok_or_else(|| anyhow::anyhow!("Cannot derive local node from EID '{source_eid}'"))?;
        format!("dtn://{node_part}/atlas")
            .parse()
            .context("Invalid derived local atlas EID")?
    } else {
        let raw_target = args
            .target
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

    let sink = app
        .sink
        .get()
        .ok_or_else(|| anyhow::anyhow!("dtnatlas sink not initialized"))?;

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
        let (_bundle, wire_bytes) = dtnpm_core::cli_security::maybe_sign_bundle(
            bundle,
            raw_bytes.into_vec(),
            args.sign_key.as_deref(),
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
        let _ = cla_sink
            .dispatch(None, None, &mut hardy_bpa::Bytes::from(wire_bytes))
            .await
            .context("Failed to dispatch Atlas query bundle")?;
        cla_sink.unregister().await;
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
        println!("{}", String::from_utf8_lossy(&reply));
    } else {
        let snap = decode_cbor_response(&reply).map_err(|e| anyhow::anyhow!(e))?;
        print_snapshot(&snap);
    }

    sink.unregister().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_query_and_text_command() {
        let args = Args::parse_from(["dtnatlas", "dtn://statb/atlas", "heard", "--max-age", "6h"]);
        let (kind, age, filter) = parse_cli_query(&args).unwrap();
        assert_eq!(kind, AtlasQueryKind::Heard);
        assert_eq!(age, Some(6 * 3600));
        assert_eq!(filter, None);
        assert_eq!(
            build_text_command(kind, age, filter.as_deref()),
            "HEARD 21600s"
        );
    }
}
