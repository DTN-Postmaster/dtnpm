//! Runtime CLA adapters (`ClaRuntimeHandle`) and dynamic hot-registration factory
//! (`HamClaEngineFactory`) bridging `dtnpm` concrete CLA engines with `dtnpm_core::ClaManager`.

use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use dtnpm_core::backoff::{BackoffConfig, ExponentialBackoff};
use dtnpm_core::cat_rigctld::{CatTelemetrySnapshot, RigctldClient};
use dtnpm_core::cla_manager::{ClaManager, ManagedClaEntry};
use dtnpm_core::cla_observer::{ClaLifecycleGate, ObservedCla, PeerObserver};
use dtnpm_core::cla_supervisor::{
    ClaBuiltRuntime, ClaEngineFactory, ClaOperationalState, ClaRuntimeHandle, ConfigTrustSource,
    InFlightTransferDto, ModemProcessSupervisor, TncTelemetryDto, now_epoch_ms,
};
use dtnpm_core::config::cla::{ClaConfig, ClaType, ScheduleConfig, cla_control_probe_addr};
use dtnpm_core::coordinator::{ContactCoordinator, ContactSchedule, ContactTarget};
#[cfg(any(feature = "cla-ltp", feature = "cla-hqfbp"))]
use dtnpm_core::kiss_hw::KissHardwareRequest;
use hardy_async::{CancellationToken, TaskPool, async_trait};
use hardy_bpa::bpa::{Bpa, BpaRegistration};
use hardy_bpa::cla::{Cla, ClaAddress, ClaInit};
use hardy_bpv7::bundle::Id;
use hardy_bpv7::eid::NodeId;
use tokio::sync::{OnceCell, watch};
use tracing::{info, warn};

/// Wraps a [`ContactExecutionEndpoint`] to ensure any configured external modem and `rigctld`
/// processes are running (skipping launch if already reachable) before opening a scheduled contact.
pub struct AuxProcessEndpointWrapper {
    pub inner: Arc<dyn dtnpm_core::coordinator::ContactExecutionEndpoint>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
}

#[async_trait]
impl dtnpm_core::coordinator::ContactExecutionEndpoint for AuxProcessEndpointWrapper {
    async fn start_contact(&self, callsign: &str, node_id: Option<&NodeId>) -> Result<(), String> {
        if self
            .cla_manager
            .is_cla_or_peer_silenced(&self.cla_name, Some(callsign))
            .await
        {
            return Err(format!(
                "Peer '{callsign}' on CLA '{}' is disabled or paused",
                self.cla_name
            ));
        }
        self.cla_manager
            .ensure_aux_processes_running(&self.cla_name)
            .await;
        self.inner.start_contact(callsign, node_id).await
    }

    async fn end_contact(&self, callsign: &str) -> Result<(), String> {
        self.inner.end_contact(callsign).await
    }

    async fn is_active(&self) -> bool {
        self.inner.is_active().await
    }
}

enum RetryOutcome<T> {
    Done(T),
    Silenced,
    TimedOut(Option<String>),
}

async fn retry_until_deadline<T, F, Fut>(
    mgr: &ClaManager,
    cla_name: &str,
    peer_id: &str,
    duration: Duration,
    failure_prefix: &str,
    mut op: F,
) -> RetryOutcome<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let deadline = tokio::time::Instant::now() + duration;
    let mut backoff = ExponentialBackoff::new(BackoffConfig::default());
    let mut last_err = None;

    while tokio::time::Instant::now() < deadline {
        if mgr.is_cla_or_peer_silenced(cla_name, Some(peer_id)).await {
            backoff.reset();
            return RetryOutcome::Silenced;
        }
        match op().await {
            Ok(val) => {
                backoff.reset();
                return RetryOutcome::Done(val);
            }
            Err(msg) => {
                mgr.push_console(
                    cla_name,
                    "TNC",
                    format!("{failure_prefix} {peer_id} failed: {msg}"),
                )
                .await;
                last_err = Some(msg);
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let Some(delay) = backoff.next_delay() else {
                    break;
                };
                tokio::time::sleep(delay.min(remaining)).await;
            }
        }
    }
    RetryOutcome::TimedOut(last_err)
}

/// Runtime handle for `Tcpclv4`.
pub struct TcpclRuntimeHandle {
    pub cla: Arc<hardy_tcpclv4::Tcpclv4>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
    pub default_peers: Vec<std::net::SocketAddr>,
}

