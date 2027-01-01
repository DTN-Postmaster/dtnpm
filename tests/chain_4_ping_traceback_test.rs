#![cfg(all(feature = "node", feature = "mod-rego-routing", feature = "web-core"))]

mod common;

use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, Command as AsyncCommand};
use tokio::sync::Mutex;

use dtnpm::ServiceTracker;
use dtnpm::config::cla::{ClaConfig, ClaType, Tcpclv4HamConfig};
use dtnpm::config::{GrpcAuthConfig, GrpcConfig, HamConfig, StorageConfig, WebConfig};
use dtnpm::server::HamServer;
use dtnpm_core::cla_manager::ClaManager;

static CHAIN_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn alloc_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local_addr")
        .port()
}

fn make_route_free_chain_node(
    callsign: &str,
    node_id: &str,
    grpc_port: u16,
    web_port: u16,
    tcp_port: u16,
    peer_tcp_port: Option<u16>,
) -> HamConfig {
    HamConfig {
        callsign: Some(callsign.to_string()),
        node_id: node_id.to_string(),
        storage: StorageConfig {
            in_memory: true,
            ..Default::default()
        },
        grpc: GrpcConfig {
            enabled: true,
            address: format!("127.0.0.1:{grpc_port}").parse().expect("grpc addr"),
            auth: GrpcAuthConfig {
                enabled: false,
                ..Default::default()
            },
        },
        web: Some(WebConfig {
            address: format!("127.0.0.1:{web_port}").parse().expect("web addr"),
            ..Default::default()
        }),
        clas: vec![ClaConfig {
            name: format!("tcpcl-{}", callsign.to_ascii_lowercase()),
            advertise: true,
            cla_type: ClaType::TcpClv4(Tcpclv4HamConfig {
                address: Some(format!("127.0.0.1:{tcp_port}").parse().expect("tcp addr")),
                listeners: None,
                require_tls: Some(false),
                peers: peer_tcp_port.map(|p| vec![format!("127.0.0.1:{p}")]),
                disabled_peers: Vec::new(),
                segment_mru: None,
                transfer_mru: None,
            }),
            policy: None,
            schedule: None,
            max_retries: None,
            aliases: Vec::new(),
            enabled: true,
            modem_process: None,
            cat_control: None,
        }],
        routes: vec![],
        ..Default::default()
    }
}

async fn wait_for_tcp(port: u16) -> Result<(), String> {
    let addr = format!("127.0.0.1:{port}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting for TCP listener on {addr}"));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_peer_connected(cla_mgr: &ClaManager, peer_port: u16) -> Result<(), String> {
    let addr: SocketAddr = format!("127.0.0.1:{peer_port}")
        .parse()
        .map_err(|e| format!("invalid peer addr: {e}"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if cla_mgr.is_peer_connected(&addr).await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for TCPCLv4 peer {addr} to connect"
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_echo_service(tracker: &ServiceTracker) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if tracker
            .list_services()
            .iter()
            .any(|svc| svc.eid.ends_with("/echo"))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(
                "timed out waiting for HamServer built-in echo service registration".into(),
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_stderr_line(
    stderr: ChildStderr,
    needle: &str,
    label: &str,
) -> Result<BufReader<ChildStderr>, String> {
    let mut reader = BufReader::new(stderr);
    let mut collected = String::new();
    let res = tokio::time::timeout(Duration::from_secs(15), async {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("{label} stderr read error: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "{label} exited before emitting '{needle}'; stderr:\n{collected}"
                ));
            }
            collected.push_str(&line);
            if line.contains(needle) {
                return Ok(());
            }
        }
    })
    .await;

    match res {
        Ok(Ok(())) => Ok(reader),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!(
            "timed out waiting for {label} stderr '{needle}'; stderr:\n{collected}"
        )),
    }
}

fn spawn_stderr_drain(mut reader: BufReader<ChildStderr>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            line.clear();
        }
    })
}

