#![cfg(all(feature = "cla-aprs", feature = "mod-rego-routing"))]

//! End-to-end integration tests for `dtnpm-cla-aprs-kiss` embedded in `HamServer`
//! with a mock KISS TCP server and upstream `dtnpm-mod-rego-routing` filtering.

mod common;

use core::num::NonZeroU64;
use std::borrow::Cow;
use std::net::TcpListener as StdTcpListener;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use dtnpm::config::cla::{ClaConfig, ClaType, Tcpclv4HamConfig};
use dtnpm::config::{GrpcConfig, HamConfig, RouteConfig, StorageConfig};
use dtnpm::server::HamServer;
use dtnpm_cla_aprs_kiss::{
    AprsMessage, Ax25Address, Ax25UiFrame, CMD_DATA, KissStreamDecoder, MAX_KISS_FRAME_LEN,
    encode_aprs_ack, encode_data_frame, parse_aprs_message,
};
use dtnpm_core::mesh_blocks::apply_routing_extensions;
use hardy_async::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::cla::{
    Acceptance, Cla, ClaAddress, ClaInit, ForwardBundleResult, Result as ClaResult, Sink as ClaSink,
};
use hardy_bpa::services::{Result as ServiceResult, Service, ServiceSink, StatusNotify};
use hardy_bpa::stream::{Receiver, Segment, buffer_stream};
use hardy_bpv7::builder::Builder;
use hardy_bpv7::bundle::Id;
use hardy_bpv7::creation_timestamp::CreationTimestamp;
use hardy_bpv7::eid::{Eid, NodeId, Service as ServiceId};
use hardy_bpv7::parse::parse;
use hardy_bpv7::status_report::ReasonCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OnceCell, mpsc};
use tokio::time::timeout;

fn alloc_port() -> u16 {
    StdTcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
}

#[derive(Debug, Clone)]
struct DeliveredBundle {
    source: Eid,
    destination: Eid,
    payload: Vec<u8>,
}

struct RecordingService {
    sink: OnceCell<Box<dyn ServiceSink>>,
    tx: mpsc::Sender<DeliveredBundle>,
}

impl RecordingService {
    fn new() -> (Arc<Self>, mpsc::Receiver<DeliveredBundle>) {
        let (tx, rx) = mpsc::channel(32);
        (
            Arc::new(Self {
                sink: OnceCell::new(),
                tx,
            }),
            rx,
        )
    }
}

#[async_trait]
impl Service for RecordingService {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ServiceSink>) {
        let _ = self.sink.set(sink);
    }
    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ServiceResult<()> {
        let raw = buffer_stream(stream, total_len).await?;
        let parsed = parse(raw).expect("valid delivered BPv7 bundle");
        let payload = parsed
            .bundle
            .blocks
            .get(&1)
            .and_then(|blk| blk.payload(&parsed.data))
            .unwrap_or(&[])
            .to_vec();
        let _ = self
            .tx
            .send(DeliveredBundle {
                source: parsed.bundle.primary.id.source,
                destination: parsed.bundle.primary.destination,
                payload,
            })
            .await;
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }
}

struct TestInjectorCla {
    sink: OnceCell<Box<dyn ClaSink>>,
}

impl TestInjectorCla {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sink: OnceCell::new(),
        })
    }

    async fn dispatch(&self, raw: Vec<u8>) {
        let sink = self.sink.get().expect("injector CLA not registered");
        let mut bytes = Bytes::from(raw);
        let acc = sink
            .dispatch(None, None, &mut bytes)
            .await
            .expect("injector dispatch failed");
        assert_eq!(acc, Acceptance::Accepted);
    }
}

#[async_trait]
impl Cla for TestInjectorCla {
    async fn on_register(
        &self,
        sink: Box<dyn ClaSink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &ClaAddress,
        _bundle_id: &Id,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> ClaResult<ForwardBundleResult> {
        Ok(ForwardBundleResult::NoNeighbour)
    }
}

struct MockKissTnc {
    stream: TcpStream,
    decoder: KissStreamDecoder,
    pending: std::collections::VecDeque<Ax25UiFrame>,
}

impl MockKissTnc {
    async fn accept(listener: &TcpListener) -> Self {
        let (stream, _) = timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("timed out waiting for AprsKissCla TCP connection")
            .expect("accept KISS TCP client");
        Self {
            stream,
            decoder: KissStreamDecoder::new(MAX_KISS_FRAME_LEN),
            pending: std::collections::VecDeque::new(),
        }
    }

    async fn send_ui_frame(&mut self, frame: &Ax25UiFrame) {
        let raw_ax25 = frame.encode().expect("encode AX.25 UI frame");
        let kiss = encode_data_frame(0, &raw_ax25).expect("encode KISS frame");
        self.stream
            .write_all(&kiss)
            .await
            .expect("write KISS frame to CLA");
        self.stream.flush().await.expect("flush KISS frame");
    }

    async fn recv_ui_frame(&mut self, wait: Duration) -> Option<Ax25UiFrame> {
        if let Some(frame) = self.pending.pop_front() {
            return Some(frame);
        }
        let deadline = tokio::time::Instant::now() + wait;
        let mut buf = [0u8; 1024];
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let read = match timeout(remaining, self.stream.read(&mut buf)).await {
                Ok(Ok(0)) => return None,
                Ok(Ok(n)) => n,
                Ok(Err(_)) | Err(_) => return None,
            };
            for kf in self.decoder.push_bytes(&buf[..read]) {
                if kf.command == CMD_DATA && kf.port == 0 {
                    let ui = Ax25UiFrame::decode(&kf.payload).expect("valid AX.25 UI from CLA");
                    self.pending.push_back(ui);
                }
            }
            if let Some(frame) = self.pending.pop_front() {
                return Some(frame);
            }
        }
    }
}

fn build_bundle(
    src: &str,
    dst: &str,
    payload: &[u8],
    aprs_path: Option<&str>,
    spray_quota: Option<u32>,
) -> Vec<u8> {
    let builder = Builder::new(src.parse().expect("src"), dst.parse().expect("dst"))
        .with_payload(Cow::Borrowed(payload))
        .with_lifetime(Duration::from_secs(3600));
    let builder = apply_routing_extensions(builder, Some(8), aprs_path, spray_quota)
        .expect("apply routing extensions");
    builder
        .build(CreationTimestamp::now())
        .expect("build BPv7 bundle")
        .1
        .into_vec()
}