impl TcpclRuntimeHandle {
    fn spawn_continuous_dials(&self, max_retries: Option<u32>) {
        for &addr in &self.default_peers {
            let cla = self.cla.clone();
            let mgr = self.cla_manager.clone();
            let cla_name = self.cla_name.clone();
            tokio::spawn(async move {
                let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                    max_retries,
                ));
                loop {
                    if mgr
                        .is_cla_or_peer_silenced(&cla_name, Some(&addr.to_string()))
                        .await
                    {
                        backoff.reset();
                        break;
                    }
                    match mgr.connect_tcp_peer(&cla, addr).await {
                        Ok(true) => {
                            backoff.reset();
                            mgr.push_console(
                                &cla_name,
                                "TNC",
                                format!("TCPCLv4 connected to {addr}"),
                            )
                            .await;
                            break;
                        }
                        Ok(false) => {
                            backoff.reset();
                            break;
                        }
                        Err(e) => {
                            mgr.push_console(
                                &cla_name,
                                "TNC",
                                format!("TCPCLv4 connect to {addr} failed: {e}"),
                            )
                            .await;
                            let Some(delay) = backoff.next_delay() else {
                                break;
                            };
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
            });
        }
    }
}

#[async_trait]
impl ClaRuntimeHandle for TcpclRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        let targets: Vec<std::net::SocketAddr> = match peer.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => p
                .to_socket_addrs()
                .map(|iter| iter.collect())
                .map_err(|e| format!("Invalid TCPCLv4 peer address '{p}': {e}"))?,
            _ => self.default_peers.clone(),
        };
        if targets.is_empty() {
            return Err("No TCPCLv4 peer address specified or configured".to_string());
        }
        let window_dur = if duration.is_zero() {
            Duration::from_secs(60)
        } else {
            duration
        };
        for addr in targets {
            let cla = self.cla.clone();
            let mgr = self.cla_manager.clone();
            let cla_name = self.cla_name.clone();
            tokio::spawn(async move {
                let peer_str = addr.to_string();
                if let RetryOutcome::Done(connected) = retry_until_deadline(
                    &mgr,
                    &cla_name,
                    &peer_str,
                    window_dur,
                    "TCPCLv4 connect to",
                    || {
                        let mgr = mgr.clone();
                        let cla = cla.clone();
                        async move {
                            mgr.connect_tcp_peer(&cla, addr)
                                .await
                                .map_err(|e| e.to_string())
                        }
                    },
                )
                .await
                {
                    let msg = if connected {
                        format!("TCPCLv4 connected to {addr}")
                    } else {
                        format!("TCPCLv4 session to {addr} already active; skipping duplicate dial")
                    };
                    mgr.push_console(&cla_name, "TNC", msg).await;
                }
            });
        }
        Ok(())
    }

    async fn pause(&self) -> Result<(), String> {
        self.cla_manager
            .push_console(
                &self.cla_name,
                "TNC",
                "TCPCLv4 paused; peers silenced".to_string(),
            )
            .await;
        Ok(())
    }

    async fn disable(&self) -> Result<(), String> {
        self.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        if let Some(cfg) = self.cla_manager.get_cla_config(&self.cla_name).await
            && !cfg.is_scheduled_or_oneshot()
            && !self
                .cla_manager
                .is_cla_or_peer_silenced(&self.cla_name, None)
                .await
        {
            self.spawn_continuous_dials(cfg.max_retries);
        }
        Ok(())
    }

    async fn enable(&self) -> Result<(), String> {
        self.resume().await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: true,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "tcpclv4".to_string(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cla_manager.unregister_tcp_cla(&self.cla).await;
        self.cla.unregister().await;
    }
}

#[cfg(feature = "cla-mercury")]
pub fn spawn_mercury_telemetry_bridge(
    cla: Arc<dtnpm_cla_mercury_arq::MercuryCla>,
    cla_manager: ClaManager,
    cla_name: String,
) {
    let mut events = cla.subscribe_events();
    let mut heard_rx = cla.subscribe_heard();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut last_in_flight: Option<dtnpm_core::cla_supervisor::InFlightTransferDto> = None;
        let mut heard_closed = false;

        loop {
            tokio::select! {
                ev = events.recv() => {
                    match ev {
                        Ok(ev) => {
                            cla_manager.push_console(&cla_name, ev.tag, ev.message).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            cla_manager
                                .push_console(
                                    &cla_name,
                                    "CSCL",
                                    format!("(telemetry bridge lagged, skipped {skipped} events)"),
                                )
                                .await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                heard = heard_rx.recv(), if !heard_closed => {
                    match heard {
                        Ok(h) => {
                            let source = match h.kind {
                                dtnpm_cla_mercury_arq::MercuryHeardKind::Beacon => {
                                    dtnpm_core::heard_store::HeardSource::Beacon
                                }
                                dtnpm_cla_mercury_arq::MercuryHeardKind::Call
                                | dtnpm_cla_mercury_arq::MercuryHeardKind::Cq => {
                                    dtnpm_core::heard_store::HeardSource::PassiveRf
                                }
                            };
                            let mut obs = dtnpm_core::heard_store::HeardObservation::new(
                                h.callsign,
                                cla_name.clone(),
                                "mercury-arq",
                                source,
                            );
                            obs.freq_hz = h.freq_hz;
                            obs.grid = h.grid;
                            obs.bw_hz = h.bw_hz;
                            obs.snr_db = h.snr_db;
                            obs.mode = Some(h.mode);
                            cla_manager.record_heard(obs).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            heard_closed = true;
                        }
                    }
                }
                _ = tick.tick() => {
                    let s = cla.telemetry_snapshot().await;
                    let next = s.in_flight_bundle_id.as_ref().map(|bid| {
                        let phase = if s.in_flight_waiting_ack {
                            "Waiting ACK"
                        } else if s.ptt_tx {
                            "TX"
                        } else {
                            "ARQ"
                        };
                        let seq_str = s
                            .in_flight_seq
                            .map(|seq| format!("seq={seq} • "))
                            .unwrap_or_default();
                        dtnpm_core::cla_supervisor::InFlightTransferDto {
                            bundle_id: bid.clone(),
                            display_name: format!("{seq_str}{phase} • {bid}"),
                            sent_bytes: s.in_flight_sent_bytes,
                            total_bytes: s.in_flight_payload_bytes,
                            progress_pct: s.in_flight_progress_pct,
                        }
                    });
                    if next != last_in_flight {
                        last_in_flight = next.clone();
                        cla_manager.update_in_flight(&cla_name, next).await;
                    }
                }
            }
        }
    });
}

/// Runtime handle for `MercuryCla`.
#[cfg(feature = "cla-mercury")]
pub struct MercuryRuntimeHandle {
    pub cla: Arc<dtnpm_cla_mercury_arq::MercuryCla>,
    pub cla_manager: ClaManager,
    pub cla_name: String,
    pub default_peer: Option<String>,
    pub grace_period: Duration,
}

#[cfg(feature = "cla-mercury")]
#[async_trait]
impl ClaRuntimeHandle for MercuryRuntimeHandle {
    async fn open_window(
        &self,
        peer: Option<String>,
        duration: Duration,
        until_drained: bool,
    ) -> Result<(), String> {
        let target = peer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.default_peer.clone())
            .ok_or_else(|| {
                "Target peer callsign is required to open a Mercury ARQ window".to_string()
            })?;

        let cla = self.cla.clone();
        let mgr = self.cla_manager.clone();
        let cla_name = self.cla_name.clone();
        let grace_period = self.grace_period;
        mgr.set_cla_state(
            &cla_name,
            ClaOperationalState::Connecting,
            Some(target.clone()),
            None,
        )
        .await;

        tokio::spawn(async move {
            let (connected, last_err) = match retry_until_deadline(
                &mgr,
                &cla_name,
                &target,
                duration,
                "Mercury ARQ connect to",
                || {
                    let cla = cla.clone();
                    let target = target.clone();
                    async move {
                        cla.connect_peer(&target, None)
                            .await
                            .map_err(|e| e.to_string())
                    }
                },
            )
            .await
            {
                RetryOutcome::Done(()) => (true, None),
                RetryOutcome::Silenced => return,
                RetryOutcome::TimedOut(err) => (false, err),
            };

            if connected {
                if mgr.is_cla_or_peer_silenced(&cla_name, Some(&target)).await {
                    let _ = cla.disconnect().await;
                    return;
                }
                mgr.set_cla_state(
                    &cla_name,
                    ClaOperationalState::Connected,
                    Some(target.clone()),
                    None,
                )
                .await;
                mgr.push_console(
                    &cla_name,
                    "TNC",
                    format!("Mercury ARQ connected to {target}"),
                )
                .await;

                let started_at = tokio::time::Instant::now();
                let mut last_activity_at = started_at;
                let init_snap = cla.telemetry_snapshot().await;
                let mut prev_tx = init_snap.tx_frames;
                let mut prev_rx = init_snap.rx_frames;
                let mut prev_acks = init_snap.cscl_acks_rx;
                const DRAIN_QUIET_WINDOW: Duration = Duration::from_secs(15);

                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if !cla.is_connected().await
                        || mgr.is_cla_or_peer_silenced(&cla_name, Some(&target)).await
                    {
                        break;
                    }
                    let now = tokio::time::Instant::now();
                    let snap = cla.telemetry_snapshot().await;
                    let busy = snap.has_pending_transfers
                        || snap.ptt_tx
                        || snap.buffer_bytes.unwrap_or(0) > 0;
                    if busy
                        || snap.tx_frames != prev_tx
                        || snap.rx_frames != prev_rx
                        || snap.cscl_acks_rx != prev_acks
                    {
                        prev_tx = snap.tx_frames;
                        prev_rx = snap.rx_frames;
                        prev_acks = snap.cscl_acks_rx;
                        last_activity_at = now;
                    }

                    if until_drained {
                        if started_at.elapsed() >= duration
                            || (started_at.elapsed() >= DRAIN_QUIET_WINDOW
                                && !busy
                                && last_activity_at.elapsed() >= DRAIN_QUIET_WINDOW)
                        {
                            break;
                        }
                    } else if started_at.elapsed() >= duration
                        && (!busy || started_at.elapsed() >= duration + grace_period)
                    {
                        break;
                    }
                }

                if cla.is_connected().await {
                    let _ = cla.disconnect().await;
                }
                if !mgr.is_cla_or_peer_silenced(&cla_name, None).await {
                    mgr.set_cla_state(&cla_name, ClaOperationalState::IdleManual, None, None)
                        .await;
                }
            } else if !mgr.is_cla_or_peer_silenced(&cla_name, None).await {
                mgr.set_cla_state(&cla_name, ClaOperationalState::IdleManual, None, last_err)
                    .await;
            }
        });
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        self.cla.abort().await.map_err(|e| e.to_string())
    }

    async fn pause(&self) -> Result<(), String> {
        self.cla.pause().await.map_err(|e| e.to_string())
    }

    async fn resume(&self) -> Result<(), String> {
        self.cla.resume().await.map_err(|e| e.to_string())
    }

    async fn send_raw_command(&self, cmd: &str) -> Result<(), String> {
        self.cla
            .send_raw_command(cmd)
            .await
            .map_err(|e| e.to_string())
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.cla.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.tnc_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "mercury-arq".to_string(),
            snr_db: s.snr_db,
            bandwidth_hz: None,
            phy_rate_bps: s.phy_rate_bps,
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            retries: s.retries,
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        let endpoint: Arc<dyn dtnpm_core::coordinator::ContactExecutionEndpoint> = self.cla.clone();
        self.cla_manager
            .unregister_contact_endpoint(&endpoint)
            .await;
        self.cla.unregister().await;
    }
}

