#![cfg(all(feature = "node", feature = "cli"))]

mod common;

use std::process::Command;

use dtnpm::{HamConfig, HamServer, InternalStorage, NoopSenderCla};
use dtnpm_core::config::{GrpcAuthConfig, GrpcTokenEntry};
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::cla::ClaInit;
use std::sync::Arc;
use tempfile::tempdir;

#[test]
fn test_cli_user_and_token_management() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("station.toml");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();

    let cfg_toml = format!(
        r#"callsign = "F4CLI"
node-id = "dtn://f4cli/"

[storage]
in-memory = false
data-dir = "{}"

[grpc]
enabled = false
"#,
        data_dir.display()
    );
    std::fs::write(&cfg_path, cfg_toml).unwrap();

    let bin = env!("CARGO_BIN_EXE_dtnpm");

    // 1. Add user via CLI
    let out = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "user",
            "add",
            "f4abc",
            "--role",
            "Operator",
            "--password",
            "RadioPass1!",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "user add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Update password via CLI
    let out = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "user",
            "passwd",
            "f4abc",
            "--password",
            "RadioPass2!",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "user passwd failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. List users
    let out = Command::new(bin)
        .args(["--config", cfg_path.to_str().unwrap(), "user", "list"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("f4abc\tOperator"), "stdout={stdout}");

    // 4. Create API token
    let out = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "token",
            "add",
            "ltp-kiss-daemon",
            "--role",
            "Admin",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let raw_token = stdout
        .lines()
        .find_map(|l| l.split("never shown again): ").nth(1))
        .expect("token output must contain raw token")
        .trim()
        .to_string();
    assert!(raw_token.starts_with("dtnpm_"));

    // Verify password & token directly against SQLite InternalStorage
    let storage = InternalStorage::new_disk_with_quota(&data_dir, 1024 * 1024).unwrap();
    assert!(
        storage
            .verify_iam_user_password("f4abc", "RadioPass2!")
            .unwrap()
            .is_some()
    );
    let tok_rec = storage
        .verify_iam_api_token(&raw_token)
        .unwrap()
        .expect("CLI-issued token must verify");
    assert_eq!(tok_rec.role, "Admin");

    // 5. Revoke token and verify rejection
    let out = Command::new(bin)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "token",
            "revoke",
            "ltp-kiss-daemon",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(storage.verify_iam_api_token(&raw_token).unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ham_server_grpc_gateway_and_uds_registration() {
    let dir = tempdir().unwrap();
    let sock_path = dir.path().join("dtnpm-grpc.sock");
    let grpc_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    let cfg = HamConfig {
        callsign: Some("F4GW".to_string()),
        node_id: "dtn://f4gw/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        web: None,
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: format!("127.0.0.1:{grpc_port}").parse().unwrap(),
            auth: GrpcAuthConfig {
                enabled: true,
                allow_unauthenticated_non_loopback: false,
                socket_path: Some(sock_path.clone()),
                socket_group: None,
                socket_mode: "0600".to_string(),
                tokens: vec![
                    GrpcTokenEntry {
                        name: "admin-cli".to_string(),
                        token: "super-secret-admin-tok".to_string(),
                        role: "Admin".to_string(),
                    },
                    GrpcTokenEntry {
                        name: "readonly-op".to_string(),
                        token: "super-secret-op-tok".to_string(),
                        role: "Operator".to_string(),
                    },
                ],
            },
        },
        ..Default::default()
    };

    let server = HamServer::new(cfg).await.unwrap();
    let server_task = common::RunningHamServer::spawn(server);

    // Wait briefly for gateway TCP + UDS socket initialization
    let endpoint = format!("http://127.0.0.1:{grpc_port}");
    for _ in 0..50 {
        if sock_path.exists()
            && tokio::net::TcpStream::connect(("127.0.0.1", grpc_port))
                .await
                .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(sock_path.exists(), "UDS socket must exist");

    // 1. No token over TCP -> rejected
    let (unauth_bpa, _g1) = dtnpm_core::create_remote_bpa(&endpoint, None, None).unwrap();
    let res = unauth_bpa
        .register_cla(
            "unauth-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await;
    assert!(res.is_err(), "unauthenticated register_cla must fail");

    // 2. Operator token over TCP -> rejected by Rego PBAC for CLA registration
    let (op_bpa, _g2) =
        dtnpm_core::create_remote_bpa(&endpoint, Some("super-secret-op-tok"), None).unwrap();
    let res = op_bpa
        .register_cla(
            "op-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await;
    assert!(res.is_err(), "Operator cannot register admin CLA");

    // 3. Admin token over TCP -> allowed
    let (admin_bpa, _g3) =
        dtnpm_core::create_remote_bpa(&endpoint, Some("super-secret-admin-tok"), None).unwrap();
    let node_ids = admin_bpa
        .register_cla(
            "admin-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await
        .expect("Admin token register_cla must succeed");
    assert!(!node_ids.is_empty());

    // 4. Unix Domain Socket -> implicitly local Admin without token
    let sock_str = sock_path.to_str().unwrap();
    let (uds_bpa, _g4) = dtnpm_core::create_remote_bpa(&endpoint, None, Some(sock_str)).unwrap();
    let node_ids_uds = uds_bpa
        .register_cla(
            "uds-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await
        .expect("UDS register_cla must succeed without token");
    assert!(!node_ids_uds.is_empty());

    server_task.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_grpc_default_auth_enabled_and_non_loopback_guard() {
    // 1. Non-loopback unauthenticated gRPC is rejected fail-closed without explicit opt-in.
    let cfg_reject = HamConfig {
        callsign: Some("F4GRD".to_string()),
        node_id: "dtn://f4grd/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "0.0.0.0:0".parse().unwrap(),
            auth: GrpcAuthConfig {
                enabled: false,
                allow_unauthenticated_non_loopback: false,
                ..Default::default()
            },
        },
        ..Default::default()
    };
    let err = match HamServer::new(cfg_reject).await {
        Ok(_) => panic!("non-loopback unauthenticated gRPC must be rejected without opt-in"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("non-loopback"),
        "unexpected error: {err}"
    );

    // 2. Explicit opt-in allows constructing HamServer with non-loopback unauthenticated gRPC.
    let cfg_opt_in = HamConfig {
        callsign: Some("F4OPT".to_string()),
        node_id: "dtn://f4opt/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: "0.0.0.0:0".parse().unwrap(),
            auth: GrpcAuthConfig {
                enabled: false,
                allow_unauthenticated_non_loopback: true,
                ..Default::default()
            },
        },
        ..Default::default()
    };
    let server_opt_in = HamServer::new(cfg_opt_in)
        .await
        .expect("explicit opt-in must allow non-loopback unauthenticated gRPC");
    server_opt_in.shutdown().await;

    // 3. Default GrpcConfig has auth enabled and rejects unauthenticated TCP registrations.
    let grpc_port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let cfg_default_auth = HamConfig {
        callsign: Some("F4DEF".to_string()),
        node_id: "dtn://f4def/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: format!("127.0.0.1:{grpc_port}").parse().unwrap(),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(cfg_default_auth.grpc.auth.enabled);
    let server = HamServer::new(cfg_default_auth).await.unwrap();
    let server_task = common::RunningHamServer::spawn(server);
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(("127.0.0.1", grpc_port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let endpoint = format!("http://127.0.0.1:{grpc_port}");
    let (unauth_bpa, _g) = dtnpm_core::create_remote_bpa(&endpoint, None, None).unwrap();
    let res = unauth_bpa
        .register_cla(
            "unauth-default".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await;
    assert!(
        res.is_err(),
        "default GrpcConfig must reject unauthenticated TCP register_cla"
    );
    server_task.shutdown().await;

    // 4. UDS-only mode ([grpc].enabled = false + socket_path set with default grpc.auth.enabled = true)
    //    must NOT bind the TCP port while serving UDS registrations cleanly.
    #[cfg(unix)]
    {
        let dir = tempdir().unwrap();
        let sock_path = dir.path().join("uds-only.sock");
        let unused_tcp_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let cfg_uds_only = HamConfig {
            callsign: Some("F4UDS".to_string()),
            node_id: "dtn://f4uds/".to_string(),
            storage: dtnpm_core::config::StorageConfig {
                in_memory: true,
                ..Default::default()
            },
            grpc: dtnpm_core::config::GrpcConfig {
                enabled: false,
                address: format!("127.0.0.1:{unused_tcp_port}").parse().unwrap(),
                auth: GrpcAuthConfig {
                    socket_path: Some(sock_path.clone()),
                    ..Default::default()
                },
            },
            ..Default::default()
        };
        assert!(cfg_uds_only.grpc.auth.enabled);
        let uds_server = HamServer::new(cfg_uds_only).await.unwrap();
        let uds_task = common::RunningHamServer::spawn(uds_server);
        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(sock_path.exists(), "UDS socket must exist in UDS-only mode");
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", unused_tcp_port))
                .await
                .is_err(),
            "TCP gRPC port must NOT be bound when [grpc].enabled = false"
        );
        let sock_str = sock_path.to_str().unwrap();
        let (uds_bpa, _g_uds) =
            dtnpm_core::create_remote_bpa("http://127.0.0.1:50051", None, Some(sock_str)).unwrap();
        let node_ids = uds_bpa
            .register_cla(
                "uds-only-cla".to_string(),
                Arc::new(NoopSenderCla::default()),
                None,
                ClaInit::default(),
            )
            .await
            .expect("UDS registration must succeed in UDS-only mode");
        assert!(!node_ids.is_empty());
        uds_task.shutdown().await;
    }
}

#[cfg(unix)]
fn pick_ephemeral_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ham_server_persistent_uds_gateway_permissions_and_opt_out() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    // 1. Persistent HamServer on an ephemeral port (no host port 50051 collision) with explicit UDS:
    //    verifies 0700 parent dir creation, 0600 socket permissions, fail-closed TCP,
    //    live UDS round-trip, and clean socket removal on shutdown.
    let dir = tempfile::Builder::new().prefix("dtn-").tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let sock_dir = dir.path().join("sock");
    let sock_path = sock_dir.join("dtnpm.sock");
    let grpc_port = pick_ephemeral_port();

    let cfg = HamConfig {
        callsign: Some("F4UDS1".to_string()),
        node_id: "dtn://f4uds1/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: false,
            data_dir: Some(data_dir.clone()),
            ..Default::default()
        },
        web: None,
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: format!("127.0.0.1:{grpc_port}").parse().unwrap(),
            auth: GrpcAuthConfig {
                enabled: true,
                allow_unauthenticated_non_loopback: false,
                socket_path: Some(sock_path.clone()),
                socket_group: None,
                socket_mode: "0600".to_string(),
                tokens: Vec::new(),
            },
        },
        ..Default::default()
    };

    let server = HamServer::new(cfg).await.unwrap();
    let server_task = common::RunningHamServer::spawn(server);

    for _ in 0..80 {
        if sock_path.exists()
            && tokio::net::TcpStream::connect(("127.0.0.1", grpc_port))
                .await
                .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(sock_path.exists(), "UDS socket must exist");

    let dir_mode = std::fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "UDS parent directory must be mode 0700");
    let sock_mode = std::fs::symlink_metadata(&sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(sock_mode, 0o600, "UDS socket must be mode 0600");

    // Unauthenticated TCP must still be rejected fail-closed.
    let endpoint = format!("http://127.0.0.1:{grpc_port}");
    let (tcp_bpa, _g_tcp) = dtnpm_core::create_remote_bpa(&endpoint, None, None).unwrap();
    let tcp_res = tcp_bpa
        .register_cla(
            "tcp-unauth-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await;
    assert!(tcp_res.is_err(), "unauthenticated TCP must be rejected");

    // Live UDS round-trip succeeds without a Bearer token.
    let sock_str = sock_path.to_str().unwrap();
    let (uds_bpa, _g_uds) = dtnpm_core::create_remote_bpa(&endpoint, None, Some(sock_str)).unwrap();
    let node_ids = uds_bpa
        .register_cla(
            "persistent-uds-cla".to_string(),
            Arc::new(NoopSenderCla::default()),
            None,
            ClaInit::default(),
        )
        .await
        .expect("live UDS gateway round-trip must succeed");
    assert!(!node_ids.is_empty());

    server_task.shutdown().await;
    for _ in 0..40 {
        if !sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        !sock_path.exists(),
        "UDS socket should be removed cleanly on shutdown"
    );

    // 2. Explicit opt-out (`socket-path = ""`) with `grpc.enabled = false` must NOT bind TCP or UDS.
    let dir_disabled = tempfile::Builder::new().prefix("dtn-").tempdir().unwrap();
    let data_disabled = dir_disabled.path().join("data");
    let unused_port = pick_ephemeral_port();
    let cfg_disabled = HamConfig {
        callsign: Some("F4NOGRPC".to_string()),
        node_id: "dtn://f4nogrpc/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: false,
            data_dir: Some(data_disabled.clone()),
            ..Default::default()
        },
        web: None,
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: false,
            address: format!("127.0.0.1:{unused_port}").parse().unwrap(),
            auth: GrpcAuthConfig {
                socket_path: Some(PathBuf::from("")),
                ..Default::default()
            },
        },
        ..Default::default()
    };
    let disabled_server = HamServer::new(cfg_disabled).await.unwrap();
    let disabled_task = common::RunningHamServer::spawn(disabled_server);
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", unused_port))
            .await
            .is_err(),
        "TCP gRPC port must not bind when grpc.enabled = false and socket-path = \"\""
    );
    assert!(
        !data_disabled.join("dtnpm.sock").exists(),
        "no UDS socket may be created when grpc.enabled = false"
    );
    disabled_task.shutdown().await;

    // 3. Persistent HamServer on non-50051 port with socket_path = None must NOT auto-bind
    //    <data_dir>/dtnpm.sock while keeping TCP auth active.
    let dir_non_default = tempfile::Builder::new().prefix("dtn-").tempdir().unwrap();
    let data_non_default = dir_non_default.path().join("data");
    let non_default_port = pick_ephemeral_port();
    let cfg_non_default = HamConfig {
        callsign: Some("F4PORT".to_string()),
        node_id: "dtn://f4port/".to_string(),
        storage: dtnpm_core::config::StorageConfig {
            in_memory: false,
            data_dir: Some(data_non_default.clone()),
            ..Default::default()
        },
        web: None,
        grpc: dtnpm_core::config::GrpcConfig {
            enabled: true,
            address: format!("127.0.0.1:{non_default_port}").parse().unwrap(),
            auth: GrpcAuthConfig {
                enabled: true,
                socket_path: None,
                ..Default::default()
            },
        },
        ..Default::default()
    };
    let non_default_server = HamServer::new(cfg_non_default).await.unwrap();
    let non_default_task = common::RunningHamServer::spawn(non_default_server);
    for _ in 0..80 {
        if tokio::net::TcpStream::connect(("127.0.0.1", non_default_port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", non_default_port))
            .await
            .is_ok(),
        "authenticated TCP gateway must be listening on non-default port"
    );
    assert!(
        !data_non_default.join("dtnpm.sock").exists(),
        "non-50051 port must not auto-bind <data_dir>/dtnpm.sock"
    );
    non_default_task.shutdown().await;
}
