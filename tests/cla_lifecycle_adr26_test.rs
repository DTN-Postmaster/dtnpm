//! Integration tests for ADR 0026 CLA lifecycle invariants and lossless config persistence.

mod common;

use dtnpm::server::HamServer;
use dtnpm_core::cla_supervisor::ClaOperationalState;
use dtnpm_core::config::HamConfig;

#[tokio::test]
async fn test_dormant_disabled_boot_scheduled_startup_and_lossless_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let initial_toml = r#"# Station config with user comments
callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[[clas]]
# Disabled at boot — must be pre-instantiated dormant
name = "tcpcl-disabled"
type = "tcpclv4"
enabled = false
address = "127.0.0.1:0"
require_tls = false

[[clas]]
# Scheduled TCPCLv4 — must remain dormant at boot outside active window
name = "tcpcl-scheduled"
type = "tcpclv4"
enabled = true
address = "127.0.0.1:0"
require_tls = false
peers = ["127.0.0.1:65432"]

[clas.schedule]
type = "recurring"
cron = "0 0 1 1 *"
duration = "1m"
"#;
    std::fs::write(&cfg_path, initial_toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    mgr.configure_runtime(Some(cfg_path.clone()), Some("STATA".to_string()), None)
        .await;

    // 1. Disabled CLA was pre-instantiated dormant at boot.
    let overview = mgr.list_clas_overview().await;
    let disabled_item = overview
        .clas
        .iter()
        .find(|c| c.name == "tcpcl-disabled")
        .expect("tcpcl-disabled should be registered at boot");
    assert_eq!(disabled_item.state, ClaOperationalState::Disabled);
    assert!(!disabled_item.enabled);

    // 2. Scheduled CLA is IdleScheduled at boot.
    let sched_item = overview
        .clas
        .iter()
        .find(|c| c.name == "tcpcl-scheduled")
        .expect("tcpcl-scheduled should be registered at boot");
    assert_eq!(sched_item.state, ClaOperationalState::IdleScheduled);

    // 3. Runtime-only pause & resume must NOT modify config.toml.
    mgr.pause_cla("tcpcl-scheduled").await.unwrap();
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);
    let next = mgr.resume_cla("tcpcl-scheduled").await.unwrap();
    assert_eq!(next, ClaOperationalState::IdleScheduled);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);

    // 4. Persisted enable & disable preserve user comments via toml_edit.
    let enabled_state = mgr.enable_cla("tcpcl-disabled").await.unwrap();
    assert_eq!(enabled_state, ClaOperationalState::IdleManual);
    let after_enable = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(after_enable.contains("# Station config with user comments"));
    assert!(after_enable.contains("# Disabled at boot"));
    assert!(after_enable.contains("# Scheduled TCPCLv4"));

    mgr.disable_cla("tcpcl-disabled").await.unwrap();
    let reloaded = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(
        !reloaded
            .clas
            .iter()
            .find(|c| c.name == "tcpcl-disabled")
            .unwrap()
            .enabled
    );
}