/// Runtime handle for `LtpCla`.
#[cfg(feature = "cla-ltp")]
pub struct LtpRuntimeHandle(pub Arc<dtnpm_cla_ltp_kiss::LtpCla>);

#[cfg(feature = "cla-ltp")]
#[async_trait]
impl ClaRuntimeHandle for LtpRuntimeHandle {
    async fn open_window(
        &self,
        _peer: Option<String>,
        _duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        let s = self.0.telemetry_snapshot().await;
        if !s.transport_connected {
            return Err(s
                .last_error
                .unwrap_or_else(|| "LTP transport is not connected".to_string()));
        }
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        self.0.abort_active_sessions().await
    }

    async fn pause(&self) -> Result<(), String> {
        self.0.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        self.0.resume().await
    }

    async fn apply_kiss_hardware(&self, req: KissHardwareRequest) -> Result<(), String> {
        self.0.apply_kiss_hardware(req).await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.0.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.transport_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "ltp".to_string(),
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            retries: s.rtx_count as u32,
            ltp_turnaround: s.turnaround,
            kiss_hw: Some(s.kiss_hw),
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.0.unregister().await;
    }
}

/// Runtime handle for `HqfbpCla`.
#[cfg(feature = "cla-hqfbp")]
pub struct HqfbpRuntimeHandle(pub Arc<dtnpm_cla_hqfbp_kiss::HqfbpCla>);

#[cfg(feature = "cla-hqfbp")]
#[async_trait]
impl ClaRuntimeHandle for HqfbpRuntimeHandle {
    async fn open_window(
        &self,
        _peer: Option<String>,
        _duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        let s = self.0.telemetry_snapshot().await;
        if !s.transport_connected {
            return Err(s
                .last_error
                .unwrap_or_else(|| "HQFBP transport is not connected".to_string()));
        }
        Ok(())
    }

    async fn abort(&self) -> Result<(), String> {
        self.0.abort_burst().await
    }

    async fn pause(&self) -> Result<(), String> {
        self.0.pause().await
    }

    async fn resume(&self) -> Result<(), String> {
        self.0.resume().await
    }