fn make_tcp_peer_config(node_id: &str, tcp_port: u16, peers: Vec<String>) -> HamConfig {
    HamConfig {
        node_id: node_id.to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: vec![ClaConfig {
            name: "tcp0".to_string(),
            enabled: true,
            advertise: true,
            cla_type: ClaType::TcpClv4(Tcpclv4HamConfig {
                address: Some(format!("127.0.0.1:{tcp_port}").parse().expect("tcp addr")),
                listeners: None,
                require_tls: Some(false),
                peers: (!peers.is_empty()).then_some(peers),
                disabled_peers: Vec::new(),
                segment_mru: None,
                transfer_mru: None,
            }),
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            modem_process: None,
            cat_control: None,
        }],
        routes: Vec::new(),
        ..Default::default()
    }
}

async fn wait_for_tcp_listening(port: u16) {
    let addr = format!("127.0.0.1:{port}");
    for _ in 0..50 {
        if TcpStream::connect(&addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("TCP listener on {addr} did not become ready in time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_aprs_kiss_bidirectional_local_dtn_alias_explicit_routes_and_filtering() {
    let kiss_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock KISS TCP listener");
    let kiss_addr = kiss_listener.local_addr().expect("kiss local_addr");

    let tcp_a = alloc_port();
    let tcp_n0coll = alloc_port();
    let tcp_fallback = alloc_port();

    // Start remote DTN peer N0COLL (`dtn://n0coll/`) and fallback relay (`dtn://tcp-fallback/`).
    let srv_n0coll = HamServer::new(make_tcp_peer_config("dtn://n0coll/", tcp_n0coll, vec![]))
        .await
        .expect("create n0coll server");
    let (n0coll_chat_svc, mut n0coll_chat_rx) = RecordingService::new();
    srv_n0coll
        .service_tracker()
        .register_service_with_type(
            ServiceId::Dtn("chat".into()),
            n0coll_chat_svc,
            "Test N0COLL Chat",
        )
        .await
        .expect("register n0coll chat service");
    let run_n0coll = common::RunningHamServer::spawn(srv_n0coll);

    let srv_fallback = HamServer::new(make_tcp_peer_config(
        "dtn://tcp-fallback/",
        tcp_fallback,
        vec![],
    ))
    .await
    .expect("create fallback server");
    let (fb_files_svc, mut fb_files_rx) = RecordingService::new();
    srv_fallback
        .service_tracker()
        .register_service_with_type(
            ServiceId::Dtn("files".into()),
            fb_files_svc,
            "Test Fallback Files",
        )
        .await
        .expect("register fallback files service");
    let run_fallback = common::RunningHamServer::spawn(srv_fallback);

    wait_for_tcp_listening(tcp_n0coll).await;
    wait_for_tcp_listening(tcp_fallback).await;

    // Configure Station A (`dtn://n0call-2/`, callsign `N0CALL-10`) with:
    //  - `aprs-kiss` CLA (`aprs0`) connected to mock KISS TCP server
    //  - `explicit-destinations = ["F4ABC-7"]` on `aprs0` (no APRS alias needed)
    //  - static `[[routes]]` for `dtn://k2stat/**` -> `dtn://aprs-gw/`
    //  - fallback static route `dtn://tcp-fallback/**` (and `dtn://f4abc-7/files` -> `dtn://tcp-fallback/`)
    //  - TCPCLv4 CLA connecting to `dtn://n0coll/` and `dtn://tcp-fallback/`
    let aprs_cla_json = serde_json::json!({
        "callsign": "N0CALL-10",
        "kiss-addr": kiss_addr.to_string(),
        "kiss-port": 0,
        "local-callsigns": ["N0CALL"],
        "local-target-eid": "dtn://n0call-2/chat",
        "gateway-eid": "dtn://aprs-gw/",
        "tx-path": ["WIDE1-1"],
        "tocall": "APZDTN",
        "explicit-destinations": ["F4ABC-7"],
        "rate-limit-bytes-per-sec": 4096,
        "burst-capacity-bytes": 4096,
        "rf-rate-limit-per-min": 120,
        "tx-retry-delays-secs": [5],
        "reconnect-initial-ms": 100,
        "reconnect-max-ms": 500,
    });

    let cfg_a = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: vec![
            ClaConfig {
                name: "aprs0".to_string(),
                enabled: true,
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "aprs-kiss".to_string(),
                    config: aprs_cla_json,
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: vec!["2M".to_string()],
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "tcp0".to_string(),
                enabled: true,
                advertise: true,
                cla_type: ClaType::TcpClv4(Tcpclv4HamConfig {
                    address: Some(format!("127.0.0.1:{tcp_a}").parse().expect("tcp_a")),
                    listeners: None,
                    require_tls: Some(false),
                    peers: Some(vec![
                        format!("127.0.0.1:{tcp_n0coll}"),
                        format!("127.0.0.1:{tcp_fallback}"),
                    ]),
                    disabled_peers: Vec::new(),
                    segment_mru: None,
                    transfer_mru: None,
                }),
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                modem_process: None,
                cat_control: None,
            },
        ],
        routes: vec![
            RouteConfig {
                pattern: "dtn://k2stat/**".to_string(),
                cla: "aprs0".to_string(),
                next_hop: Some("dtn://aprs-gw/".to_string()),
                action: None,
            },
            RouteConfig {
                pattern: "dtn://f4abc-7/files".to_string(),
                cla: "tcp0".to_string(),
                next_hop: Some("dtn://tcp-fallback/".to_string()),
                action: None,
            },
        ],
        ..Default::default()
    };

    let srv_a = HamServer::new(cfg_a)
        .await
        .expect("create station A server");
    let cla_mgr_a = srv_a.cla_manager();
    let bpa_a = srv_a.bpa();

    // Register local `/chat` receiver on Station A (`dtn://n0call-2/chat`) and test injector CLA.
    let (local_chat_svc, mut local_chat_rx) = RecordingService::new();
    srv_a
        .service_tracker()
        .register_service_with_type(
            ServiceId::Dtn("chat".into()),
            local_chat_svc,
            "Test Local Chat",
        )
        .await
        .expect("register local chat service");

    let injector = TestInjectorCla::new();
    bpa_a
        .register_cla(
            "test-injector".to_string(),
            injector.clone(),
            None,
            ClaInit::default(),
        )
        .await
        .expect("register test injector CLA");

    let run_a = common::RunningHamServer::spawn(srv_a);

    // Accept the KISS TCP connection from `AprsKissCla`.
    let mut tnc = MockKissTnc::accept(&kiss_listener).await;

    // Wait until `dtn://aprs-gw/` and TCPCLv4 peers (`dtn://n0coll/`, `dtn://tcp-fallback/`) are up.
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Verify `ClaManager` exposes `cla_type = "aprs-kiss"` and TNC protocol `"aprs-kiss"`.
    let overview = cla_mgr_a.list_clas_overview().await;
    let aprs_summary = overview
        .clas
        .iter()
        .find(|c| c.name == "aprs0")
        .expect("aprs0 must appear in ClaManager overview");
    assert_eq!(aprs_summary.cla_type, "aprs-kiss");
    assert_eq!(aprs_summary.tnc.protocol, "aprs-kiss");
    assert!(aprs_summary.tnc.online, "aprs0 TNC should report online");

    // -------------------------------------------------------------------------
    // 1. Inbound Local Inbox (`N0CALL` -> `dtn://n0call-2/chat`) + RF ACK
    // -------------------------------------------------------------------------
    let inbound_local = Ax25UiFrame {
        destination: Ax25Address::parse("APZDTN").expect("tocall"),
        source: Ax25Address::parse("K1SRC-7").expect("src"),
        digipeaters: vec![Ax25Address::parse_digipeater("WIDE1-1*").expect("digi")],
        info: b":N0CALL   :Hello local inbox{42".to_vec(),
    };
    tnc.send_ui_frame(&inbound_local).await;

    let delivered_local = timeout(Duration::from_secs(5), local_chat_rx.recv())
        .await
        .expect("timeout waiting for local inbox chat bundle")
        .expect("local_chat_rx closed");
    assert_eq!(delivered_local.source.to_string(), "dtn://k1src-7/chat");
    assert_eq!(
        delivered_local.destination.to_string(),
        "dtn://n0call-2/chat"
    );
    assert_eq!(delivered_local.payload, b"Hello local inbox");

    let ack_frame = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected RF ACK for local inbox message");
    assert_eq!(ack_frame.source.format_normalized(), "N0CALL-10");
    assert_eq!(
        parse_aprs_message(&ack_frame.info).expect("parse RF ACK"),
        AprsMessage::Ack {
            addressee: "K1SRC-7".to_string(),
            msgno: "42".to_string(),
        }
    );

    // -------------------------------------------------------------------------
    // 2. Inbound `DTN`-alias forwarding (`M0CALL` -> `N0COLL` via `WIDE1-1*,DTN`)
    // -------------------------------------------------------------------------
    let inbound_dtn_alias = Ax25UiFrame {
        destination: Ax25Address::parse("APZDTN").expect("tocall"),
        source: Ax25Address::parse("M0CALL").expect("src"),
        digipeaters: vec![
            Ax25Address::parse_digipeater("WIDE1-1*").expect("digi1"),
            Ax25Address::parse_digipeater("DTN").expect("digi2"),
        ],
        info: b":N0COLL   :Bridge via DTN{77".to_vec(),
    };
    tnc.send_ui_frame(&inbound_dtn_alias).await;

    let delivered_n0coll = timeout(Duration::from_secs(5), n0coll_chat_rx.recv())
        .await
        .expect("timeout waiting for DTN-aliased forward to dtn://n0coll/chat")
        .expect("n0coll_chat_rx closed");
    assert_eq!(delivered_n0coll.source.to_string(), "dtn://m0call/chat");
    assert_eq!(
        delivered_n0coll.destination.to_string(),
        "dtn://n0coll/chat"
    );
    assert_eq!(delivered_n0coll.payload, b"Bridge via DTN");

    let ack_dtn = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected RF ACK for DTN-aliased message");
    assert_eq!(
        parse_aprs_message(&ack_dtn.info).expect("parse DTN RF ACK"),
        AprsMessage::Ack {
            addressee: "M0CALL".to_string(),
            msgno: "77".to_string(),
        }
    );

    // -------------------------------------------------------------------------
    // 3a. Outbound `/chat` <= 67B routed via `APRS` alias (`APRS1-1`)
    // -------------------------------------------------------------------------
    let out_alias = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://w1aprs-9/chat",
        b"Hi over APRS alias!",
        Some("APRS1-1"),
        None,
    );
    injector.dispatch(out_alias).await;

    let tx_alias = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX frame routed via APRS1-1 alias");
    assert_eq!(tx_alias.source.format_normalized(), "N0CALL-10");
    assert_eq!(tx_alias.destination.format_normalized(), "APZDTN");
    let AprsMessage::Text {
        addressee,
        text,
        msgno,
    } = parse_aprs_message(&tx_alias.info).expect("parse outbound APRS alias msg")
    else {
        panic!("expected APRS Text frame");
    };
    assert_eq!(addressee, "W1APRS-9");
    assert_eq!(text, "Hi over APRS alias!");
    if let Some(m) = msgno {
        let reply_ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("W1APRS-9").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("encode ack"),
        };
        tnc.send_ui_frame(&reply_ack).await;
    }

    // -------------------------------------------------------------------------
    // 3b. Outbound `/chat` <= 67B routed via `explicit-destinations` (no `APRS` alias)
    // -------------------------------------------------------------------------
    let out_explicit = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://f4abc-7/chat",
        b"Explicit destination chat!",
        None,
        None,
    );
    injector.dispatch(out_explicit).await;

    let tx_explicit = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX frame via explicit-destinations");
    let AprsMessage::Text {
        addressee,
        text,
        msgno,
    } = parse_aprs_message(&tx_explicit.info).expect("parse explicit dest msg")
    else {
        panic!("expected APRS Text frame");
    };
    assert_eq!(addressee, "F4ABC-7");
    assert_eq!(text, "Explicit destination chat!");
    if let Some(m) = msgno {
        let reply_ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("F4ABC-7").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("encode ack"),
        };
        tnc.send_ui_frame(&reply_ack).await;
    }

    // -------------------------------------------------------------------------
    // 3c. Outbound `/chat` <= 67B routed via static `[[routes]]` (`dtn://k2stat/**`)
    // -------------------------------------------------------------------------
    let exact_67 = "X".repeat(67);
    let out_static = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://k2stat/chat",
        exact_67.as_bytes(),
        None,
        None,
    );
    injector.dispatch(out_static).await;

    let tx_static = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX frame via static [[routes]]");
    let AprsMessage::Text {
        addressee,
        text,
        msgno,
    } = parse_aprs_message(&tx_static.info).expect("parse static route msg")
    else {
        panic!("expected APRS Text frame");
    };
    assert_eq!(addressee, "K2STAT");
    assert_eq!(text, exact_67);
    if let Some(m) = msgno {
        let reply_ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("K2STAT").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("encode ack"),
        };
        tnc.send_ui_frame(&reply_ack).await;
    }

    // -------------------------------------------------------------------------
    // 4. Non-`/chat` and `> 67B` bundles must fall back / NOT transmit on APRS RF
    // -------------------------------------------------------------------------
    // 4a. Non-`/chat` to `dtn://f4abc-7/files` falls back to `dtn://tcp-fallback/` (NOT APRS RF).
    //     Note: `dtn://tcp-fallback/` forwards or we check delivery when targeting `dtn://tcp-fallback/files`
    //     or verify `dtn://f4abc-7/files` reaches `tcp-fallback` and NEVER APRS RF.
    let non_chat_alias = build_bundle(
        "dtn://n0call-2/files",
        "dtn://w1aprs-9/files",
        b"small-file",
        Some("APRS1-1"),
        None,
    );
    injector.dispatch(non_chat_alias).await;

    // 4b. Non-`/chat` matching static wildcard `dtn://k2stat/**` -> `dtn://aprs-gw/` must NOT hit APRS RF.
    let non_chat_static = build_bundle(
        "dtn://n0call-2/files",
        "dtn://k2stat/files",
        b"small-file",
        None,
        None,
    );
    injector.dispatch(non_chat_static).await;

    // 4c. Oversized `/chat` (68B > 67B) via `APRS1-1` alias AND via explicit destination must NOT hit APRS RF.
    let oversized_payload = vec![b'Z'; 68];
    let oversized_alias = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://w1aprs-9/chat",
        &oversized_payload,
        Some("APRS1-1"),
        None,
    );
    injector.dispatch(oversized_alias).await;

    let oversized_explicit = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://f4abc-7/chat",
        &oversized_payload,
        None,
        None,
    );
    injector.dispatch(oversized_explicit).await;

    // 4d. Plain Spray-and-Wait `/chat` <= 67B must exclude APRS CLA by default.
    let snw_chat = build_bundle(
        "dtn://n0call-2/chat",
        "dtn://w9snw/chat",
        b"SnW no APRS",
        None,
        Some(4),
    );
    injector.dispatch(snw_chat).await;

    // 4e. Non-`/chat` bundle for `dtn://tcp-fallback/files` with direct TCPCLv4 fallback succeeds over TCP.
    let fallback_files = build_bundle(
        "dtn://n0call-2/files",
        "dtn://tcp-fallback/files",
        b"via-tcp-fallback",
        None,
        None,
    );
    injector.dispatch(fallback_files).await;
    let delivered_fb = timeout(Duration::from_secs(5), fb_files_rx.recv())
        .await
        .expect("timeout waiting for TCP fallback /files delivery")
        .expect("fb_files_rx closed");
    assert_eq!(delivered_fb.payload, b"via-tcp-fallback");

    // 4f. Confirm ZERO unexpected APRS frames were emitted onto RF.
    let unexpected = tnc.recv_ui_frame(Duration::from_millis(300)).await;
    assert!(
        unexpected.is_none(),
        "non-/chat or >67B bundle unexpectedly transmitted on APRS RF: {unexpected:?}"
    );

    common::shutdown_all([run_a, run_n0coll, run_fallback]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aprs_kiss_runtime_handle_lifecycle_and_cla_manager_controls() {
    let kiss_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock KISS TCP listener");
    let kiss_addr = kiss_listener.local_addr().expect("kiss local_addr");

    let aprs_cla_json = serde_json::json!({
        "callsign": "N0CALL-10",
        "kiss-addr": kiss_addr.to_string(),
        "kiss-port": 0,
        "reconnect-initial-ms": 50,
        "reconnect-max-ms": 200,
    });

    let cfg = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: vec![ClaConfig {
            name: "aprs0".to_string(),
            enabled: true,
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "aprs-kiss".to_string(),
                config: aprs_cla_json,
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            modem_process: None,
            cat_control: None,
        }],
        routes: Vec::new(),
        ..Default::default()
    };

    let srv = HamServer::new(cfg).await.expect("create server");
    let cla_mgr = srv.cla_manager();
    let run_srv = common::RunningHamServer::spawn(srv);

    // Accept initial connection.
    let _conn1 = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Pause -> TNC goes offline; Resume -> reconnects.
    cla_mgr.pause_cla("aprs0").await.expect("pause aprs0");
    let paused_summary = cla_mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "aprs0")
        .expect("aprs0 summary");
    assert_eq!(paused_summary.cla_type, "aprs-kiss");
    assert!(!paused_summary.tnc.online);

    cla_mgr.resume_cla("aprs0").await.expect("resume aprs0");
    let _conn2 = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Disable -> TNC offline; Enable -> reconnects.
    cla_mgr.disable_cla("aprs0").await.expect("disable aprs0");
    let disabled_summary = cla_mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "aprs0")
        .expect("aprs0 summary");
    assert!(!disabled_summary.tnc.online);

    cla_mgr.enable_cla("aprs0").await.expect("enable aprs0");
    let _conn3 = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let enabled_summary = cla_mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "aprs0")
        .expect("aprs0 summary");
    assert!(enabled_summary.tnc.online);

    // Abort should succeed cleanly.
    cla_mgr.abort_cla("aprs0").await.expect("abort aprs0");

    common::shutdown_all([run_srv]).await;
}