async fn run_dtnping(
    grpc_port: u16,
    temp_home: &std::path::Path,
    extra_args: &[&str],
) -> Result<String, String> {
    let mut args = vec![
        "-p".to_string(),
        grpc_port.to_string(),
        "-c".to_string(),
        "1".to_string(),
        "-W".to_string(),
        "15s".to_string(),
        "dtn://statd/echo".to_string(),
    ];
    for a in extra_args {
        args.push((*a).to_string());
    }

    let out = AsyncCommand::new(env!("CARGO_BIN_EXE_dtnping"))
        .env("HOME", temp_home)
        .args(&args)
        .output()
        .await
        .map_err(|e| format!("failed to run dtnping {args:?}: {e}"))?;

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(format!(
            "dtnping {args:?} failed (status={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status.code()
        ));
    }
    if !stdout.contains("Reply from dtn://statd/echo: seq=0") {
        return Err(format!(
            "expected reply from dtn://statd/echo in stdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    if !stdout.contains("1 received, 0.0% loss") {
        return Err(format!("expected 0.0% loss in stdout:\n{stdout}"));
    }
    if !stdout.contains("  treb: dtn://statd/ -> dtn://statc/ -> dtn://statb/") {
        return Err(format!("expected TREB trace in dtnping stdout:\n{stdout}"));
    }
    Ok(stdout)
}

#[test]
fn example_chain_4_configs_are_valid_and_route_free() {
    let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("chain-4-stations");
    for (file, expected_id, expected_call) in [
        ("stata.yaml", "dtn://stata/", "STATA"),
        ("statb.yaml", "dtn://statb/", "STATB"),
        ("statc.yaml", "dtn://statc/", "STATC"),
        ("statd.yaml", "dtn://statd/", "STATD"),
    ] {
        let cfg = HamConfig::load(Some(&examples_dir.join(file))).expect("load example config");
        assert_eq!(cfg.node_id, expected_id);
        assert_eq!(cfg.callsign.as_deref(), Some(expected_call));
        assert!(
            cfg.routes.is_empty(),
            "{file} must remain route-free (zero static routes)"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_four_station_chain_route_free_ping_spray_and_aprs() {
    let _guard = CHAIN_TEST_LOCK.lock().await;

    let grpc_a = alloc_port();
    let grpc_b = alloc_port();
    let grpc_c = alloc_port();
    let grpc_d = alloc_port();

    let web_a = alloc_port();
    let web_b = alloc_port();
    let web_c = alloc_port();
    let web_d = alloc_port();

    let tcp_a = alloc_port();
    let tcp_b = alloc_port();
    let tcp_c = alloc_port();
    let tcp_d = alloc_port();

    let cfg_d = make_route_free_chain_node("STATD", "dtn://statd/", grpc_d, web_d, tcp_d, None);
    let cfg_c =
        make_route_free_chain_node("STATC", "dtn://statc/", grpc_c, web_c, tcp_c, Some(tcp_d));
    let cfg_b =
        make_route_free_chain_node("STATB", "dtn://statb/", grpc_b, web_b, tcp_b, Some(tcp_c));
    let cfg_a =
        make_route_free_chain_node("STATA", "dtn://stata/", grpc_a, web_a, tcp_a, Some(tcp_b));

    let srv_d = HamServer::new(cfg_d).await.expect("srv_d");
    let srv_c = HamServer::new(cfg_c).await.expect("srv_c");
    let srv_b = HamServer::new(cfg_b).await.expect("srv_b");
    let srv_a = HamServer::new(cfg_a).await.expect("srv_a");

    let cla_c = srv_c.cla_manager();
    let cla_b = srv_b.cla_manager();
    let cla_a = srv_a.cla_manager();
    let st_d = srv_d.service_tracker();

    let h_d = common::RunningHamServer::spawn(srv_d);
    let h_c = common::RunningHamServer::spawn(srv_c);
    let h_b = common::RunningHamServer::spawn(srv_b);
    let h_a = common::RunningHamServer::spawn(srv_a);

    let temp_home = tempfile::tempdir().expect("tempdir");

    let test_res: Result<(), String> = async {
        wait_for_tcp(tcp_d).await?;
        wait_for_tcp(tcp_c).await?;
        wait_for_tcp(tcp_b).await?;
        wait_for_tcp(tcp_a).await?;

        wait_for_tcp(grpc_a).await?;
        wait_for_tcp(grpc_b).await?;
        wait_for_tcp(grpc_c).await?;
        wait_for_tcp(grpc_d).await?;

        wait_for_peer_connected(&cla_c, tcp_d).await?;
        wait_for_peer_connected(&cla_b, tcp_c).await?;
        wait_for_peer_connected(&cla_a, tcp_b).await?;
        wait_for_echo_service(&st_d).await?;

        // Allow Rego peer-observer route updates along the 4-station chain to settle
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 1. Spray-and-Wait across 4 route-free stations (STATA -> STATB -> STATC -> STATD -> echo -> STATC -> STATB -> STATA)
        run_dtnping(grpc_a, temp_home.path(), &["--spray-quota", "8"]).await?;

        // 2. APRS-like path listing transit relays
        run_dtnping(grpc_a, temp_home.path(), &["--aprs-path", "STATB,STATC"]).await?;

        // 3. APRS-like path including final destination
        run_dtnping(
            grpc_a,
            temp_home.path(),
            &["--aprs-path", "STATB,STATC,STATD"],
        )
        .await?;

        Ok(())
    }
    .await;

    common::shutdown_all([h_a, h_b, h_c, h_d]).await;

    if let Err(err) = test_res {
        panic!("{err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_four_station_chain_route_free_dtntrigger_reply() {
    let _guard = CHAIN_TEST_LOCK.lock().await;

    let grpc_a = alloc_port();
    let grpc_b = alloc_port();
    let grpc_c = alloc_port();
    let grpc_d = alloc_port();

    let web_a = alloc_port();
    let web_b = alloc_port();
    let web_c = alloc_port();
    let web_d = alloc_port();

    let tcp_a = alloc_port();
    let tcp_b = alloc_port();
    let tcp_c = alloc_port();
    let tcp_d = alloc_port();

    let cfg_d = make_route_free_chain_node("STATD", "dtn://statd/", grpc_d, web_d, tcp_d, None);
    let cfg_c =
        make_route_free_chain_node("STATC", "dtn://statc/", grpc_c, web_c, tcp_c, Some(tcp_d));
    let cfg_b =
        make_route_free_chain_node("STATB", "dtn://statb/", grpc_b, web_b, tcp_b, Some(tcp_c));
    let cfg_a =
        make_route_free_chain_node("STATA", "dtn://stata/", grpc_a, web_a, tcp_a, Some(tcp_b));

    let srv_d = HamServer::new(cfg_d).await.expect("srv_d");
    let srv_c = HamServer::new(cfg_c).await.expect("srv_c");
    let srv_b = HamServer::new(cfg_b).await.expect("srv_b");
    let srv_a = HamServer::new(cfg_a).await.expect("srv_a");

    let cla_c = srv_c.cla_manager();
    let cla_b = srv_b.cla_manager();
    let cla_a = srv_a.cla_manager();

    let h_d = common::RunningHamServer::spawn(srv_d);
    let h_c = common::RunningHamServer::spawn(srv_c);
    let h_b = common::RunningHamServer::spawn(srv_b);
    let h_a = common::RunningHamServer::spawn(srv_a);

    let temp_home = tempfile::tempdir().expect("tempdir");
    let script_path = temp_home.path().join("trigger_reply.sh");
    let dtnsend_bin = env!("CARGO_BIN_EXE_dtnsend");
    std::fs::write(
        &script_path,
        format!(
            "#!/bin/sh\nset -eu\nprintf 'FORTUNE_OK:%s' \"$DTN_RETURN_PATH\" | \"{dtnsend_bin}\" -p \"$DTN_GRPC_PORT\" -s responder -r \"$1\" --aprs-path \"$DTN_RETURN_PATH\"\n"
        ),
    )
    .expect("write trigger script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod trigger script");
    }

    let mut trigger_child: Option<tokio::process::Child> = None;
    let mut dtnprint_child: Option<tokio::process::Child> = None;
    let mut drain_handles = Vec::new();

    let test_res: Result<(), String> = async {
        wait_for_tcp(tcp_d).await?;
        wait_for_tcp(tcp_c).await?;
        wait_for_tcp(tcp_b).await?;
        wait_for_tcp(tcp_a).await?;

        wait_for_tcp(grpc_a).await?;
        wait_for_tcp(grpc_b).await?;
        wait_for_tcp(grpc_c).await?;
        wait_for_tcp(grpc_d).await?;

        wait_for_peer_connected(&cla_c, tcp_d).await?;
        wait_for_peer_connected(&cla_b, tcp_c).await?;
        wait_for_peer_connected(&cla_a, tcp_b).await?;

        // Allow Rego peer-observer route updates along the 4-station chain to settle
        tokio::time::sleep(Duration::from_millis(200)).await;

        let mut trigger = AsyncCommand::new(env!("CARGO_BIN_EXE_dtntrigger"))
            .env("HOME", temp_home.path())
            .args([
                "-p",
                &grpc_d.to_string(),
                "-e",
                "responder",
                "--verify-policy",
                "warn",
                "-c",
                script_path.to_str().expect("utf8 script path"),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn dtntrigger: {e}"))?;

        let trigger_stderr = trigger
            .stderr
            .take()
            .ok_or_else(|| "missing dtntrigger stderr".to_string())?;
        trigger_child = Some(trigger);
        let trigger_reader = wait_for_stderr_line(
            trigger_stderr,
            "Listening for trigger events on:",
            "dtntrigger",
        )
        .await?;
        drain_handles.push(spawn_stderr_drain(trigger_reader));

        let mut dtnprint = AsyncCommand::new(env!("CARGO_BIN_EXE_dtnprint"))
            .env("HOME", temp_home.path())
            .args(["-p", &grpc_a.to_string(), "-s", "client"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn dtnprint: {e}"))?;

        let dtnprint_stderr = dtnprint
            .stderr
            .take()
            .ok_or_else(|| "missing dtnprint stderr".to_string())?;
        let dtnprint_stdout = dtnprint
            .stdout
            .take()
            .ok_or_else(|| "dtnprint stdout missing".to_string())?;
        dtnprint_child = Some(dtnprint);
        let dtnprint_reader =
            wait_for_stderr_line(dtnprint_stderr, "Listening for bundles on:", "dtnprint").await?;
        drain_handles.push(spawn_stderr_drain(dtnprint_reader));

        for extra_flag in [["--spray-quota", "8"], ["--aprs-path", "STATB,STATC"]] {
            let mut child = AsyncCommand::new(dtnsend_bin)
                .env("HOME", temp_home.path())
                .args([
                    "-p",
                    &grpc_a.to_string(),
                    "-s",
                    "client",
                    "-r",
                    "dtn://statd/responder",
                    extra_flag[0],
                    extra_flag[1],
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("spawn dtnsend: {e}"))?;

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "dtnsend stdin missing".to_string())?;
            stdin
                .write_all(b"en")
                .await
                .map_err(|e| format!("write payload: {e}"))?;
            drop(stdin);

            let out = child
                .wait_with_output()
                .await
                .map_err(|e| format!("wait dtnsend: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "dtnsend {:?} failed: {}",
                    extra_flag,
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
        }

        let mut reader = BufReader::new(dtnprint_stdout);
        let mut captured = String::new();
        let _ = tokio::time::timeout(Duration::from_secs(20), async {
            let mut line = String::new();
            while captured
                .matches("FORTUNE_OK:dtn://statc/,dtn://statb/")
                .count()
                < 2
            {
                line.clear();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                captured.push_str(&line);
            }
        })
        .await;

        let count = captured
            .matches("FORTUNE_OK:dtn://statc/,dtn://statb/")
            .count();
        if count != 2 {
            return Err(format!(
                "expected 2 route-free traceback replies at STATA dtnprint; got {count}:\n{captured}"
            ));
        }

        Ok(())
    }
    .await;

    if let Some(mut child) = dtnprint_child {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    if let Some(mut child) = trigger_child {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    for h in drain_handles {
        h.abort();
    }
    common::shutdown_all([h_a, h_b, h_c, h_d]).await;

    if let Err(err) = test_res {
        panic!("{err}");
    }
}