#[tokio::test]
async fn test_issue4_tcpcl_disable_enable_no_shutdown_error_and_no_dial_flood() {
    use dtnpm_core::backoff::BackoffConfig;
    use dtnpm_core::coordinator::endpoint::{ContactExecutionEndpoint, TcpclContactEndpoint};
    use dtnpm_core::coordinator::{ContactCoordinator, ContactSchedule, ContactTarget};
    use hardy_bpv7::eid::NodeId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::net::TcpListener;

    struct CountingEndpoint {
        inner: TcpclContactEndpoint,
        attempts: Arc<AtomicUsize>,
    }

    #[hardy_bpa::async_trait]
    impl ContactExecutionEndpoint for CountingEndpoint {
        async fn start_contact(
            &self,
            callsign: &str,
            node_id: Option<&NodeId>,
        ) -> Result<(), String> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            self.inner.start_contact(callsign, node_id).await
        }

        async fn end_contact(&self, callsign: &str) -> Result<(), String> {
            self.inner.end_contact(callsign).await
        }

        async fn is_active(&self) -> bool {
            self.inner.is_active().await
        }
    }

    // Bind and drop an ephemeral listener to get a guaranteed-unreachable local port.
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_addr = probe.local_addr().unwrap();
    drop(probe);

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let initial_toml = format!(
        r#"callsign = "KE9BPC"
node-id = "dtn://ke9bpc/"

[storage]
in-memory = true

[[clas]]
name = "tcpcl-rf"
type = "tcpclv4"
enabled = true
address = "127.0.0.1:0"
require_tls = false
peers = ["{unreachable_addr}"]
"#
    );
    std::fs::write(&cfg_path, &initial_toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    mgr.configure_runtime(Some(cfg_path.clone()), Some("KE9BPC".to_string()), None)
        .await;

    // Start the server via RunningHamServer so shutdown is deterministic.
    let running = common::RunningHamServer::spawn(server);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if mgr
            .list_clas_overview()
            .await
            .clas
            .iter()
            .any(|c| c.name == "tcpcl-rf")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tcpcl-rf registration"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 1. KE9BPC scenario: disable -> enable -> manual connect / open_window.
    mgr.disable_cla("tcpcl-rf").await.unwrap();
    let reloaded_disabled = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(!reloaded_disabled.clas[0].enabled);

    let enabled_state = mgr.enable_cla("tcpcl-rf").await.unwrap();
    assert_ne!(enabled_state, ClaOperationalState::Disabled);
    let reloaded_enabled = HamConfig::load(Some(&cfg_path)).unwrap();
    assert!(reloaded_enabled.clas[0].enabled);

    // Connect attempt must NOT fail with "The local entity is shutting down".
    let connect_res = mgr.connect_peer(&unreachable_addr.to_string()).await;
    if let Err(err) = connect_res {
        let msg = err.to_string();
        assert!(
            !msg.contains("shutting down"),
            "TCPCLv4 must not report entity shutting down after disable->enable: {msg}"
        );
    }
    mgr.open_window("tcpcl-rf", None, Duration::from_millis(50), false)
        .await
        .unwrap();

    // 2. VA3NB scenario: scheduled window against unreachable peer uses backoff (no dial flood).
    let now = time::OffsetDateTime::now_utc();
    let attempts = Arc::new(AtomicUsize::new(0));
    let endpoint = Arc::new(CountingEndpoint {
        inner: TcpclContactEndpoint::new(mgr.clone(), unreachable_addr),
        attempts: attempts.clone(),
    });
    let target = ContactTarget {
        callsign: unreachable_addr.to_string(),
        node_id: None,
        schedule: ContactSchedule::OneShot {
            start: Some(now - time::Duration::seconds(1)),
            end: Some(now + time::Duration::milliseconds(220)),
        },
        grace_period: Duration::ZERO,
        backoff: BackoffConfig::with_bounds(
            Duration::from_millis(80),
            Duration::from_millis(200),
            None,
        ),
    };
    let coord = ContactCoordinator::new(endpoint, vec![target]);
    let coord_cancel = hardy_async::CancellationToken::new();
    let coord_handle = coord.spawn(coord_cancel.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;
    coord_cancel.cancel();
    coord_handle
        .await
        .expect("contact coordinator task must exit cleanly without panicking");

    let dial_count = attempts.load(Ordering::SeqCst);
    assert!(
        (1..=4).contains(&dial_count),
        "expected backed-off dial attempts in 1..=4 during 220ms window, got {dial_count}"
    );

    running.shutdown().await;
}

async fn wait_for_server_started(server_tracker: &dtnpm::ServiceTracker) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if server_tracker
            .list_services()
            .iter()
            .any(|svc| svc.eid.ends_with("/echo"))
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for HamServer built-in echo service registration"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn wait_for_cla_online(
    mgr: &dtnpm::cla_manager::ClaManager,
    cla_name: &str,
    expected_online: bool,
) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(item) = mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == cla_name)
            && item.tnc.online == expected_online
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for CLA '{cla_name}' online={expected_online}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn reserve_free_loopback_addr() -> std::net::SocketAddr {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    addr
}

