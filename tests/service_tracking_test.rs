#![cfg(all(
    feature = "node",
    feature = "web-core",
    feature = "mod-chat",
    feature = "mod-files",
    feature = "mod-senml"
))]

use std::sync::Arc;
use std::time::Duration;

mod common;

use dtnpm::config::HamConfig;
use dtnpm::server::HamServer;
use hardy_async::async_trait;
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::services::{Service, ServiceSink};
use hardy_bpa::stream::{Receiver, Segment};
use hardy_bpv7::bundle::Id;
use hardy_bpv7::eid::{Eid, Service as Bpv7Service};
use hardy_bpv7::status_report::ReasonCode;
use hardy_proto::client::RemoteBpa;
use time::OffsetDateTime;
use tokio::sync::OnceCell;

struct MockRemoteService {
    sink: OnceCell<Box<dyn ServiceSink>>,
}

#[async_trait]
impl Service for MockRemoteService {
    async fn on_register(&self, _source: &Eid, sink: Box<dyn ServiceSink>) {
        let _ = self.sink.set(sink);
    }

    async fn on_unregister(&self) {}

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: OffsetDateTime,
        _total_len: u64,
        _stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
        Ok(())
    }

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: hardy_bpa::services::StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<OffsetDateTime>,
    ) {
    }
}

#[tokio::test]
async fn test_active_services_tracking_and_grpc_lifecycle() {
    let config = HamConfig {
        callsign: Some("F4TEST".to_string()),
        node_id: "dtn://f4test/".to_string(),
        storage: dtnpm::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:54321".parse().unwrap(),
            auth: dtnpm::config::GrpcAuthConfig {
                enabled: false,
                ..Default::default()
            },
        },
        web: Some(dtnpm::config::WebConfig {
            address: "127.0.0.1:8888".parse().unwrap(),
            static_dir: std::path::PathBuf::from("../dtnpm-web-core/ui/dist"),
            ..Default::default()
        }),
        ..Default::default()
    };

    let server = HamServer::new(config.clone())
        .await
        .expect("HamServer builds");

    // Spawn the server in background
    let s_handle = common::RunningHamServer::spawn(server);

    // Give server a moment to start gRPC and register permanent Echo and module services
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Check GET /api/v1/services via HTTP client
    let client = reqwest::Client::new();
    let res = client
        .get("http://127.0.0.1:8888/api/v1/services")
        .send()
        .await
        .expect("services request should succeed");

    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let svcs: Vec<serde_json::Value> = res.json().await.expect("valid JSON response");

    // Permanent Echo, ANSRVR, Atlas, Chat, Files, and SenML services should always be active
    assert_eq!(svcs.len(), 6);
    let initial_eids: Vec<&str> = svcs.iter().filter_map(|s| s["eid"].as_str()).collect();
    assert!(initial_eids.contains(&"dtn://f4test/echo"));
    assert!(initial_eids.contains(&"dtn://f4test/ansrvr"));
    assert!(initial_eids.contains(&"dtn://f4test/atlas"));
    assert!(initial_eids.contains(&"dtn://f4test/chat"));
    assert!(initial_eids.contains(&"dtn://f4test/files"));
    assert!(initial_eids.contains(&"dtn://f4test/senml"));

    // Connect remote service via gRPC (simulating dtnprint)
    let remote_bpa = RemoteBpa::new("http://127.0.0.1:54321".to_string());
    let mock_svc = Arc::new(MockRemoteService {
        sink: OnceCell::new(),
    });

    let service_id = Bpv7Service::Dtn("incoming".into());
    let reg_eid = remote_bpa
        .register_service(service_id, mock_svc.clone())
        .await
        .expect("remote gRPC service should register");

    assert_eq!(reg_eid.to_string(), "dtn://f4test/incoming");

    // Wait a brief moment for registration event to propagate
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Verify echo, modules, and incoming are listed in /api/v1/services
    let res2 = client
        .get("http://127.0.0.1:8888/api/v1/services")
        .send()
        .await
        .expect("services request should succeed");
    let svcs2: Vec<serde_json::Value> = res2.json().await.expect("valid JSON response");
    assert_eq!(svcs2.len(), 7);

    let eids: Vec<&str> = svcs2.iter().filter_map(|s| s["eid"].as_str()).collect();
    assert!(eids.contains(&"dtn://f4test/echo"));
    assert!(eids.contains(&"dtn://f4test/ansrvr"));
    assert!(eids.contains(&"dtn://f4test/atlas"));
    assert!(eids.contains(&"dtn://f4test/chat"));
    assert!(eids.contains(&"dtn://f4test/files"));
    assert!(eids.contains(&"dtn://f4test/senml"));
    assert!(eids.contains(&"dtn://f4test/incoming"));

    let incoming_svc = svcs2
        .iter()
        .find(|s| s["eid"] == "dtn://f4test/incoming")
        .unwrap();
    assert_eq!(incoming_svc["type"], "gRPC Client");

    // Now unregister remote service (simulating dtnprint stopping)
    if let Some(sink) = mock_svc.sink.get() {
        sink.unregister().await;
    }

    // Wait a brief moment for unregistration to propagate
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Verify incoming service is gone and only echo + ansrvr + atlas + chat + files + senml remain
    let res3 = client
        .get("http://127.0.0.1:8888/api/v1/services")
        .send()
        .await
        .expect("services request should succeed");
    let svcs3: Vec<serde_json::Value> = res3.json().await.expect("valid JSON response");
    assert_eq!(svcs3.len(), 6);
    let final_eids: Vec<&str> = svcs3.iter().filter_map(|s| s["eid"].as_str()).collect();
    assert!(final_eids.contains(&"dtn://f4test/echo"));
    assert!(final_eids.contains(&"dtn://f4test/ansrvr"));
    assert!(final_eids.contains(&"dtn://f4test/atlas"));
    assert!(final_eids.contains(&"dtn://f4test/chat"));
    assert!(final_eids.contains(&"dtn://f4test/files"));
    assert!(final_eids.contains(&"dtn://f4test/senml"));

    s_handle.shutdown().await;
}