    async fn apply_kiss_hardware(&self, req: KissHardwareRequest) -> Result<(), String> {
        self.0.apply_kiss_hardware(req).await
    }

    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        let s = self.0.telemetry_snapshot().await;
        TncTelemetryDto {
            online: s.transport_connected,
            sampled_at_ms: Some(s.updated_at_ms),
            protocol: "hqfbp".to_string(),
            tx_frames: s.tx_frames,
            rx_frames: s.rx_frames,
            hqfbp_burst: s.fec_burst,
            kiss_hw: Some(s.kiss_hw),
            last_error: s.last_error,
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.0.unregister().await;
    }
}

/// Runtime handle for `file-cla` instances supporting clean `unregister()` and path registry release.
#[cfg(feature = "cla-file")]
pub(crate) struct FileClaRuntimeHandle {
    pub(crate) cla_name: String,
    pub(crate) cla: Arc<hardy_file_cla::Cla>,
    pub(crate) registry: Arc<tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>>,
}

#[cfg(feature = "cla-file")]
#[async_trait]
impl ClaRuntimeHandle for FileClaRuntimeHandle {
    async fn open_window(
        &self,
        _peer: Option<String>,
        _duration: Duration,
        _until_drained: bool,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: true,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: "file-cla".to_string(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cla.unregister().await;
        self.registry.lock().await.release(&self.cla_name);
    }
}

/// Generic runtime handle for custom `ClaType::Other` CLAs.
pub struct GenericClaRuntimeHandle {
    pub protocol: String,
    pub cla: Arc<dyn Cla>,
}

#[async_trait]
impl ClaRuntimeHandle for GenericClaRuntimeHandle {
    async fn snapshot_tnc(&self) -> TncTelemetryDto {
        TncTelemetryDto {
            online: true,
            sampled_at_ms: Some(now_epoch_ms()),
            protocol: self.protocol.clone(),
            ..Default::default()
        }
    }

    async fn shutdown_and_unregister(&self) {
        self.cla.on_unregister().await;
    }
}

/// Observer forwarding in-flight bundle transfer progress to `ClaManager`
/// while delegating peer events to an optional downstream observer (e.g. Rego routing).
pub struct ClaProgressObserver {
    cla_manager: ClaManager,
    inner: Option<Arc<dyn PeerObserver>>,
}

impl ClaProgressObserver {
    #[must_use]
    pub fn new(cla_manager: ClaManager, inner: Option<Arc<dyn PeerObserver>>) -> Self {
        Self { cla_manager, inner }
    }
}

impl PeerObserver for ClaProgressObserver {
    fn on_cla_registered(&self, cla_name: &str, cla_type: &str, aliases: &[String]) {
        if let Some(ref inner) = self.inner {
            inner.on_cla_registered(cla_name, cla_type, aliases);
        }
    }

    fn on_peer_up(&self, cla_name: &str, cla_type: &str, addr: &ClaAddress, node_ids: &[NodeId]) {
        if let Some(ref inner) = self.inner {
            inner.on_peer_up(cla_name, cla_type, addr, node_ids);
        }
        let source = if cla_type.eq_ignore_ascii_case("tcpclv4") {
            dtnpm_core::heard_store::HeardSource::Connected
        } else {
            dtnpm_core::heard_store::HeardSource::Session
        };
        let callsign = node_ids
            .iter()
            .find_map(|n| match n {
                NodeId::Dtn(d) => Some(d.node_name.to_ascii_uppercase()),
                _ => None,
            })
            .or_else(|| match addr {
                ClaAddress::Private(bytes) => std::str::from_utf8(bytes)
                    .ok()
                    .map(|s| s.trim().to_ascii_uppercase())
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 16
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    }),
                _ => None,
            })
            .or_else(|| node_ids.first().map(ToString::to_string));
        if let Some(call) = callsign {
            let mut obs =
                dtnpm_core::heard_store::HeardObservation::new(call, cla_name, cla_type, source);
            obs.node_id = node_ids.first().map(ToString::to_string);
            // Peer session establishment via ClaObserver does not imply cryptographic authentication.
            obs.verified = false;
            let mgr = self.cla_manager.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    mgr.record_heard(obs).await;
                });
            }
        }
    }

    fn on_peer_down(&self, cla_name: &str, addr: &ClaAddress) {
        if let Some(ref inner) = self.inner {
            inner.on_peer_down(cla_name, addr);
        }
    }

    fn on_transfer_completed(&self, bundle_id: &Id) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_completed(bundle_id);
        }
    }

    fn on_transfer_progress(
        &self,
        cla_name: &str,
        bundle_id: &Id,
        sent_bytes: u64,
        total_len: u64,
    ) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_progress(cla_name, bundle_id, sent_bytes, total_len);
        }
        let progress_pct = sent_bytes
            .saturating_mul(100)
            .checked_div(total_len)
            .unwrap_or(100)
            .min(100) as u8;
        let bundle_id_str = bundle_id.to_string();
        self.cla_manager.update_in_flight_sync(
            cla_name,
            Some(InFlightTransferDto {
                bundle_id: bundle_id_str.clone(),
                display_name: bundle_id_str,
                sent_bytes,
                total_bytes: total_len,
                progress_pct,
            }),
        );
    }

    fn on_transfer_finished(&self, cla_name: &str, bundle_id: &Id) {
        if let Some(ref inner) = self.inner {
            inner.on_transfer_finished(cla_name, bundle_id);
        }
        self.cla_manager.update_in_flight_sync(cla_name, None);
    }
}