/// Capture CLA advertising a virtual peer node so tests can verify whether bundles
/// fell back to an alternate route instead of being shadowed by a dormant/paused APRS CLA.
struct ForwardCaptureCla {
    sink: OnceCell<Box<dyn ClaSink>>,
    peer_node: NodeId,
    tx: mpsc::Sender<(Eid, Vec<u8>)>,
}

impl ForwardCaptureCla {
    fn new(peer_node: &str) -> (Arc<Self>, mpsc::Receiver<(Eid, Vec<u8>)>) {
        let (tx, rx) = mpsc::channel(32);
        (
            Arc::new(Self {
                sink: OnceCell::new(),
                peer_node: peer_node.parse().expect("valid peer node"),
                tx,
            }),
            rx,
        )
    }

    async fn connect_peer(&self) {
        let sink = self.sink.get().expect("capture CLA not registered");
        let addr = ClaAddress::Private(Bytes::from(self.peer_node.to_string()));
        sink.add_peer(addr, std::slice::from_ref(&self.peer_node))
            .await
            .expect("add_peer on capture CLA");
    }
}

#[async_trait]
impl Cla for ForwardCaptureCla {
    async fn on_register(
        &self,
        sink: Box<dyn ClaSink>,
        _node_ids: &[NodeId],
        _max_bundle_size: Option<NonZeroU64>,
    ) {
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {}

    async fn forward(
        &self,
        _lane: Option<u32>,
        _cla_addr: &ClaAddress,
        _bundle_id: &Id,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> ClaResult<ForwardBundleResult> {
        let raw = buffer_stream(stream, total_len).await?;
        let parsed = parse(raw).expect("valid forwarded bundle");
        let payload = parsed
            .bundle
            .blocks
            .get(&1)
            .and_then(|blk| blk.payload(&parsed.data))
            .unwrap_or(&[])
            .to_vec();
        let _ = self
            .tx
            .send((parsed.bundle.primary.destination, payload))
            .await;
        Ok(ForwardBundleResult::Sent)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_aprs_kiss_dormant_boot_no_dial_and_no_route_shadowing_until_enabled() {
    let kiss_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock KISS TCP listener");
    let kiss_addr = kiss_listener.local_addr().expect("kiss local_addr");

    let aprs_cla_json = serde_json::json!({
        "callsign": "N0CALL-10",
        "kiss-addr": kiss_addr.to_string(),
        "kiss-port": 0,
        "explicit-destinations": ["F4DORM-7"],
        "rate-limit-bytes-per-sec": 4096,
        "burst-capacity-bytes": 4096,
        "rf-rate-limit-per-min": 120,
        "tx-retry-delays-secs": [5],
        "reconnect-initial-ms": 50,
        "reconnect-max-ms": 200,
    });

    let cfg_a = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: vec![ClaConfig {
            name: "aprs0".to_string(),
            enabled: false,
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "aprs-kiss".to_string(),
                config: aprs_cla_json,
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            modem_process: None,
            cat_control: None,
        }],
        routes: vec![RouteConfig {
            pattern: "dtn://**".to_string(),
            cla: "fallback0".to_string(),
            next_hop: Some("dtn://tcp-fallback/".to_string()),
            action: None,
        }],
        ..Default::default()
    };

    let srv = HamServer::new(cfg_a).await.expect("create server");
    let cla_mgr = srv.cla_manager();
    let bpa = srv.bpa();

    let (fallback_cla, mut fb_rx) = ForwardCaptureCla::new("dtn://tcp-fallback/");
    bpa.register_cla(
        "fallback0".to_string(),
        fallback_cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register fallback CLA");

    let injector = TestInjectorCla::new();
    bpa.register_cla(
        "test-injector".to_string(),
        injector.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register test injector CLA");

    let run_srv = common::RunningHamServer::spawn(srv);
    fallback_cla.connect_peer().await;

    // 1. Dormant `enabled = false` boot must perform ZERO TCP dials.
    assert!(
        timeout(Duration::from_millis(250), kiss_listener.accept())
            .await
            .is_err(),
        "disabled APRS CLA must not dial KISS TCP at boot"
    );
    let dormant_summary = cla_mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "aprs0")
        .expect("aprs0 overview");
    assert!(!dormant_summary.tnc.online);

    // 2. While disabled, `explicit-destinations` must NOT shadow the wildcard fallback route.
    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://f4dorm-7/chat",
            b"Fallback while disabled",
            None,
            None,
        ))
        .await;
    let (fb_dst, fb_payload) = timeout(Duration::from_secs(5), fb_rx.recv())
        .await
        .expect("expected bundle to reach fallback while aprs0 is disabled")
        .expect("fb_rx closed");
    assert_eq!(fb_dst.to_string(), "dtn://f4dorm-7/chat");
    assert_eq!(fb_payload, b"Fallback while disabled");

    // 3. Enable `aprs0` -> dials KISS TCP and installs explicit route.
    cla_mgr.enable_cla("aprs0").await.expect("enable aprs0");
    let mut tnc1 = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://f4dorm-7/chat",
            b"Via APRS once enabled",
            None,
            None,
        ))
        .await;
    let tx1 = tnc1
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX once enabled");
    let AprsMessage::Text {
        addressee,
        text,
        msgno,
    } = parse_aprs_message(&tx1.info).expect("parse tx1")
    else {
        panic!("expected APRS Text");
    };
    assert_eq!(addressee, "F4DORM-7");
    assert_eq!(text, "Via APRS once enabled");
    if let Some(m) = msgno {
        let ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("F4DORM-7").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("ack"),
        };
        tnc1.send_ui_frame(&ack).await;
    }
    // Give the APRS driver a moment to process the RF ACK and complete transfer_outcome
    // before pausing (otherwise pausing aborts the unacknowledged bundle and re-queues it to fallback).
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 4. Pause `aprs0` -> withdraws explicit route so fallback takes over again.
    cla_mgr.pause_cla("aprs0").await.expect("pause aprs0");
    tokio::time::sleep(Duration::from_millis(100)).await;
    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://f4dorm-7/chat",
            b"Fallback while paused",
            None,
            None,
        ))
        .await;
    let (_, fb_payload2) = timeout(Duration::from_secs(5), fb_rx.recv())
        .await
        .expect("expected bundle to reach fallback while aprs0 is paused")
        .expect("fb_rx closed");
    assert_eq!(fb_payload2, b"Fallback while paused");

    // 5. Resume `aprs0` -> reconnects and restores explicit route.
    cla_mgr.resume_cla("aprs0").await.expect("resume aprs0");
    let mut tnc2 = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://f4dorm-7/chat",
            b"Back on APRS after resume",
            None,
            None,
        ))
        .await;
    let tx2 = tnc2
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX after resume");
    let AprsMessage::Text { text: text2, .. } = parse_aprs_message(&tx2.info).expect("parse tx2")
    else {
        panic!("expected APRS Text");
    };
    assert_eq!(text2, "Back on APRS after resume");

    common::shutdown_all([run_srv]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_aprs_kiss_hot_registration_and_deletion_clears_explicit_routes() {
    let kiss_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock KISS TCP listener");
    let kiss_addr = kiss_listener.local_addr().expect("kiss local_addr");

    let cfg = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: Vec::new(),
        routes: vec![RouteConfig {
            pattern: "dtn://**".to_string(),
            cla: "fallback0".to_string(),
            next_hop: Some("dtn://tcp-fallback/".to_string()),
            action: None,
        }],
        ..Default::default()
    };

    let srv = HamServer::new(cfg).await.expect("create server");
    let cla_mgr = srv.cla_manager();
    let bpa = srv.bpa();

    let (fallback_cla, mut fb_rx) = ForwardCaptureCla::new("dtn://tcp-fallback/");
    bpa.register_cla(
        "fallback0".to_string(),
        fallback_cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register fallback CLA");

    let injector = TestInjectorCla::new();
    bpa.register_cla(
        "test-injector".to_string(),
        injector.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register test injector CLA");

    let run_srv = common::RunningHamServer::spawn(srv);
    fallback_cla.connect_peer().await;

    // 1. Hot-register `aprs-hot` with `explicit-destinations = ["W1HOT-5"]`.
    let hot_cla_cfg = ClaConfig {
        name: "aprs-hot".to_string(),
        enabled: true,
        advertise: true,
        cla_type: ClaType::Other {
            cla_type: "aprs-kiss".to_string(),
            config: serde_json::json!({
                "callsign": "N0CALL-10",
                "kiss-addr": kiss_addr.to_string(),
                "kiss-port": 0,
                "explicit-destinations": ["W1HOT-5"],
                "rate-limit-bytes-per-sec": 4096,
                "burst-capacity-bytes": 4096,
                "rf-rate-limit-per-min": 120,
                "tx-retry-delays-secs": [5],
                "reconnect-initial-ms": 50,
                "reconnect-max-ms": 200,
            }),
        },
        policy: None,
        schedule: None,
        max_retries: None,
        aliases: vec!["2M".to_string()],
        modem_process: None,
        cat_control: None,
    };
    cla_mgr
        .upsert_cla(hot_cla_cfg, true, false)
        .await
        .expect("hot-register aprs-hot");

    let mut tnc = MockKissTnc::accept(&kiss_listener).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://w1hot-5/chat",
            b"Hot-registered route!",
            None,
            None,
        ))
        .await;
    let tx = tnc
        .recv_ui_frame(Duration::from_secs(5))
        .await
        .expect("expected APRS TX for hot-registered explicit destination");
    let AprsMessage::Text {
        addressee,
        text,
        msgno,
    } = parse_aprs_message(&tx.info).expect("parse hot tx")
    else {
        panic!("expected APRS Text");
    };
    assert_eq!(addressee, "W1HOT-5");
    assert_eq!(text, "Hot-registered route!");
    if let Some(m) = msgno {
        let ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("W1HOT-5").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("ack"),
        };
        tnc.send_ui_frame(&ack).await;
    }

    // 2. Delete `aprs-hot` -> explicit routes cleared, fallback route now receives traffic.
    cla_mgr
        .delete_cla("aprs-hot")
        .await
        .expect("delete aprs-hot");
    tokio::time::sleep(Duration::from_millis(100)).await;

    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://w1hot-5/chat",
            b"Fallback after delete",
            None,
            None,
        ))
        .await;
    let (fb_dst, fb_payload) = timeout(Duration::from_secs(5), fb_rx.recv())
        .await
        .expect("expected bundle to fall back after aprs-hot deletion")
        .expect("fb_rx closed");
    assert_eq!(fb_dst.to_string(), "dtn://w1hot-5/chat");
    assert_eq!(fb_payload, b"Fallback after delete");

    common::shutdown_all([run_srv]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_aprs_kiss_scheduled_dormancy_and_open_window_lifecycle() {
    use dtnpm::config::cla::ScheduleConfig;

    let kiss_sched_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind sched KISS listener");
    let kiss_sched_addr = kiss_sched_listener.local_addr().expect("sched addr");

    let kiss_manual_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind manual KISS listener");
    let kiss_manual_addr = kiss_manual_listener.local_addr().expect("manual addr");

    let cfg = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: None,
        clas: vec![
            ClaConfig {
                name: "aprs-sched".to_string(),
                enabled: true,
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "aprs-kiss".to_string(),
                    config: serde_json::json!({
                        "callsign": "N0CALL-10",
                        "kiss-addr": kiss_sched_addr.to_string(),
                        "kiss-port": 0,
                        "gateway-eid": "dtn://aprs-gw-sched/",
                        "explicit-destinations": ["W2WIN-3"],
                        "rate-limit-bytes-per-sec": 4096,
                        "burst-capacity-bytes": 4096,
                        "rf-rate-limit-per-min": 120,
                        "tx-retry-delays-secs": [5],
                        "reconnect-initial-ms": 50,
                        "reconnect-max-ms": 200,
                    }),
                },
                policy: None,
                schedule: Some(ScheduleConfig::OneShot {
                    start: None,
                    end: None,
                    max_retries: None,
                }),
                max_retries: None,
                aliases: Vec::new(),
                modem_process: None,
                cat_control: None,
            },
            ClaConfig {
                name: "aprs-manual".to_string(),
                enabled: true,
                advertise: true,
                cla_type: ClaType::Other {
                    cla_type: "aprs-kiss".to_string(),
                    config: serde_json::json!({
                        "callsign": "N0CALL-10",
                        "kiss-addr": kiss_manual_addr.to_string(),
                        "kiss-port": 0,
                        "gateway-eid": "dtn://aprs-gw-man/",
                        "explicit-destinations": ["W3MAN-1"],
                        "rate-limit-bytes-per-sec": 4096,
                        "burst-capacity-bytes": 4096,
                        "rf-rate-limit-per-min": 120,
                        "tx-retry-delays-secs": [5],
                        "reconnect-initial-ms": 50,
                        "reconnect-max-ms": 200,
                    }),
                },
                policy: None,
                schedule: None,
                max_retries: None,
                aliases: Vec::new(),
                modem_process: None,
                cat_control: None,
            },
        ],
        routes: vec![RouteConfig {
            pattern: "dtn://**".to_string(),
            cla: "fallback0".to_string(),
            next_hop: Some("dtn://tcp-fallback/".to_string()),
            action: None,
        }],
        ..Default::default()
    };

    let srv = HamServer::new(cfg).await.expect("create server");
    let cla_mgr = srv.cla_manager();
    let bpa = srv.bpa();

    let (fallback_cla, mut fb_rx) = ForwardCaptureCla::new("dtn://tcp-fallback/");
    bpa.register_cla(
        "fallback0".to_string(),
        fallback_cla.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register fallback CLA");

    let injector = TestInjectorCla::new();
    bpa.register_cla(
        "test-injector".to_string(),
        injector.clone(),
        None,
        ClaInit::default(),
    )
    .await
    .expect("register test injector CLA");

    let run_srv = common::RunningHamServer::spawn(srv);
    fallback_cla.connect_peer().await;

    // Manual CLA connects immediately; scheduled/one-shot CLA remains dormant with zero TCP dial.
    let _man_conn1 = MockKissTnc::accept(&kiss_manual_listener).await;
    assert!(
        timeout(Duration::from_millis(250), kiss_sched_listener.accept())
            .await
            .is_err(),
        "scheduled/one-shot APRS CLA must boot dormant with zero TCP dial"
    );

    // While `aprs-sched` is dormant, `W2WIN-3` falls back to `tcp-fallback`.
    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://w2win-3/chat",
            b"Dormant scheduled fallback",
            None,
            None,
        ))
        .await;
    let (_, fb_p1) = timeout(Duration::from_secs(5), fb_rx.recv())
        .await
        .expect("expected fallback while scheduled CLA is dormant")
        .expect("fb_rx closed");
    assert_eq!(fb_p1, b"Dormant scheduled fallback");

    // 1. Open a bounded window on `aprs-sched` (routed via ContactCoordinator -> AprsContactEndpoint).
    cla_mgr
        .open_window("aprs-sched", None, Duration::from_millis(700), false)
        .await
        .expect("open_window on scheduled aprs CLA");
    let mut sched_tnc = MockKissTnc::accept(&kiss_sched_listener).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://w2win-3/chat",
            b"Inside scheduled window",
            None,
            None,
        ))
        .await;
    let sched_tx = sched_tnc
        .recv_ui_frame(Duration::from_secs(3))
        .await
        .expect("expected APRS TX during scheduled open_window");
    let AprsMessage::Text { text, msgno, .. } = parse_aprs_message(&sched_tx.info).expect("parse")
    else {
        panic!("expected APRS Text");
    };
    assert_eq!(text, "Inside scheduled window");
    if let Some(m) = msgno {
        let ack = Ax25UiFrame {
            destination: Ax25Address::parse("APZDTN").expect("tocall"),
            source: Ax25Address::parse("W2WIN-3").expect("src"),
            digipeaters: vec![],
            info: encode_aprs_ack("N0CALL-10", &m).expect("ack"),
        };
        sched_tnc.send_ui_frame(&ack).await;
    }

    // Wait past window expiry -> auto re-pauses and withdraws explicit route.
    let expiry_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let summary = cla_mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == "aprs-sched")
            .expect("aprs-sched overview");
        if !summary.tnc.online {
            break;
        }
        assert!(
            tokio::time::Instant::now() < expiry_deadline,
            "aprs-sched did not auto-pause after open_window expiry"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    injector
        .dispatch(build_bundle(
            "dtn://n0call-2/chat",
            "dtn://w2win-3/chat",
            b"After scheduled window expired",
            None,
            None,
        ))
        .await;
    let (_, fb_p2) = timeout(Duration::from_secs(5), fb_rx.recv())
        .await
        .expect("expected fallback after scheduled window expired")
        .expect("fb_rx closed");
    assert_eq!(fb_p2, b"After scheduled window expired");

    // 2. Direct `AprsKissRuntimeHandle::open_window(duration)` on non-scheduled `aprs-manual`:
    //    auto re-pauses & withdraws routes on timer expiry, and cancels immediately on pause.
    cla_mgr
        .open_window("aprs-manual", None, Duration::from_millis(350), false)
        .await
        .expect("open_window on manual aprs CLA");
    let expiry_deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let summary = cla_mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == "aprs-manual")
            .expect("aprs-manual overview");
        if !summary.tnc.online {
            break;
        }
        assert!(
            tokio::time::Instant::now() < expiry_deadline2,
            "aprs-manual did not auto-pause after handle open_window expiry"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Re-open a long window on `aprs-manual` and immediately cancel via `pause_cla`.
    cla_mgr
        .open_window("aprs-manual", None, Duration::from_secs(30), false)
        .await
        .expect("re-open long window on manual aprs CLA");
    let _man_conn2 = MockKissTnc::accept(&kiss_manual_listener).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    cla_mgr
        .pause_cla("aprs-manual")
        .await
        .expect("pause cancels active window");
    let paused = cla_mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "aprs-manual")
        .expect("aprs-manual overview");
    assert!(!paused.tnc.online);

    common::shutdown_all([run_srv]).await;
}