#[tokio::test]
async fn test_log_buffer_endpoint_and_sse_events() {
    let config = HamConfig {
        callsign: Some("F4LOGS".to_string()),
        node_id: "dtn://f4logs/".to_string(),
        storage: dtnpm::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:54322".parse().unwrap(),
            auth: dtnpm::config::GrpcAuthConfig {
                enabled: false,
                ..Default::default()
            },
        },
        web: Some(dtnpm::config::WebConfig {
            address: "127.0.0.1:8889".parse().unwrap(),
            static_dir: std::path::PathBuf::from("../dtnpm-web-core/ui/dist"),
            ..Default::default()
        }),
        ..Default::default()
    };

    let server = HamServer::new(config).await.expect("HamServer builds");
    let service_tracker = server.service_tracker();
    let s_handle = common::RunningHamServer::spawn(server);

    tokio::time::sleep(Duration::from_millis(300)).await;

    // Log something to global buffer
    let log_buf = dtnpm::LogBuffer::global();
    log_buf.push(
        "INFO".to_string(),
        "test::service".to_string(),
        "Integration test log message".to_string(),
    );

    let client = reqwest::Client::new();
    let res = client
        .get("http://127.0.0.1:8889/api/v1/logs")
        .send()
        .await
        .expect("logs request should succeed");

    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = res.json().await.expect("valid JSON");
    assert!(body["capacity"].as_u64().unwrap() >= 500);
    let logs = body["logs"].as_array().expect("logs array");
    assert!(!logs.is_empty());
    assert!(
        logs.iter()
            .any(|l| l["message"] == "Integration test log message")
    );

    // Verify broadcast helpers on service_tracker
    service_tracker.broadcast_cla_state("tcpcl-gw", "tcpclv4", "connected", Some("peer".into()));
    service_tracker.broadcast_contact_window("sat-window", "open", "ltp-vhf");
    service_tracker.broadcast_file_received(serde_json::json!({
        "id": "file-bundle-123",
        "size": 1024
    }));

    s_handle.shutdown().await;
}