#[tokio::test]
async fn test_disabled_tcpclv4_binds_zero_sockets_at_startup_and_binds_on_enable() {
    use std::io::ErrorKind;

    let listen_addr = reserve_free_loopback_addr().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let toml = format!(
        r#"callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "tcpcl-dormant"
type = "tcpclv4"
enabled = false
address = "{listen_addr}"
require_tls = false
"#
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;

    // 1. Dormant disabled TCPCLv4 must bind zero listening sockets at startup.
    let err = tokio::net::TcpStream::connect(listen_addr)
        .await
        .expect_err("disabled TCPCLv4 must not bind any listening socket at startup");
    assert_eq!(
        err.kind(),
        ErrorKind::ConnectionRefused,
        "expected ConnectionRefused on dormant TCPCLv4 port, got: {err:?}"
    );
    let item = mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "tcpcl-dormant")
        .expect("tcpcl-dormant must remain registered in ClaManager");
    assert_eq!(item.state, ClaOperationalState::Disabled);
    assert!(!item.tnc.online);

    // 2. Enabling the CLA binds the configured listener in-place and accepts connections.
    let next = mgr.enable_cla("tcpcl-dormant").await.unwrap();
    assert_eq!(next, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "tcpcl-dormant", true).await;

    let stream = tokio::net::TcpStream::connect(listen_addr)
        .await
        .expect("enabled TCPCLv4 must accept connections on configured port");
    drop(stream);

    // 3. Disabling again closes the listening socket.
    mgr.disable_cla("tcpcl-dormant").await.unwrap();
    wait_for_cla_online(&mgr, "tcpcl-dormant", false).await;
    let err_after_disable = tokio::net::TcpStream::connect(listen_addr)
        .await
        .expect_err("disabled TCPCLv4 must close its listening socket");
    assert_eq!(err_after_disable.kind(), ErrorKind::ConnectionRefused);

    running.shutdown().await;
}