fn spawn_cat_poller(
    cla_name: String,
    addr: std::net::SocketAddr,
    poll_interval: Duration,
    global_cancel: CancellationToken,
    mut per_cla_cancel: watch::Receiver<bool>,
    cla_manager: ClaManager,
    cat_supervisor: Option<Arc<ModemProcessSupervisor>>,
) -> watch::Receiver<CatTelemetrySnapshot> {
    let (tx, rx) = watch::channel(CatTelemetrySnapshot {
        configured: true,
        ..Default::default()
    });
    tokio::spawn(async move {
        let base_interval = poll_interval.max(Duration::from_millis(250));
        let mut client = RigctldClient::new(addr);
        let mut last_online = None;
        let mut last_launch_err: Option<String> = None;
        let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
            Duration::from_secs(2),
            Duration::from_secs(10),
            None,
        ));
        let mut next_delay = Duration::ZERO;
        loop {
            tokio::select! {
                _ = global_cancel.cancelled() => break,
                res = per_cla_cancel.changed() => {
                    if res.is_err() || *per_cla_cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(next_delay) => {
                    let mut snap = client.poll(now_epoch_ms()).await;
                    if !snap.online
                        && let Some(ref sup) = cat_supervisor
                    {
                        match sup.ensure_running().await {
                            Ok(Some(_)) => {
                                last_launch_err = None;
                                // Give newly launched rigctld a moment to bind its TCP socket, then re-poll once.
                                tokio::time::sleep(Duration::from_millis(300)).await;
                                snap = client.poll(now_epoch_ms()).await;
                            }
                            Ok(None) => {
                                last_launch_err = None;
                            }
                            Err(e) => {
                                if last_launch_err.as_deref() != Some(e.as_str()) {
                                    last_launch_err = Some(e.clone());
                                    cla_manager
                                        .push_console(
                                            &cla_name,
                                            "CAT",
                                            format!("rigctld auto-launch failed: {e}"),
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                    if snap.online {
                        last_launch_err = None;
                        backoff.reset();
                        next_delay = base_interval;
                    } else {
                        next_delay = backoff.next_delay().unwrap_or(Duration::from_secs(10));
                    }
                    if last_online != Some(snap.online) {
                        last_online = Some(snap.online);
                        if let Some(rx_err) = snap.error.as_deref() {
                            cla_manager.push_console(&cla_name, "CAT", format!("rigctld {addr}: {rx_err}")).await;
                        } else if snap.online {
                            cla_manager.push_console(&cla_name, "CAT", format!("rigctld {addr} online")).await;
                        }
                    }
                    if tx.send(snap).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

struct AuxInitResult {
    modem_supervisor: Option<Arc<ModemProcessSupervisor>>,
    cat_supervisor: Option<Arc<ModemProcessSupervisor>>,
    cat_rx: Option<watch::Receiver<CatTelemetrySnapshot>>,
    initial_error: Option<String>,
}

async fn init_cla_aux_supervisors(
    cfg: &ClaConfig,
    console: Arc<dtnpm_core::cla_supervisor::ClaConsoleBuffer>,
    global_cancel: CancellationToken,
    cancel_rx: watch::Receiver<bool>,
    cla_manager: &ClaManager,
    register_local_trusted: bool,
) -> AuxInitResult {
    let policy = cla_manager.process_policy().await;
    let mut initial_error = None;

    let modem_supervisor = if let Some(ref modem_cfg) = cfg.modem_process
        && modem_cfg.enabled
    {
        let source = if register_local_trusted {
            cla_manager.register_local_trusted_process(modem_cfg).await;
            ConfigTrustSource::LocalFile
        } else if cla_manager.is_local_trusted_process(modem_cfg).await {
            ConfigTrustSource::LocalFile
        } else {
            ConfigTrustSource::WebApi
        };
        let start_aux_now = cfg.enabled && !cfg.is_scheduled_or_oneshot();
        let sup = Arc::new(ModemProcessSupervisor::with_options(
            cfg.name.clone(),
            modem_cfg.clone(),
            console.clone(),
            policy,
            source,
            cla_control_probe_addr(cfg),
            "MODEM",
        ));
        if start_aux_now && let Err(e) = sup.ensure_running().await {
            warn!(cla = %cfg.name, "Failed to start managed modem process: {e}");
            initial_error = Some(e);
        }
        Some(sup)
    } else {
        None
    };

    let (cat_supervisor, cat_rx) = if let Some(ref cat_cfg) = cfg.cat_control
        && cat_cfg.enabled
    {
        let cat_sup = if let Some(ref proc_cfg) = cat_cfg.process
            && proc_cfg.enabled
        {
            let source = if register_local_trusted {
                cla_manager.register_local_trusted_process(proc_cfg).await;
                ConfigTrustSource::LocalFile
            } else if cla_manager.is_local_trusted_process(proc_cfg).await {
                ConfigTrustSource::LocalFile
            } else {
                ConfigTrustSource::WebApi
            };
            let sup = cla_manager
                .acquire_cat_supervisor(
                    &cfg.name,
                    cat_cfg.rigctld_addr,
                    proc_cfg.clone(),
                    console.clone(),
                    source,
                )
                .await;
            if cfg.enabled
                && !cfg.is_scheduled_or_oneshot()
                && let Err(e) = sup.ensure_running().await
            {
                warn!(cla = %cfg.name, "Failed to start managed rigctld process: {e}");
                console
                    .push(&cfg.name, "CAT", format!("rigctld auto-launch failed: {e}"))
                    .await;
                if initial_error.is_none() {
                    initial_error = Some(e);
                }
            }
            Some(sup)
        } else {
            None
        };

        let rx = spawn_cat_poller(
            cfg.name.clone(),
            cat_cfg.rigctld_addr,
            cat_cfg.poll_interval,
            global_cancel,
            cancel_rx,
            cla_manager.clone(),
            cat_sup.clone(),
        );
        (cat_sup, Some(rx))
    } else {
        (None, None)
    };

    AuxInitResult {
        modem_supervisor,
        cat_supervisor,
        cat_rx,
        initial_error,
    }
}

/// Attaches managed modem process supervision and `rigctld` CAT polling tasks to a `ManagedClaEntry`.
pub async fn attach_cla_aux_tasks(
    cfg: &ClaConfig,
    entry: &mut ManagedClaEntry,
    tasks: &TaskPool,
    cla_manager: &ClaManager,
    cancel_rx: watch::Receiver<bool>,
) {
    let aux = init_cla_aux_supervisors(
        cfg,
        entry.console.clone(),
        tasks.cancel_token().clone(),
        cancel_rx,
        cla_manager,
        true,
    )
    .await;

    if let Some(err) = aux.initial_error {
        entry.state = ClaOperationalState::Error;
        entry.error_detail = Some(err);
    } else if !cfg.enabled {
        entry.state = ClaOperationalState::Disabled;
    } else if aux.modem_supervisor.is_some() {
        entry.state = if cfg.is_scheduled_or_oneshot() {
            ClaOperationalState::IdleScheduled
        } else {
            ClaOperationalState::IdleManual
        };
    }
    entry.modem_supervisor = aux.modem_supervisor;
    entry.cat_supervisor = aux.cat_supervisor;
    entry.cat_rx = aux.cat_rx;
}

/// Spawns a `ContactCoordinator` whose cancellation token is linked to both global
/// station shutdown and the per-CLA `watch::Receiver<bool>` cancellation signal.
pub(crate) fn spawn_linked_coordinator(
    coord: ContactCoordinator,
    global_cancel: CancellationToken,
    mut per_cla_cancel: watch::Receiver<bool>,
) {
    let coord_cancel = CancellationToken::new();
    let coord_cancel_child = coord_cancel.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = global_cancel.cancelled() => coord_cancel_child.cancel(),
            res = per_cla_cancel.changed() => {
                if res.is_err() || *per_cla_cancel.borrow() {
                    coord_cancel_child.cancel();
                }
            }
        }
    });
    coord.spawn(coord_cancel);
}

pub(crate) fn parse_schedule_config(
    sched: &ScheduleConfig,
) -> Option<(ContactSchedule, Option<u32>)> {
    match sched {
        ScheduleConfig::Recurring {
            cron,
            duration,
            max_retries,
        } => dtnpm_core::coordinator::cron::CronExpr::parse(cron)
            .ok()
            .map(|cron_expr| {
                (
                    ContactSchedule::Recurring {
                        cron: cron_expr,
                        duration: *duration,
                    },
                    *max_retries,
                )
            }),
        ScheduleConfig::OneShot {
            start,
            end,
            max_retries,
        } => {
            let start_dt = start.as_ref().and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            });
            let end_dt = end.as_ref().and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            });
            Some((
                ContactSchedule::OneShot {
                    start: start_dt,
                    end: end_dt,
                },
                *max_retries,
            ))
        }
    }
}

#[cfg(feature = "cla-mercury")]
fn build_mercury_targets(
    mercury_cfg: &dtnpm_core::config::cla::MercuryArqHamConfig,
    cla_max_retries: Option<u32>,
) -> Vec<ContactTarget> {
    let mut targets = Vec::new();
    for p in &mercury_cfg.peers {
        if let Some(ref sched) = p.schedule
            && let Some((schedule, sched_retries)) = parse_schedule_config(sched)
        {
            let peer_node = p.effective_node_id().parse().ok();
            let max_retries = p.max_retries.or(sched_retries).or(cla_max_retries);
            targets.push(ContactTarget {
                callsign: p.callsign.clone(),
                node_id: peer_node,
                schedule,
                grace_period: mercury_cfg.grace_period.unwrap_or(Duration::from_secs(30)),
                backoff: BackoffConfig::with_bounds(
                    Duration::from_secs(2),
                    Duration::from_secs(60),
                    max_retries,
                ),
            });
        }
    }
    targets
}

/// Dynamic CLA engine factory used by `ClaManager` for hot-creating/updating CLAs via WebUI/API.
pub struct HamClaEngineFactory {
    bpa: Arc<OnceCell<Arc<Bpa>>>,
    cla_manager: ClaManager,
    global_cancel: CancellationToken,
    #[cfg(feature = "cla-file")]
    file_cla_registry: Arc<tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>>,
    #[cfg(feature = "mod-rego-routing")]
    rego_engine: Option<Arc<dtnpm_mod_rego_routing::RegoRoutingEngine>>,
}

impl HamClaEngineFactory {
    #[must_use]
    pub(crate) fn new(
        cla_manager: ClaManager,
        global_cancel: CancellationToken,
        #[cfg(feature = "cla-file")] file_cla_registry: Arc<
            tokio::sync::Mutex<crate::file_cla::FileClaPathRegistry>,
        >,
        #[cfg(feature = "mod-rego-routing")] rego_engine: Option<
            Arc<dtnpm_mod_rego_routing::RegoRoutingEngine>,
        >,
    ) -> Self {
        Self {
            bpa: Arc::new(OnceCell::new()),
            cla_manager,
            global_cancel,
            #[cfg(feature = "cla-file")]
            file_cla_registry,
            #[cfg(feature = "mod-rego-routing")]
            rego_engine,
        }
    }

    /// Sets the `Arc<Bpa>` once `BpaBuilder::build()` completes.
    pub fn set_bpa(&self, bpa: Arc<Bpa>) {
        let _ = self.bpa.set(bpa);
    }
}

#[async_trait]
impl ClaEngineFactory for HamClaEngineFactory {
    async fn build_and_register(
        &self,
        cfg: &ClaConfig,
        root_callsign: Option<&str>,
    ) -> anyhow::Result<ClaBuiltRuntime> {
        let _ = root_callsign;
        let bpa = self
            .bpa
            .get()
            .ok_or_else(|| anyhow::anyhow!("BPA not initialized yet"))?
            .clone();

        let cla_aliases = cfg.effective_aliases();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut coordinator_cmd = None;
        let mut coordinator_cmds = Vec::new();
        let mut coordinator_status = None;
        let mut pending_tcp_connects: Vec<(Arc<hardy_tcpclv4::Tcpclv4>, std::net::SocketAddr)> =
            Vec::new();

        let (cla, init, cla_type_name, handle): (
            Arc<dyn Cla>,
            ClaInit,
            &'static str,
            Arc<dyn ClaRuntimeHandle>,
        ) = match &cfg.cla_type {
            ClaType::TcpClv4(tcp_cfg) => {
                let mut b = hardy_tcpclv4::Tcpclv4::builder();
                if let Some(ref listeners) = tcp_cfg.listeners {
                    for addr in listeners {
                        b = b.listen(*addr);
                    }
                } else if let Some(addr) = tcp_cfg.address {
                    b = b.listen(addr);
                } else {
                    b = b.listen_default();
                }
                if let Some(mru) = tcp_cfg.segment_mru {
                    b = b.segment_mru(mru);
                }
                if let Some(mru) = tcp_cfg.transfer_mru {
                    b = b.transfer_mru(mru);
                }
                let cla = Arc::new(b.build().context("Failed to build TCPCLv4 CLA")?);
                let init = cla.cla_init();
                let mut default_peers = Vec::new();
                if let Some(ref peers) = tcp_cfg.peers {
                    for peer_str in peers {
                        if let Ok(addrs) = peer_str.to_socket_addrs() {
                            for addr in addrs {
                                default_peers.push(addr);
                                self.cla_manager.register_tcp_peer(cla.clone(), addr).await;
                                if let Some(ref sched) = cfg.schedule
                                    && let Some((schedule, sched_retries)) =
                                        parse_schedule_config(sched)
                                {
                                    let endpoint = Arc::new(AuxProcessEndpointWrapper {
                                        inner: Arc::new(
                                            dtnpm_core::coordinator::endpoint::TcpclContactEndpoint::new(
                                                self.cla_manager.clone(),
                                                addr,
                                            ),
                                        ),
                                        cla_manager: self.cla_manager.clone(),
                                        cla_name: cfg.name.clone(),
                                    });
                                    let target = ContactTarget {
                                        callsign: addr.to_string(),
                                        node_id: None,
                                        schedule,
                                        grace_period: Duration::from_secs(30),
                                        backoff: BackoffConfig::with_bounds(
                                            Duration::from_secs(2),
                                            Duration::from_secs(60),
                                            sched_retries.or(cfg.max_retries),
                                        ),
                                    };
                                    let coord = ContactCoordinator::new(endpoint, vec![target]);
                                    let ctrl = coord.control_handle();
                                    coordinator_cmd = Some(ctrl.clone());
                                    coordinator_cmds.push(ctrl);
                                    coordinator_status = Some(coord.status_receiver());
                                    spawn_linked_coordinator(
                                        coord,
                                        self.global_cancel.clone(),
                                        cancel_rx.clone(),
                                    );
                                } else if cfg.enabled {
                                    pending_tcp_connects.push((cla.clone(), addr));
                                }
                            }
                        }
                    }
                }
                let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(TcpclRuntimeHandle {
                    cla: cla.clone(),
                    cla_manager: self.cla_manager.clone(),
                    cla_name: cfg.name.clone(),
                    default_peers,
                });
                (cla, init, "tcpclv4", handle)
            }
            #[cfg(feature = "cla-mercury")]
            ClaType::MercuryArq(mercury_cfg) => {
                let m_cfg = dtnpm_cla_mercury_arq::Config {
                    my_callsign: mercury_cfg
                        .my_callsign
                        .clone()
                        .unwrap_or_else(|| root_callsign.unwrap_or("N0CALL").to_string()),
                    require_callsign: false,
                    control_addr: mercury_cfg.control_addr,
                    data_addr: mercury_cfg.data_addr,
                    bandwidth: mercury_cfg.bandwidth,
                    connect_timeout: mercury_cfg.connect_timeout,
                    grace_period: mercury_cfg.grace_period,
                    disconnect_timeout: dtnpm_cla_mercury_arq::Config::default().disconnect_timeout,
                    idle_timeout: mercury_cfg.idle_timeout,
                    peers: mercury_cfg
                        .peers
                        .iter()
                        .map(|p| dtnpm_cla_mercury_arq::PeerEntry {
                            callsign: p.callsign.clone(),
                            node_id: p.effective_node_id().parse().ok(),
                        })
                        .collect(),
                    cscl: Default::default(),
                    monitor_beacons: mercury_cfg.monitor_beacons,
                };
                let cla = Arc::new(dtnpm_cla_mercury_arq::MercuryCla::new(m_cfg));
                if !cfg.enabled {
                    cla.set_initial_paused(true);
                }
                let init = cla.cla_init();
                for p in &mercury_cfg.peers {
                    let peer_node = p.effective_node_id().parse().ok();
                    self.cla_manager
                        .register_contact_peer(p.callsign.clone(), peer_node, cla.clone())
                        .await;
                }
                let targets = build_mercury_targets(mercury_cfg, cfg.max_retries);
                if !targets.is_empty() {
                    let endpoint = Arc::new(AuxProcessEndpointWrapper {
                        inner: cla.clone(),
                        cla_manager: self.cla_manager.clone(),
                        cla_name: cfg.name.clone(),
                    });
                    let coord = ContactCoordinator::new(endpoint, targets);
                    let ctrl = coord.control_handle();
                    coordinator_cmd = Some(ctrl.clone());
                    coordinator_cmds.push(ctrl);
                    coordinator_status = Some(coord.status_receiver());
                    spawn_linked_coordinator(coord, self.global_cancel.clone(), cancel_rx.clone());
                }
                let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(MercuryRuntimeHandle {
                    cla: cla.clone(),
                    cla_manager: self.cla_manager.clone(),
                    cla_name: cfg.name.clone(),
                    default_peer: mercury_cfg.peers.first().map(|p| p.callsign.clone()),
                    grace_period: mercury_cfg.grace_period.unwrap_or(Duration::from_secs(30)),
                });
                spawn_mercury_telemetry_bridge(
                    cla.clone(),
                    self.cla_manager.clone(),
                    cfg.name.clone(),
                );
                (cla, init, "mercury-arq", handle)
            }
            #[cfg(not(feature = "cla-mercury"))]
            ClaType::MercuryArq(_) => {
                anyhow::bail!("Mercury ARQ CLA support is not enabled in this build profile");
            }
            ClaType::Other { cla_type, .. } => {
                let norm = cla_type.trim().to_ascii_lowercase();
                match norm.as_str() {
                    #[cfg(feature = "cla-ltp")]
                    "ltp" => {
                        let ltp_cfg = cfg
                            .cla_type
                            .parse_as::<dtnpm_cla_ltp_kiss::Config>("ltp")
                            .context("Failed to parse LTP CLA configuration")?
                            .ok_or_else(|| anyhow::anyhow!("CLA '{}' type mismatch", cfg.name))?;
                        let cla = Arc::new(dtnpm_cla_ltp_kiss::LtpCla::new(ltp_cfg));
                        if !cfg.enabled {
                            cla.set_initial_paused(true);
                        }
                        let init = cla.cla_init();
                        let handle: Arc<dyn ClaRuntimeHandle> =
                            Arc::new(LtpRuntimeHandle(cla.clone()));
                        (cla, init, "ltp", handle)
                    }
                    #[cfg(feature = "cla-hqfbp")]
                    "hqfbp" => {
                        let mut hqfbp_cfg = cfg
                            .cla_type
                            .parse_as::<dtnpm_cla_hqfbp_kiss::Config>("hqfbp")
                            .context("Failed to parse HQFBP CLA configuration")?
                            .ok_or_else(|| anyhow::anyhow!("CLA '{}' type mismatch", cfg.name))?;
                        if hqfbp_cfg.callsign.is_none() {
                            hqfbp_cfg.callsign = root_callsign.map(str::to_string);
                        }
                        let cla = Arc::new(dtnpm_cla_hqfbp_kiss::HqfbpCla::new(hqfbp_cfg));
                        if !cfg.enabled {
                            cla.set_initial_paused(true);
                        }
                        let init = cla.cla_init();
                        let handle: Arc<dyn ClaRuntimeHandle> =
                            Arc::new(HqfbpRuntimeHandle(cla.clone()));
                        (cla, init, "hqfbp", handle)
                    }
                    #[cfg(feature = "cla-file")]
                    "file-cla" | "file" => {
                        let (cla, init) = {
                            let mut reg = self.file_cla_registry.lock().await;
                            crate::file_cla::init_file_cla(cfg, &mut reg)?
                        };
                        let handle: Arc<dyn ClaRuntimeHandle> = Arc::new(FileClaRuntimeHandle {
                            cla_name: cfg.name.clone(),
                            cla: cla.clone(),
                            registry: self.file_cla_registry.clone(),
                        });
                        let cla_dyn: Arc<dyn Cla> = cla;
                        (cla_dyn, init, "file-cla", handle)
                    }
                    other => {
                        anyhow::bail!("Hot-registration of CLA type '{other}' is not supported");
                    }
                }
            }
        };

        #[cfg(feature = "mod-rego-routing")]
        let inner_observer: Option<Arc<dyn PeerObserver>> =
            self.rego_engine.clone().map(|e| e as Arc<dyn PeerObserver>);
        #[cfg(not(feature = "mod-rego-routing"))]
        let inner_observer: Option<Arc<dyn PeerObserver>> = None;

        let observer: Arc<dyn PeerObserver> = Arc::new(ClaProgressObserver::new(
            self.cla_manager.clone(),
            inner_observer,
        ));
        let gate = if cfg.enabled {
            ClaLifecycleGate::new()
        } else {
            ClaLifecycleGate::new_silenced()
        };
        let reg_cla = ObservedCla::wrap_with_gate(
            cfg.name.clone(),
            cla_type_name,
            cla_aliases,
            cla,
            observer,
            gate.clone(),
        );

        if let Err(e) = bpa
            .register_cla(cfg.name.clone(), reg_cla.clone(), None, init)
            .await
        {
            handle.shutdown_and_unregister().await;
            anyhow::bail!("Failed to register CLA '{}' on BPA: {e}", cfg.name);
        }

        if !cfg.enabled {
            for tx in &coordinator_cmds {
                let _ = tx
                    .send(dtnpm_core::coordinator::CoordinatorCommand::Disable)
                    .await;
            }
            let _ = handle.disable().await;
        }

        for (tcp_cla, peer_addr) in pending_tcp_connects {
            let mgr = self.cla_manager.clone();
            let cla_name_owned = cfg.name.clone();
            let global_cancel = self.global_cancel.clone();
            let mut per_cla_rx = cancel_rx.clone();
            let max_retries = cfg.max_retries;
            tokio::spawn(async move {
                let mut backoff = ExponentialBackoff::new(BackoffConfig::with_bounds(
                    Duration::from_secs(1),
                    Duration::from_secs(60),
                    max_retries,
                ));
                loop {
                    if mgr
                        .is_cla_or_peer_silenced(&cla_name_owned, Some(&peer_addr.to_string()))
                        .await
                    {
                        backoff.reset();
                        break;
                    }
                    tokio::select! {
                        _ = global_cancel.cancelled() => break,
                        res = per_cla_rx.changed() => {
                            let _ = res;
                            break;
                        }
                        res = mgr.connect_tcp_peer(&tcp_cla, peer_addr) => {
                            match res {
                                Ok(_) => {
                                    backoff.reset();
                                    break;
                                }
                                Err(e) => {
                                    warn!("Hot-registered TCPCLv4 connect to {peer_addr} failed: {e}");
                                    let Some(delay) = backoff.next_delay() else {
                                        break;
                                    };
                                    tokio::select! {
                                        _ = global_cancel.cancelled() => break,
                                        _ = tokio::time::sleep(delay) => {}
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }

        let console = self
            .cla_manager
            .console_buffer(&cfg.name)
            .await
            .unwrap_or_else(|| Arc::new(dtnpm_core::cla_supervisor::ClaConsoleBuffer::new()));

        let aux = init_cla_aux_supervisors(
            cfg,
            console,
            self.global_cancel.clone(),
            cancel_rx,
            &self.cla_manager,
            false,
        )
        .await;

        info!("Hot-registered CLA '{}' with Hardy BPA", cfg.name);
        Ok(ClaBuiltRuntime {
            cla: reg_cla,
            init,
            runtime_handle: handle,
            coordinator_cmd,
            coordinator_cmds,
            coordinator_status,
            modem_supervisor: aux.modem_supervisor,
            cat_supervisor: aux.cat_supervisor,
            cat_rx: aux.cat_rx,
            cancel_tx: Some(cancel_tx),
            lifecycle_gate: Some(gate),
            initial_error: aux.initial_error,
        })
    }
}