#[tokio::test]
async fn test_dtnsend_cla_outbound_chat_mirrors_into_chat_ui() {
    use dtnpm_core::security::{Direction, KeyEntry, sign_bundle_with_key};
    use hardy_bpa::bpa::BpaRegistration;
    use hardy_bpa::cla::{Acceptance, Cla, ClaAddress, ClaInit, ForwardBundleResult, Sink};
    use hardy_bpv7::builder::Builder;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use hardy_bpv7::eid::NodeId;
    use std::num::NonZeroU64;

    #[derive(Default)]
    struct DtnsendMockCla {
        sink: OnceCell<Arc<dyn Sink>>,
    }

    #[hardy_async::async_trait]
    impl Cla for DtnsendMockCla {
        async fn on_register(
            &self,
            sink: Box<dyn Sink>,
            _node_ids: &[NodeId],
            _max_bundle_size: Option<NonZeroU64>,
        ) {
            let _ = self.sink.set(sink.into());
        }

        async fn on_unregister(&self) {}

        async fn forward(
            &self,
            _queue: Option<u32>,
            _cla_addr: &ClaAddress,
            _bundle_id: &hardy_bpv7::bundle::Id,
            _total_len: u64,
            _stream: &mut dyn hardy_bpa::stream::Receiver<hardy_bpa::cla::Segment>,
        ) -> hardy_bpa::cla::Result<ForwardBundleResult> {
            Ok(ForwardBundleResult::Sent)
        }
    }

    let config = HamConfig {
        callsign: Some("F4MIRROR".to_string()),
        node_id: "dtn://f4mirror/".to_string(),
        storage: dtnpm::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm::config::GrpcConfig {
            enabled: true,
            address: "127.0.0.1:54323".parse().unwrap(),
            auth: dtnpm::config::GrpcAuthConfig {
                enabled: false,
                ..Default::default()
            },
        },
        web: Some(dtnpm::config::WebConfig {
            address: "127.0.0.1:8890".parse().unwrap(),
            static_dir: std::path::PathBuf::from("../dtnpm-web-core/ui/dist"),
            ..Default::default()
        }),
        ..Default::default()
    };

    let server = HamServer::new(config).await.expect("HamServer builds");
    let s_handle = common::RunningHamServer::spawn(server);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let remote_bpa = RemoteBpa::new("http://127.0.0.1:54323".to_string());
    let cla = Arc::new(DtnsendMockCla::default());
    remote_bpa
        .register_cla(
            "dtnsend-mirror-test".into(),
            cla.clone(),
            None,
            ClaInit::default(),
        )
        .await
        .expect("CLA registration succeeds");

    let sink = cla.sink.get().expect("CLA sink available");

    // 1. Unsigned dtnsend -s dtn://f4mirror/chat
    let (b1, raw1) = Builder::new(
        "dtn://f4mirror/chat".parse().unwrap(),
        "dtn://statb/chat".parse().unwrap(),
    )
    .with_payload("hello from dtnsend cli".as_bytes().into())
    .with_lifetime(Duration::from_secs(3600))
    .build(CreationTimestamp::now())
    .unwrap();
    let mut bytes1 = hardy_bpa::Bytes::from(raw1);
    let verdict1 = sink.dispatch(None, None, &mut bytes1).await.unwrap();
    assert!(matches!(verdict1, Acceptance::Accepted));

    // 2. BIB-signed dtnsend -s dtn://f4mirror/chat
    let key = KeyEntry {
        id: "k-out".to_string(),
        direction: Direction::Outbound,
        pattern: "dtn://statb/*".to_string(),
        secret: vec![0xAB; 32],
        label: None,
        created_at: "2026-12-06T00:00:00Z".to_string(),
    };
    let (b2_raw_bundle, b2_raw) = Builder::new(
        "dtn://f4mirror/chat".parse().unwrap(),
        "dtn://statb/chat".parse().unwrap(),
    )
    .with_payload("signed from dtnsend cli".as_bytes().into())
    .with_lifetime(Duration::from_secs(3600))
    .build(CreationTimestamp::now())
    .unwrap();
    let signed_raw = sign_bundle_with_key(&b2_raw_bundle, &b2_raw, &key, None).unwrap();
    let mut bytes2 = hardy_bpa::Bytes::from(signed_raw);
    let verdict2 = sink.dispatch(None, None, &mut bytes2).await.unwrap();
    assert!(matches!(verdict2, Acceptance::Accepted));

    // 3. Foreign /chat source -> must NOT appear in Chat UI
    let (_b3, raw3) = Builder::new(
        "dtn://other/chat".parse().unwrap(),
        "dtn://statb/chat".parse().unwrap(),
    )
    .with_payload("relayed foreign chat".as_bytes().into())
    .with_lifetime(Duration::from_secs(3600))
    .build(CreationTimestamp::now())
    .unwrap();
    let mut bytes3 = hardy_bpa::Bytes::from(raw3);
    let _ = sink.dispatch(None, None, &mut bytes3).await.unwrap();

    tokio::time::sleep(Duration::from_millis(150)).await;

    let client = reqwest::Client::new();
    let res = client
        .get("http://127.0.0.1:8890/api/chat/v1/messages?peer=dtn://statb/chat")
        .send()
        .await
        .expect("chat messages query");
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let msgs: Vec<serde_json::Value> = res.json().await.expect("valid JSON");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["id"], b1.primary.id.to_key());
    assert_eq!(msgs[0]["auth_status"], "unsigned");
    assert_eq!(msgs[1]["id"], b2_raw_bundle.primary.id.to_key());
    assert_eq!(msgs[1]["auth_status"], "valid");

    sink.unregister().await;
    drop(cla);
    s_handle.shutdown().await;
}