#[cfg(feature = "mod-senml")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_aprs_kiss_weather_and_telemetry_e2e_persisted_by_mod_senml() {
    use dtnpm::SenmlStorage;
    use dtnpm::config::WebConfig;

    let kiss_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock KISS TCP listener");
    let kiss_addr = kiss_listener.local_addr().expect("kiss local_addr");
    let web_port = alloc_port();

    let aprs_cla_json = serde_json::json!({
        "callsign": "N0CALL-10",
        "kiss-addr": kiss_addr.to_string(),
        "kiss-port": 0,
        "local-callsigns": ["N0CALL"],
        "local-target-eid": "dtn://n0call-2/chat",
        "senml-target-eid": "dtn://n0call-2/senml",
        "gateway-eid": "dtn://aprs-gw/",
        "tocall": "APZDTN",
        "rate-limit-bytes-per-sec": 4096,
        "burst-capacity-bytes": 4096,
        "rf-rate-limit-per-min": 120,
        "reconnect-initial-ms": 50,
        "reconnect-max-ms": 200,
    });

    let cfg = HamConfig {
        callsign: Some("N0CALL-10".to_string()),
        node_id: "dtn://n0call-2/".to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: false,
            ..Default::default()
        },
        web: Some(WebConfig {
            address: format!("127.0.0.1:{web_port}").parse().expect("web addr"),
            static_dir: std::path::PathBuf::from("../dtnpm-web-core/ui/dist"),
            ..Default::default()
        }),
        clas: vec![ClaConfig {
            name: "aprs0".to_string(),
            enabled: true,
            advertise: true,
            cla_type: ClaType::Other {
                cla_type: "aprs-kiss".to_string(),
                config: aprs_cla_json,
            },
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: vec!["2M".to_string()],
            modem_process: None,
            cat_control: None,
        }],
        routes: Vec::new(),
        ..Default::default()
    };

    let srv = HamServer::new(cfg).await.expect("create server");
    let internal_storage = srv.internal_storage();
    let run_srv = common::RunningHamServer::spawn(srv);

    // Wait for both KISS TCP connection and WebUI / SenmlService registration.
    let mut tnc = MockKissTnc::accept(&kiss_listener).await;
    wait_for_tcp_listening(web_port).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 1. Inject APRS position weather report from WX1STA-13 (imperial -> SI SenML).
    let wx_frame = Ax25UiFrame {
        destination: Ax25Address::parse("APRS").expect("tocall"),
        source: Ax25Address::parse("WX1STA-13").expect("src"),
        digipeaters: vec![Ax25Address::parse_digipeater("WIDE1-1*").expect("digi")],
        info: b"!4903.50N/07201.75W_220/010g020t077r010p100P050h00b10132L500".to_vec(),
    };
    tnc.send_ui_frame(&wx_frame).await;

    // 2. Inject APRS telemetry definitions (`PARM.`, `UNIT.`, `EQNS.`, `BITS.`) from TEL1ST.
    for meta_info in [
        &b":TEL1ST   :PARM.BattV,TempC,SolarI,RSSI,CPU,Door,Heater,B3,B4,B5,B6,B7,B8"[..],
        &b":TEL1ST   :UNIT.V,Cel,mA,dBm,%"[..],
        &b":TEL1ST   :EQNS.0,0.05,0,0,0.5,-40,0,1,0,0,1,0,0,1,0"[..],
        &b":TEL1ST   :BITS.10111111,Mountaintop"[..],
    ] {
        let meta_frame = Ax25UiFrame {
            destination: Ax25Address::parse("APRS").expect("tocall"),
            source: Ax25Address::parse("TEL1ST").expect("src"),
            digipeaters: vec![],
            info: meta_info.to_vec(),
        };
        tnc.send_ui_frame(&meta_frame).await;
    }

    // Small pause to ensure metadata cache updates before T# arrives on the same stream.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 3. Inject APRS telemetry data (`T#...`) from TEL1ST.
    let tel_frame = Ax25UiFrame {
        destination: Ax25Address::parse("APRS").expect("tocall"),
        source: Ax25Address::parse("TEL1ST").expect("src"),
        digipeaters: vec![],
        info: b"T#042,250,130,015,080,050,10000001 Solar node".to_vec(),
    };
    tnc.send_ui_frame(&tel_frame).await;

    // 4. Poll `dtnpm-mod-senml` SQLite persistence via `InternalStorage` until all 10 weather
    //    + 13 telemetry (5 analog + 8 digital) = 23 metrics are persisted.
    let senml_storage = SenmlStorage::from_connection(internal_storage.connection(), None)
        .expect("open shared SenmlStorage");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let latest = loop {
        let entries = senml_storage
            .get_latest_metrics(None, false)
            .expect("query latest SenML metrics");
        if entries.len() >= 23 {
            break entries;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for 23 APRS SenML metrics in SQLite, got {}: {:?}",
            entries.len(),
            entries.iter().map(|e| &e.name).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let find_metric = |name: &str| {
        latest
            .iter()
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("missing persisted SenML metric '{name}'"))
    };

    let assert_num = |name: &str, expected: f64, unit: &str| {
        let m = find_metric(name);
        assert_eq!(m.unit.as_deref(), Some(unit), "unit mismatch for {name}");
        let v = m.value.expect("expected numeric value");
        assert!(
            (v - expected).abs() < 1e-6,
            "value mismatch for {name}: expected {expected}, got {v}"
        );
    };

    // Weather SI assertions
    assert_num("urn:dev:aprs:WX1STA-13:wind_dir", 220.0, "deg");
    assert_num("urn:dev:aprs:WX1STA-13:wind_speed", 10.0 * 0.44704, "m/s");
    assert_num("urn:dev:aprs:WX1STA-13:wind_gust", 20.0 * 0.44704, "m/s");
    assert_num("urn:dev:aprs:WX1STA-13:temp", 25.0, "Cel");
    assert_num("urn:dev:aprs:WX1STA-13:rain_1h", 2.54, "mm");
    assert_num("urn:dev:aprs:WX1STA-13:rain_24h", 25.4, "mm");
    assert_num("urn:dev:aprs:WX1STA-13:rain_midnight", 12.7, "mm");
    assert_num("urn:dev:aprs:WX1STA-13:humidity", 100.0, "%RH");
    assert_num("urn:dev:aprs:WX1STA-13:pressure", 101_320.0, "Pa");
    assert_num("urn:dev:aprs:WX1STA-13:luminosity", 500.0, "W/m2");

    // Telemetry calibrated analog + active-sense digital assertions
    assert_num("urn:dev:aprs:TEL1ST:BattV", 12.5, "V");
    assert_num("urn:dev:aprs:TEL1ST:TempC", 25.0, "Cel");
    assert_num("urn:dev:aprs:TEL1ST:SolarI", 15.0, "mA");
    assert_num("urn:dev:aprs:TEL1ST:RSSI", 80.0, "dBm");
    assert_num("urn:dev:aprs:TEL1ST:CPU", 50.0, "%");

    let door = find_metric("urn:dev:aprs:TEL1ST:Door");
    assert_eq!(door.value, Some(1.0));
    assert_eq!(door.str_value.as_deref(), Some("true"));

    // Bit 1: raw 0 with BITS sense 0 (active-low) -> true
    let heater = find_metric("urn:dev:aprs:TEL1ST:Heater");
    assert_eq!(heater.value, Some(1.0));
    assert_eq!(heater.str_value.as_deref(), Some("true"));

    // Bit 2: raw 0 with BITS sense 1 -> false
    let b3 = find_metric("urn:dev:aprs:TEL1ST:B3");
    assert_eq!(b3.value, Some(0.0));
    assert_eq!(b3.str_value.as_deref(), Some("false"));

    // 5. Verify live HTTP API `/api/senml/v1/metrics/latest` returns the ingested APRS metrics.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://127.0.0.1:{web_port}/api/senml/v1/metrics/latest"
        ))
        .send()
        .await
        .expect("GET /api/senml/v1/metrics/latest");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let api_metrics: Vec<serde_json::Value> = resp.json().await.expect("parse SenML API JSON");
    assert!(
        api_metrics
            .iter()
            .any(|m| m["name"] == "urn:dev:aprs:WX1STA-13:temp" && m["value"] == 25.0),
        "SenML HTTP API must expose ingested APRS weather temperature"
    );
    assert!(
        api_metrics
            .iter()
            .any(|m| m["name"] == "urn:dev:aprs:TEL1ST:BattV" && m["value"] == 12.5),
        "SenML HTTP API must expose calibrated APRS telemetry voltage"
    );

    // 6. Confirm ZERO RF ACK frames were emitted for broadcast sensor or telemetry metadata frames.
    assert!(
        tnc.recv_ui_frame(Duration::from_millis(200))
            .await
            .is_none(),
        "broadcast APRS weather/telemetry/metadata must NEVER emit RF ACKs"
    );

    common::shutdown_all([run_srv]).await;
}
