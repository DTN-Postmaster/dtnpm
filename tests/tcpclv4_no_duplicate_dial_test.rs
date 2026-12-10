#![cfg(feature = "node")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dtnpm_core::cla_manager::{ClaManager, PeerConnectionStatus};
use dtnpm_core::coordinator::{ContactExecutionEndpoint, endpoint::TcpclContactEndpoint};
use hardy_bpa::bpa::{Bpa, BpaRegistration};
use hardy_bpa::node_ids::NodeIds;
use hardy_tcpclv4::Tcpclv4;
use tokio::net::TcpListener;
use tokio::sync::watch;

async fn build_bpa(node_id: &str) -> Bpa {
    let node_ids = NodeIds::try_from(&[node_id.parse().unwrap()][..]).unwrap();
    let bpa = Bpa::builder().node_ids(node_ids).build().await.unwrap();
    bpa.start(false).await;
    bpa
}

async fn spawn_counting_proxy(
    target_rx: watch::Receiver<SocketAddr>,
) -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_clone = accepted.clone();

    let handle = tokio::spawn(async move {
        while let Ok((mut client_stream, _)) = listener.accept().await {
            accepted_clone.fetch_add(1, Ordering::SeqCst);
            let target = *target_rx.borrow();
            tokio::spawn(async move {
                if let Ok(mut server_stream) = tokio::net::TcpStream::connect(target).await {
                    let _ =
                        tokio::io::copy_bidirectional(&mut client_stream, &mut server_stream).await;
                }
            });
        }
    });

    (proxy_addr, accepted, handle)
}

#[tokio::test]
async fn tcpclv4_start_contact_and_connect_peer_do_not_duplicate_sessions_and_reconnect_after_drop()
{
    let server_bpa = build_bpa("dtn://server/").await;
    let server_cla = Arc::new(
        Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap(),
    );
    server_bpa
        .register_cla(
            "tcp-srv".to_string(),
            server_cla.clone(),
            None,
            server_cla.cla_init(),
        )
        .await
        .unwrap();
    let server_addr = server_cla.listen_addresses()[0];

    let (target_tx, target_rx) = watch::channel(server_addr);
    let (proxy_addr, accepted_count, proxy_handle) = spawn_counting_proxy(target_rx).await;

    let client_bpa = build_bpa("dtn://client/").await;
    let client_cla = Arc::new(Tcpclv4::builder().build().unwrap());
    client_bpa
        .register_cla(
            "tcp-cli".to_string(),
            client_cla.clone(),
            None,
            client_cla.cla_init(),
        )
        .await
        .unwrap();

    let cla_manager = ClaManager::new();
    cla_manager
        .register_tcp_peer(client_cla.clone(), proxy_addr)
        .await;
    let endpoint = TcpclContactEndpoint::new(cla_manager.clone(), proxy_addr);

    // 1. Initial contact establishes exactly 1 TCP connection.
    endpoint.start_contact("SERVER", None).await.unwrap();
    assert!(cla_manager.is_peer_connected(&proxy_addr).await);
    assert!(endpoint.is_active().await);
    assert_eq!(accepted_count.load(Ordering::SeqCst), 1);

    // 2. Repeated sequential scheduled windows & connect_peer calls must NOT open extra sockets.
    for _ in 0..5 {
        endpoint.start_contact("SERVER", None).await.unwrap();
        cla_manager
            .connect_peer(&proxy_addr.to_string())
            .await
            .unwrap();
    }
    assert_eq!(accepted_count.load(Ordering::SeqCst), 1);

    // 3. Concurrent connect_peer & connect_tcp_peer calls must coalesce via per-address dial lock.
    let mut handles = Vec::new();
    for _ in 0..3 {
        let mgr = cla_manager.clone();
        let addr_str = proxy_addr.to_string();
        handles.push(tokio::spawn(
            async move { mgr.connect_peer(&addr_str).await },
        ));
    }
    for h in handles {
        h.await.unwrap().unwrap();
    }
    assert!(
        !cla_manager
            .connect_tcp_peer(&client_cla, proxy_addr)
            .await
            .unwrap()
    );
    assert_eq!(accepted_count.load(Ordering::SeqCst), 1);

    // 4. Drop the server session and confirm live status reconciliation + reconnect-guardian behavior.
    server_cla.unregister().await;
    server_bpa.shutdown().await;

    tokio::time::timeout(
        Duration::from_secs(5),
        client_cla.sessions_closed(proxy_addr),
    )
    .await
    .expect("client session should close after server shutdown");

    let statuses = cla_manager.list_peer_statuses().await;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].status, PeerConnectionStatus::Disconnected);
    assert!(!cla_manager.is_peer_connected(&proxy_addr).await);
    assert!(!endpoint.is_active().await);

    // Start a fresh server CLA on a new ephemeral port and point the proxy at it.
    let server_bpa_2 = build_bpa("dtn://server/").await;
    let server_cla_2 = Arc::new(
        Tcpclv4::builder()
            .listen("127.0.0.1:0".parse().unwrap())
            .build()
            .unwrap(),
    );
    server_bpa_2
        .register_cla(
            "tcp-srv-2".to_string(),
            server_cla_2.clone(),
            None,
            server_cla_2.cla_init(),
        )
        .await
        .unwrap();
    target_tx.send(server_cla_2.listen_addresses()[0]).unwrap();

    endpoint.start_contact("SERVER", None).await.unwrap();
    let statuses = cla_manager.list_peer_statuses().await;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].status, PeerConnectionStatus::Connected);
    assert_eq!(accepted_count.load(Ordering::SeqCst), 2);

    // 5. Unregistering the CLA cleans up tracked peer statuses and dial locks.
    cla_manager.unregister_tcp_cla(&client_cla).await;
    assert!(cla_manager.list_peer_statuses().await.is_empty());

    proxy_handle.abort();
    client_cla.unregister().await;
    client_bpa.shutdown().await;
    server_cla_2.unregister().await;
    server_bpa_2.shutdown().await;
}