#[tokio::test]
async fn test_tcpclv4_pause_disable_tears_down_active_session_and_listener_and_restores() {
    use hardy_bpa::bpa::{Bpa, BpaRegistration};
    use hardy_bpa::node_ids::NodeIds;
    use std::io::ErrorKind;
    use std::sync::Arc;
    use std::time::Duration;

    // Spin up a lightweight peer BPA listening on an ephemeral loopback port so we verify
    // BOTH inbound (peer -> STATA) and outbound (STATA -> peer) TCPCLv4 sessions.
    let peer_node_id: hardy_bpv7::eid::NodeId = "dtn://statb/".parse().unwrap();
    let peer_node_ids = NodeIds::try_from(&[peer_node_id][..]).unwrap();
    let peer_bpa = Bpa::builder()
        .node_ids(peer_node_ids)
        .build()
        .await
        .unwrap();
    peer_bpa.start(false).await;
    let peer_cla = Arc::new(
        hardy_tcpclv4::Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap(),
    );
    let peer_listen_addr = peer_cla.listen_addresses()[0];
    peer_bpa
        .register_cla(
            "peer-tcpcl".to_string(),
            peer_cla.clone(),
            None,
            peer_cla.cla_init(),
        )
        .await
        .unwrap();

    let listen_addr = reserve_free_loopback_addr().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let toml = format!(
        r#"callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "tcpcl-live"
type = "tcpclv4"
enabled = true
address = "{listen_addr}"
require_tls = false
peers = ["{peer_listen_addr}"]
"#
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;
    wait_for_cla_online(&mgr, "tcpcl-live", true).await;

    // 1. Establish active inbound + outbound TCPCLv4 sessions.
    peer_cla
        .connect(&listen_addr)
        .await
        .expect("peer should connect to active TCPCLv4 listener");
    assert!(peer_cla.is_connected(&listen_addr));
    let dial_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !mgr.is_peer_connected(&peer_listen_addr).await {
        assert!(
            tokio::time::Instant::now() < dial_deadline,
            "timed out waiting for STATA outbound TCPCLv4 session to peer"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 2. Pause must tear down active inbound & outbound sessions AND close the listening socket.
    mgr.pause_cla("tcpcl-live").await.unwrap();
    wait_for_cla_online(&mgr, "tcpcl-live", false).await;
    tokio::time::timeout(
        Duration::from_secs(3),
        peer_cla.sessions_closed(listen_addr),
    )
    .await
    .expect("pausing TCPCLv4 must close active peer sessions promptly");
    assert!(!peer_cla.is_connected(&listen_addr));
    assert!(!mgr.is_peer_connected(&peer_listen_addr).await);

    let err = tokio::net::TcpStream::connect(listen_addr)
        .await
        .expect_err("paused TCPCLv4 must refuse new TCP connections");
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);

    // 3. Resume must re-bind the listener, allow inbound sessions, and re-dial continuous peers.
    let resumed = mgr.resume_cla("tcpcl-live").await.unwrap();
    assert_eq!(resumed, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "tcpcl-live", true).await;
    peer_cla
        .connect(&listen_addr)
        .await
        .expect("peer should reconnect after TCPCLv4 resume");
    assert!(peer_cla.is_connected(&listen_addr));
    let redial_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !mgr.is_peer_connected(&peer_listen_addr).await {
        assert!(
            tokio::time::Instant::now() < redial_deadline,
            "timed out waiting for STATA outbound TCPCLv4 reconnect after resume"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // 4. Disable must also tear down active sessions AND close the listening socket.
    mgr.disable_cla("tcpcl-live").await.unwrap();
    wait_for_cla_online(&mgr, "tcpcl-live", false).await;
    tokio::time::timeout(
        Duration::from_secs(3),
        peer_cla.sessions_closed(listen_addr),
    )
    .await
    .expect("disabling TCPCLv4 must close active peer sessions promptly");
    assert!(!peer_cla.is_connected(&listen_addr));
    assert!(!mgr.is_peer_connected(&peer_listen_addr).await);

    let err = tokio::net::TcpStream::connect(listen_addr)
        .await
        .expect_err("disabled TCPCLv4 must refuse new TCP connections");
    assert_eq!(err.kind(), ErrorKind::ConnectionRefused);

    // 5. Re-enable must restore the listener and outbound peering cleanly in-place.
    let reenabled = mgr.enable_cla("tcpcl-live").await.unwrap();
    assert_eq!(reenabled, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "tcpcl-live", true).await;
    peer_cla
        .connect(&listen_addr)
        .await
        .expect("peer should reconnect after TCPCLv4 re-enable");
    assert!(peer_cla.is_connected(&listen_addr));
    let reenable_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !mgr.is_peer_connected(&peer_listen_addr).await {
        assert!(
            tokio::time::Instant::now() < reenable_deadline,
            "timed out waiting for STATA outbound TCPCLv4 reconnect after enable"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    peer_bpa.shutdown().await;
    running.shutdown().await;
}

#[cfg(feature = "cla-file")]
fn build_test_bpv7_bundle(src: &str, dst: &str, payload: &[u8]) -> Vec<u8> {
    use hardy_bpv7::builder::Builder;
    use hardy_bpv7::creation_timestamp::CreationTimestamp;
    use hardy_bpv7::eid::Eid;

    let src_eid: Eid = src.parse().unwrap();
    let dst_eid: Eid = dst.parse().unwrap();
    let (_bundle, raw) = Builder::new(src_eid, dst_eid)
        .with_payload(payload.to_vec().into())
        .build(CreationTimestamp::now())
        .unwrap();
    raw.to_vec()
}

#[cfg(feature = "cla-file")]
fn list_regular_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

#[cfg(feature = "cla-file")]
async fn wait_for_file_count(
    dir: &std::path::Path,
    expected: usize,
    timeout: std::time::Duration,
) -> Vec<std::path::PathBuf> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let files = list_regular_files(dir);
        if files.len() >= expected {
            return files;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {expected} file(s) in {} (found {})",
            dir.display(),
            files.len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(feature = "cla-file")]
#[tokio::test]
async fn test_disabled_file_cla_does_not_watch_at_startup_and_processes_on_enable() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let outbox = dir.path().join("dormant_outbox");
    let inbox = dir.path().join("dormant_inbox");
    std::fs::create_dir_all(&outbox).unwrap();
    std::fs::create_dir_all(&inbox).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&inbox, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Pre-populate a valid bundle before HamServer boots with enabled = false.
    let pre_path = outbox.join("01_pre_boot.bpv7");
    std::fs::write(
        &pre_path,
        build_test_bpv7_bundle("dtn://f4src/app1", "dtn://f4peer/chat", b"pre-boot"),
    )
    .unwrap();

    let cfg_path = dir.path().join("config.toml");
    let toml = format!(
        r#"callsign = "F4FILE"
node-id = "dtn://f4file/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "file-dormant"
type = "file-cla"
enabled = false
outbox = "{}"

[clas.peers]
"dtn://f4peer/" = "{}"
"#,
        outbox.display(),
        inbox.display(),
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;

    // Drop a second bundle while the CLA is still disabled.
    let while_disabled = outbox.join("02_while_disabled.bpv7");
    std::fs::write(
        &while_disabled,
        build_test_bpv7_bundle("dtn://f4src/app2", "dtn://f4peer/chat", b"while-disabled"),
    )
    .unwrap();

    // Wait past hardy-file-cla's 1-second notify debounce window.
    tokio::time::sleep(Duration::from_millis(1400)).await;

    assert!(
        pre_path.exists(),
        "pre-existing outbox file must remain untouched while file-cla is disabled"
    );
    assert!(
        while_disabled.exists(),
        "newly dropped outbox file must remain untouched while file-cla is disabled"
    );
    assert!(
        !outbox.join("refused").exists(),
        "disabled file-cla must not quarantine waiting bundles into refused/"
    );
    assert!(
        list_regular_files(&inbox).is_empty(),
        "peer inbox must remain empty while file-cla is disabled"
    );
    let item = mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "file-dormant")
        .expect("file-dormant must be registered in ClaManager");
    assert_eq!(item.state, ClaOperationalState::Disabled);
    assert!(!item.tnc.online);

    // Enabling the CLA starts the watcher cleanly and sweeps both waiting bundles.
    let next = mgr.enable_cla("file-dormant").await.unwrap();
    assert_eq!(next, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "file-dormant", true).await;

    let delivered = wait_for_file_count(&inbox, 2, Duration::from_secs(8)).await;
    assert_eq!(delivered.len(), 2);
    assert!(
        !outbox.join("refused").exists(),
        "valid bundles must not be quarantined after enable"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while (pre_path.exists() || while_disabled.exists()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pre_path.exists() && !while_disabled.exists());

    running.shutdown().await;
}

#[cfg(feature = "cla-file")]
#[tokio::test]
async fn test_file_cla_pause_disable_suspends_watcher_and_resume_enable_processes_queued_files() {
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let outbox = dir.path().join("live_outbox");
    let inbox = dir.path().join("live_inbox");
    let cfg_path = dir.path().join("config.toml");
    let toml = format!(
        r#"callsign = "F4LIVE"
node-id = "dtn://f4live/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "file-live"
type = "file-cla"
enabled = true
outbox = "{}"

[clas.peers]
"dtn://f4peer/" = "{}"
"#,
        outbox.display(),
        inbox.display(),
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;
    wait_for_cla_online(&mgr, "file-live", true).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 1. Active file-cla ingests and forwards the initial bundle.
    let f1 = outbox.join("01_active.bpv7");
    std::fs::write(
        &f1,
        build_test_bpv7_bundle("dtn://f4src/app1", "dtn://f4peer/chat", b"active-1"),
    )
    .unwrap();
    wait_for_file_count(&inbox, 1, Duration::from_secs(8)).await;

    // 2. Pause suspends the filesystem watcher without consuming or quarantining new files.
    mgr.pause_cla("file-live").await.unwrap();
    wait_for_cla_online(&mgr, "file-live", false).await;

    let f2 = outbox.join("02_paused.bpv7");
    std::fs::write(
        &f2,
        build_test_bpv7_bundle("dtn://f4src/app2", "dtn://f4peer/chat", b"paused-2"),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(
        f2.exists(),
        "outbox file must not be consumed while file-cla is paused"
    );
    assert!(
        !outbox.join("refused").exists(),
        "paused file-cla must not quarantine files into refused/"
    );
    assert_eq!(list_regular_files(&inbox).len(), 1);

    // 3. Resume restarts the watcher and sweeps the waiting bundle.
    let resumed = mgr.resume_cla("file-live").await.unwrap();
    assert_eq!(resumed, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "file-live", true).await;
    wait_for_file_count(&inbox, 2, Duration::from_secs(8)).await;

    // 4. Disable suspends the filesystem watcher without consuming or quarantining new files.
    mgr.disable_cla("file-live").await.unwrap();
    wait_for_cla_online(&mgr, "file-live", false).await;

    let f3 = outbox.join("03_disabled.bpv7");
    std::fs::write(
        &f3,
        build_test_bpv7_bundle("dtn://f4src/app3", "dtn://f4peer/chat", b"disabled-3"),
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1400)).await;
    assert!(
        f3.exists(),
        "outbox file must not be consumed while file-cla is disabled"
    );
    assert!(
        !outbox.join("refused").exists(),
        "disabled file-cla must not quarantine files into refused/"
    );
    assert_eq!(list_regular_files(&inbox).len(), 2);

    // 4b. ADR 0023 fail-closed permission re-check on enable: if outbox permissions
    //     become permissive while disabled, enable must refuse to start the watcher
    //     until permissions are restored to 0700.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o755)).unwrap();
        let perm_err = mgr
            .enable_cla("file-live")
            .await
            .expect_err("enabling file-cla with permissive 0755 outbox must fail closed");
        assert!(
            perm_err.contains("permissive mode"),
            "expected permissive mode error, got: {perm_err}"
        );
        assert!(
            f3.exists(),
            "failed enable must not start watcher or consume waiting outbox file"
        );
        std::fs::set_permissions(&outbox, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // 5. Re-enable restarts the watcher and sweeps the waiting bundle.
    let reenabled = mgr.enable_cla("file-live").await.unwrap();
    assert_eq!(reenabled, ClaOperationalState::IdleManual);
    wait_for_cla_online(&mgr, "file-live", true).await;
    wait_for_file_count(&inbox, 3, Duration::from_secs(8)).await;
    assert!(!outbox.join("refused").exists());

    running.shutdown().await;
}

#[cfg(feature = "cla-hqfbp")]
#[tokio::test]
async fn test_scheduled_hqfbp_starts_dormant_obeys_pause_disable_enable_and_opportunistic_window() {
    use std::time::Duration;

    // Hold the UDP bind port to prove scheduled HQFBP starts strictly dormant outside a window.
    let occupied = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = occupied.local_addr().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let initial_toml = format!(
        r#"# Scheduled HQFBP station config
callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
# Scheduled HQFBP — must remain dormant outside its cron window
name = "hqfbp-sched"
type = "hqfbp"
enabled = true
grace-period = "0s"

[clas.transport]
type = "udp"
bind-addr = "{bind_addr}"

[[clas.peers]]
callsign = "STATB"
node-id = "dtn://statb/"

[clas.schedule]
type = "recurring"
cron = "0 0 1 1 *"
duration = "1m"
"#
    );
    std::fs::write(&cfg_path, &initial_toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;

    // 1. Starts dormant outside the cron window with ContactCoordinator wired.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let item = loop {
        let overview = mgr.list_clas_overview().await;
        if let Some(found) = overview.clas.into_iter().find(|c| c.name == "hqfbp-sched")
            && found.window.next_window_utc.is_some()
        {
            break found;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for scheduled HQFBP coordinator status"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(item.state, ClaOperationalState::IdleScheduled);
    assert!(
        !item.tnc.online,
        "scheduled HQFBP must be offline outside window"
    );
    assert_eq!(item.window.mode, "scheduled");
    assert!(!item.window.suspended);

    // 2. Runtime-only pause & resume must NOT modify config.toml and must keep CLA dormant.
    mgr.pause_cla("hqfbp-sched").await.unwrap();
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);
    let paused_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let item = mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == "hqfbp-sched")
            .unwrap();
        if item.window.suspended {
            assert_eq!(item.state, ClaOperationalState::PausedByUser);
            assert!(!item.tnc.online);
            break;
        }
        assert!(
            tokio::time::Instant::now() < paused_deadline,
            "timed out waiting for HQFBP coordinator suspension on pause"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let resumed = mgr.resume_cla("hqfbp-sched").await.unwrap();
    assert_eq!(resumed, ClaOperationalState::IdleScheduled);
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), initial_toml);
    let resumed_item = mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "hqfbp-sched")
        .unwrap();
    assert!(
        !resumed_item.tnc.online,
        "resuming scheduled HQFBP outside window must remain dormant"
    );

    // 3. Persisted disable & enable preserve user comments and remain dormant outside window.
    mgr.disable_cla("hqfbp-sched").await.unwrap();
    let after_disable = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(after_disable.contains("# Scheduled HQFBP station config"));
    assert!(!HamConfig::load(Some(&cfg_path)).unwrap().clas[0].enabled);

    let enabled_state = mgr.enable_cla("hqfbp-sched").await.unwrap();
    assert_eq!(enabled_state, ClaOperationalState::IdleScheduled);
    assert!(HamConfig::load(Some(&cfg_path)).unwrap().clas[0].enabled);
    let enabled_item = mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "hqfbp-sched")
        .unwrap();
    assert!(
        !enabled_item.tnc.online,
        "enabling scheduled HQFBP outside window must remain dormant"
    );

    // Wait until coordinator exits suspended state after enable.
    let unsuspended_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let item = mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == "hqfbp-sched")
            .unwrap();
        if !item.window.suspended {
            break;
        }
        assert!(
            tokio::time::Instant::now() < unsuspended_deadline,
            "timed out waiting for HQFBP coordinator to resume after enable"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 4. Release occupied port and trigger an opportunistic window via ContactCoordinator.
    drop(occupied);
    mgr.open_window("hqfbp-sched", None, Duration::from_millis(300), false)
        .await
        .unwrap();
    wait_for_cla_online(&mgr, "hqfbp-sched", true).await;

    // 5. Window expiry unconditionally closes transport and releases the UDP port.
    wait_for_cla_online(&mgr, "hqfbp-sched", false).await;
    let rebound = tokio::net::UdpSocket::bind(bind_addr).await;
    assert!(
        rebound.is_ok(),
        "scheduled HQFBP must release UDP socket after contact window expiry"
    );
    drop(rebound);

    running.shutdown().await;
}

#[cfg(feature = "cla-hqfbp")]
#[tokio::test]
async fn test_scheduled_hqfbp_oneshot_mid_window_catchup_and_disabled_suppression() {
    let occupied_disabled = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let disabled_bind_addr = occupied_disabled.local_addr().unwrap();

    let now = time::OffsetDateTime::now_utc();
    let start_str = (now - time::Duration::seconds(2))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let end_str = (now + time::Duration::milliseconds(450))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let toml = format!(
        r#"callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "hqfbp-catchup"
type = "hqfbp"
enabled = true
grace-period = "0s"

[clas.transport]
type = "udp"
bind-addr = "127.0.0.1:0"

[clas.schedule]
type = "one-shot"
start = "{start_str}"
end = "{end_str}"

[[clas]]
name = "hqfbp-disabled-midwindow"
type = "hqfbp"
enabled = false
grace-period = "0s"

[clas.transport]
type = "udp"
bind-addr = "{disabled_bind_addr}"

[clas.schedule]
type = "one-shot"
start = "{start_str}"
end = "{end_str}"
"#
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let cfg = HamConfig::load(Some(&cfg_path)).unwrap();
    let server = HamServer::new(cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;

    // 1. Enabled scheduled HQFBP joins the in-progress one-shot window, then stops at expiry.
    wait_for_cla_online(&mgr, "hqfbp-catchup", true).await;
    wait_for_cla_online(&mgr, "hqfbp-catchup", false).await;

    // 2. Disabled scheduled HQFBP never activates even mid-window.
    let disabled = mgr
        .list_clas_overview()
        .await
        .clas
        .into_iter()
        .find(|c| c.name == "hqfbp-disabled-midwindow")
        .unwrap();
    assert_eq!(disabled.state, ClaOperationalState::Disabled);
    assert!(!disabled.tnc.online);

    drop(occupied_disabled);
    running.shutdown().await;
}

#[cfg(feature = "cla-hqfbp")]
#[tokio::test]
async fn test_scheduled_hqfbp_hot_registration_and_six_field_cron_rejection() {
    use dtnpm_core::config::cla::{ClaConfig, ClaType, ScheduleConfig};
    use std::time::Duration;

    // 1. 6-field cron expression on HQFBP CLA must fail fast at HamServer::new.
    let dir = tempfile::tempdir().unwrap();
    let bad_cfg_path = dir.path().join("bad_cron.toml");
    std::fs::write(
        &bad_cfg_path,
        r#"callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false

[[clas]]
name = "hqfbp-bad-cron"
type = "hqfbp"
enabled = true

[clas.transport]
type = "udp"
bind-addr = "127.0.0.1:0"

[clas.schedule]
type = "recurring"
cron = "0 */15 * * * *"
duration = "1m"
"#,
    )
    .unwrap();
    let bad_cfg = HamConfig::load(Some(&bad_cfg_path)).unwrap();
    assert!(
        HamServer::new(bad_cfg).await.is_err(),
        "6-field cron expression on scheduled HQFBP CLA must be rejected"
    );

    // 2. Hot-registering a scheduled HQFBP CLA via ClaManager::upsert_cla wires ContactCoordinator
    //    and preserves dormant startup outside the window.
    let base_cfg_path = dir.path().join("base.toml");
    std::fs::write(
        &base_cfg_path,
        r#"callsign = "STATA"
node-id = "dtn://stata/"

[storage]
in-memory = true

[grpc]
enabled = false
"#,
    )
    .unwrap();
    let base_cfg = HamConfig::load(Some(&base_cfg_path)).unwrap();
    let server = HamServer::new(base_cfg).await.unwrap();
    let mgr = server.cla_manager();
    let tracker = server.service_tracker();
    let running = common::RunningHamServer::spawn(server);
    wait_for_server_started(&tracker).await;

    let occupied = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = occupied.local_addr().unwrap();

    let hot_cfg = ClaConfig {
        name: "hqfbp-hot".to_string(),
        enabled: true,
        advertise: true,
        cla_type: ClaType::Other {
            cla_type: "hqfbp".to_string(),
            config: serde_json::json!({
                "grace-period": "0s",
                "transport": {
                    "type": "udp",
                    "bind-addr": bind_addr.to_string(),
                }
            }),
        },
        policy: None,
        schedule: Some(ScheduleConfig::Recurring {
            cron: "0 0 1 1 *".to_string(),
            duration: Duration::from_secs(60),
            max_retries: Some(2),
        }),
        max_retries: None,
        aliases: Vec::new(),
        modem_process: None,
        cat_control: None,
    };

    mgr.upsert_cla(hot_cfg, true, false).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let item = loop {
        if let Some(found) = mgr
            .list_clas_overview()
            .await
            .clas
            .into_iter()
            .find(|c| c.name == "hqfbp-hot")
            && found.window.next_window_utc.is_some()
        {
            break found;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for hot-registered HQFBP coordinator"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(item.state, ClaOperationalState::IdleScheduled);
    assert!(!item.tnc.online);
    assert_eq!(item.window.mode, "scheduled");

    // Release port, open opportunistic window, verify online -> offline transition.
    drop(occupied);
    mgr.open_window("hqfbp-hot", None, Duration::from_millis(250), false)
        .await
        .unwrap();
    wait_for_cla_online(&mgr, "hqfbp-hot", true).await;
    wait_for_cla_online(&mgr, "hqfbp-hot", false).await;

    running.shutdown().await;
}
