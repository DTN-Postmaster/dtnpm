//! DTN Postmaster Echo Service with automatic traceback return-path routing.
//!
//! Mirrors `draft-taylor-dtn-echo-service` behavior while deriving a reversed
//! strict APRS `TrajectoryControl` (Block Type 200) from incoming TREB (Block
//! Type 201), completed APRS hops, or Previous Node (Block Type 6) so echo
//! replies traverse the exact reverse path even on route-free networks.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dtnpm_core::bounded::BoundedVecDeque;
use dtnpm_core::mesh_blocks::{apply_reply_routing, derive_reply_routing};
use hardy_async::sync::spin::Once;
use hardy_bpa::{
    async_trait,
    services::{Service, ServiceSink, StatusNotify},
    stream::{Receiver, Segment, buffer_stream},
};
use hardy_bpv7::{
    builder::Builder,
    bundle::{Flags, Id},
    creation_timestamp::CreationTimestamp,
    eid::{Eid, NodeId},
    parse::{Parsed, parse},
    status_report::ReasonCode,
};
use tracing::{debug, warn};

/// Default maximum incoming bundle size accepted by [`DtnpmEchoService`] before buffering (64 KiB).
pub const DEFAULT_MAX_ECHO_BYTES: u64 = 64 * 1024;
const MIN_ECHO_LIFETIME: Duration = Duration::from_secs(60);
const MAX_ECHO_LIFETIME: Duration = Duration::from_secs(3600);
const MAX_RATE_LIMIT_ENTRIES: usize = 4096;
const DEFAULT_PER_NODE_MAX_REPLIES_PER_MIN: usize = 30;
const DEFAULT_GLOBAL_MAX_REPLIES_PER_MIN: usize = 120;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

struct RateLimiterState {
    per_node: HashMap<String, BoundedVecDeque<Instant>>,
    per_node_limit: usize,
    global_recent: BoundedVecDeque<Instant>,
}

/// Built-in DTN Postmaster echo service supporting automatic traceback replies.
pub struct DtnpmEchoService {
    local_eid: Once<Eid>,
    sink: Once<Box<dyn ServiceSink>>,
    max_bytes: u64,
    rate_limit: Mutex<RateLimiterState>,
}

impl Default for DtnpmEchoService {
    fn default() -> Self {
        Self::new()
    }
}

impl DtnpmEchoService {
    /// Creates a new [`DtnpmEchoService`] with default size and rate-limit bounds.
    #[must_use]
    pub fn new() -> Self {
        Self {
            local_eid: Once::new(),
            sink: Once::new(),
            max_bytes: DEFAULT_MAX_ECHO_BYTES,
            rate_limit: Mutex::new(RateLimiterState {
                per_node: HashMap::new(),
                per_node_limit: DEFAULT_PER_NODE_MAX_REPLIES_PER_MIN,
                global_recent: BoundedVecDeque::new(DEFAULT_GLOBAL_MAX_REPLIES_PER_MIN),
            }),
        }
    }

    /// Configures the maximum incoming bundle size (in bytes) accepted before buffering.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Configures per-node and global reply rate limits per 60-second sliding window.
    #[must_use]
    pub fn with_rate_limits(mut self, per_node_per_min: usize, global_per_min: usize) -> Self {
        self.rate_limit = Mutex::new(RateLimiterState {
            per_node: HashMap::new(),
            per_node_limit: per_node_per_min,
            global_recent: BoundedVecDeque::new(global_per_min),
        });
        self
    }

    fn check_and_record_rate_limit(&self, node_key: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.rate_limit.lock().unwrap_or_else(|e| e.into_inner());

        while let Some(&front) = guard.global_recent.iter().next() {
            if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
                guard.global_recent.pop_front();
            } else {
                break;
            }
        }
        if guard.global_recent.capacity() == 0
            || guard.global_recent.len() >= guard.global_recent.capacity()
        {
            return false;
        }

        let per_node_limit = guard.per_node_limit;
        if per_node_limit == 0 {
            return false;
        }

        if !guard.per_node.contains_key(node_key) && guard.per_node.len() >= MAX_RATE_LIMIT_ENTRIES
        {
            guard.per_node.retain(|_, deque| {
                while let Some(&front) = deque.iter().next() {
                    if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
                        deque.pop_front();
                    } else {
                        break;
                    }
                }
                !deque.is_empty()
            });
            if guard.per_node.len() >= MAX_RATE_LIMIT_ENTRIES
                && let Some(oldest_key) = guard
                    .per_node
                    .iter()
                    .min_by_key(|(_, deque)| deque.iter().next_back().copied())
                    .map(|(k, _)| k.clone())
            {
                guard.per_node.remove(&oldest_key);
            }
        }

        let node_bucket = guard
            .per_node
            .entry(node_key.to_string())
            .or_insert_with(|| BoundedVecDeque::new(per_node_limit));
        while let Some(&front) = node_bucket.iter().next() {
            if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
                node_bucket.pop_front();
            } else {
                break;
            }
        }
        if node_bucket.len() >= node_bucket.capacity() {
            return false;
        }

        if !node_bucket.push_back_or_drop(now) {
            return false;
        }
        guard.global_recent.push_back_or_drop(now)
    }

    /// Unregisters the echo service from the BPA if registered.
    pub async fn unregister(&self) {
        if let Some(sink) = self.sink.get() {
            sink.unregister().await;
        }
    }

    fn build_response(&self, data: hardy_bpa::Bytes) -> Option<(Eid, Eid, Vec<u8>)> {
        if (data.len() as u64) > self.max_bytes {
            debug!(
                size = data.len(),
                max = self.max_bytes,
                "Not echoing oversized bundle"
            );
            return None;
        }

        let Parsed { data, bundle, .. } = parse(data)
            .inspect_err(|e| debug!("Failed to parse incoming bundle: {e:?}"))
            .ok()?;

        if bundle.primary.id.source.is_null() {
            debug!("Not echoing bundle from the null endpoint");
            return None;
        }
        if bundle.primary.flags.is_admin_record {
            debug!("Not echoing administrative record");
            return None;
        }

        let source_eid = self
            .local_eid
            .get()
            .cloned()
            .unwrap_or_else(|| bundle.primary.destination.clone());
        let dest_eid = bundle.primary.id.source.clone();

        if dest_eid == source_eid || is_echo_service_eid(&dest_eid) {
            debug!(
                source = %source_eid,
                destination = %dest_eid,
                "Not echoing bundle targeting self or an echo service"
            );
            return None;
        }

        let Some(payload) = bundle.blocks.get(&1).and_then(|block| block.payload(&data)) else {
            debug!("Incoming bundle has no payload block");
            return None;
        };

        let node_key = extract_node_eid_key(&dest_eid);
        if !self.check_and_record_rate_limit(&node_key) {
            debug!(node = %node_key, "Rate-limited echo request");
            return None;
        }

        debug!(
            source = %source_eid,
            destination = %dest_eid,
            "Received bundle, building echo response"
        );

        let clamped_lifetime = bundle
            .primary
            .lifetime
            .clamp(MIN_ECHO_LIFETIME, MAX_ECHO_LIFETIME);
        let safe_report_to = if requested_status_reports(&bundle.primary.flags)
            && same_node_id(&bundle.primary.report_to, &bundle.primary.id.source)
        {
            bundle.primary.report_to.clone()
        } else {
            Eid::Null
        };

        let mut builder = Builder::new(source_eid.clone(), dest_eid.clone())
            .with_lifetime(clamped_lifetime)
            .with_flags(response_flags(&bundle.primary.flags))
            .with_report_to(safe_report_to);

        let reply_routing = derive_reply_routing(&bundle, &data, &source_eid);
        if let Some(ref traj) = reply_routing.return_trajectory {
            debug!(
                hops = traj.path_elements.len(),
                destination = %dest_eid,
                "Attaching traceback return trajectory to echo response"
            );
        }
        builder = match apply_reply_routing(builder, &reply_routing) {
            Ok(b) => b,
            Err(e) => {
                warn!("Failed to attach reply routing to echo response: {e}");
                return None;
            }
        };

        let (_, response) = builder
            .with_payload(payload.into())
            .build(CreationTimestamp::now())
            .inspect_err(|e| debug!("Failed to build echo response: {e:?}"))
            .ok()?;

        Some((source_eid, dest_eid, response.into_vec()))
    }

    async fn echo(&self, data: hardy_bpa::Bytes) -> Result<(), hardy_bpa::Error> {
        let Some(sink) = self.sink.get() else {
            return Ok(());
        };
        let Some((source_eid, dest_eid, response)) = self.build_response(data) else {
            return Ok(());
        };

        debug!(
            source = %source_eid,
            destination = %dest_eid,
            "Sending echo response"
        );

        sink.send(&mut hardy_bpa::Bytes::from(response))
            .await
            .inspect_err(|e| {
                warn!("Failed to send echo response: {e:?}");
            })?;

        Ok(())
    }
}

#[async_trait]
impl Service for DtnpmEchoService {
    async fn on_register(&self, source: &Eid, sink: Box<dyn ServiceSink>) {
        self.local_eid.call_once(|| source.clone());
        self.sink.call_once(|| sink);
    }

    async fn on_unregister(&self) {}

    async fn on_status_notify(
        &self,
        _bundle_id: &Id,
        _from: &Eid,
        _kind: StatusNotify,
        _reason: ReasonCode,
        _timestamp: Option<time::OffsetDateTime>,
    ) {
    }

    async fn on_deliver(
        &self,
        _bundle_id: &Id,
        _expiry: time::OffsetDateTime,
        total_len: u64,
        stream: &mut dyn Receiver<Segment>,
    ) -> hardy_bpa::services::Result<()> {
        if total_len > self.max_bytes {
            warn!(
                size = total_len,
                max = self.max_bytes,
                "DtnpmEchoService: rejecting oversized echo bundle before buffering"
            );
            return Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: total_len,
                max: self.max_bytes,
            });
        }
        let data = buffer_stream(stream, total_len).await?;
        self.echo(data).await.map_err(Into::into)
    }
}

fn is_echo_service_eid(eid: &Eid) -> bool {
    match eid {
        Eid::Dtn { service_name, .. } => service_name
            .trim_start_matches('/')
            .split('/')
            .next()
            .is_some_and(|seg| seg.eq_ignore_ascii_case("echo")),
        Eid::Ipn { service_number, .. }
        | Eid::LegacyIpn { service_number, .. }
        | Eid::LocalNode(service_number) => *service_number == 7,
        Eid::Null | Eid::Unknown { .. } => false,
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

fn same_node_id(a: &Eid, b: &Eid) -> bool {
    match (eid_node_id(a), eid_node_id(b)) {
        (Some(na), Some(nb)) => !matches!(na, NodeId::LocalNode) && na == nb,
        _ => false,
    }
}

fn extract_node_eid_key(eid: &Eid) -> String {
    match eid {
        Eid::Dtn { node_name, .. } => {
            format!("dtn://{}/", node_name.node_name.to_ascii_lowercase())
        }
        Eid::Ipn { fqnn, .. } | Eid::LegacyIpn { fqnn, .. } => {
            format!("ipn:{}.{}.0", fqnn.allocator_id, fqnn.node_number)
        }
        other => other.to_string(),
    }
}

fn requested_status_reports(flags: &Flags) -> bool {
    flags.receipt_report_requested
        || flags.forward_report_requested
        || flags.delivery_report_requested
        || flags.delete_report_requested
}

fn response_flags(request: &Flags) -> Flags {
    let mut flags = Flags {
        do_not_fragment: request.do_not_fragment,
        ..Default::default()
    };
    if requested_status_reports(request) {
        flags.report_status_time = request.report_status_time;
        flags.receipt_report_requested = request.receipt_report_requested;
        flags.forward_report_requested = request.forward_report_requested;
        flags.delivery_report_requested = request.delivery_report_requested;
        flags.delete_report_requested = request.delete_report_requested;
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtnpm_core::mesh_blocks::{
        DEFAULT_BLOCK_TYPE_TREB, TrebData, TrebHopEntry, extract_routing_extensions,
        status_report_flags,
    };
    use hardy_bpv7::block;

    #[test]
    fn echo_response_reverses_treb_and_resets_reply_treb() {
        let src: Eid = "dtn://stata/dtnping-1".parse().expect("src");
        let dst: Eid = "dtn://statd/echo".parse().expect("dst");
        let treb = TrebData {
            hops: vec![
                TrebHopEntry {
                    node_eid: "dtn://stata/".to_string(),
                    arrival_time_ms: Some(1),
                    departure_time_ms: Some(2),
                    cla_info: None,
                },
                TrebHopEntry {
                    node_eid: "dtn://statb/".to_string(),
                    arrival_time_ms: Some(3),
                    departure_time_ms: Some(4),
                    cla_info: None,
                },
                TrebHopEntry {
                    node_eid: "dtn://statc/".to_string(),
                    arrival_time_ms: Some(5),
                    departure_time_ms: Some(6),
                    cla_info: None,
                },
            ],
        };
        let mut req_builder = Builder::new(src.clone(), dst.clone())
            .with_payload(b"ping-payload".as_slice().into())
            .with_flags(status_report_flags());
        req_builder = req_builder
            .add_extension_block(block::Type::Unrecognised(DEFAULT_BLOCK_TYPE_TREB))
            .expect("add treb")
            .build(treb.encode_cbor().expect("encode").into_vec().into());
        let (_req_b, req_raw) = req_builder.build(CreationTimestamp::now()).expect("build");

        let svc = DtnpmEchoService::new();
        svc.local_eid.call_once(|| dst.clone());
        let (resp_src, resp_dst, resp_raw) = svc
            .build_response(hardy_bpa::Bytes::from(req_raw.into_vec()))
            .expect("echo response must be built");
        assert_eq!(resp_src, dst);
        assert_eq!(resp_dst, src);

        let parsed = parse(hardy_bpa::Bytes::from(resp_raw)).expect("parse response");
        let ext = extract_routing_extensions(&parsed.bundle, &parsed.data);
        assert_eq!(
            ext.aprs_path_formatted.as_deref(),
            Some("dtn://statc/,dtn://statb/")
        );
        assert_eq!(ext.treb, Some(TrebData::default()));
        assert_eq!(parsed.bundle.primary.flags, status_report_flags());
    }

    struct TrackingRejectStream {
        recv_called: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Receiver<Segment> for TrackingRejectStream {
        async fn recv(&mut self) -> core::result::Result<Segment, hardy_bpa::stream::RecvError> {
            self.recv_called
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Err(hardy_bpa::stream::RecvError)
        }
    }

    fn build_request_bytes(
        src: &str,
        dst: &str,
        report_to: Option<&str>,
        lifetime: std::time::Duration,
        with_reports: bool,
    ) -> hardy_bpa::Bytes {
        let src_eid: Eid = src.parse().expect("valid src");
        let dst_eid: Eid = dst.parse().expect("valid dst");
        let mut builder = Builder::new(src_eid, dst_eid)
            .with_lifetime(lifetime)
            .with_payload(b"ping".as_slice().into());
        if with_reports {
            builder = builder.with_flags(status_report_flags());
        }
        if let Some(rt) = report_to {
            builder = builder.with_report_to(rt.parse().expect("valid report_to"));
        }
        let (_, raw) = builder.build(CreationTimestamp::now()).expect("build");
        hardy_bpa::Bytes::from(raw.into_vec())
    }

    #[test]
    fn echo_rejects_self_loop_and_echo_service_destinations() {
        let local: Eid = "dtn://statd/echo".parse().expect("local");
        let svc = DtnpmEchoService::new();
        svc.local_eid.call_once(|| local);

        // Self-loop: source == local echo EID
        let self_req = build_request_bytes(
            "dtn://statd/echo",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(300),
            false,
        );
        assert!(
            svc.build_response(self_req).is_none(),
            "echo must reject self-loop (dest_eid == source_eid)"
        );

        // Remote DTN echo service (lowercase and uppercase)
        for remote_echo in ["dtn://other/echo", "dtn://OTHER/ECHO", "ipn:2.7"] {
            let req = build_request_bytes(
                remote_echo,
                "dtn://statd/echo",
                None,
                std::time::Duration::from_secs(300),
                false,
            );
            assert!(
                svc.build_response(req).is_none(),
                "echo must reject echo-service destination {remote_echo}"
            );
        }
    }

    #[tokio::test]
    async fn echo_on_deliver_rejects_oversized_bundle_before_buffering_stream() {
        let svc = DtnpmEchoService::new();
        let recv_called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut stream = TrackingRejectStream {
            recv_called: recv_called.clone(),
        };
        let req = build_request_bytes(
            "dtn://stata/ping",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(300),
            false,
        );
        let parsed = parse(req).expect("parse");

        let res = svc
            .on_deliver(
                &parsed.bundle.primary.id,
                time::OffsetDateTime::now_utc(),
                DEFAULT_MAX_ECHO_BYTES + 1,
                &mut stream,
            )
            .await;

        assert!(
            matches!(res, Err(hardy_bpa::services::Error::PayloadTooLarge { .. })),
            "expected PayloadTooLarge for oversized echo bundle, got {res:?}"
        );
        assert!(
            !recv_called.load(std::sync::atomic::Ordering::SeqCst),
            "buffer_stream must not pull segments when total_len exceeds max echo bytes"
        );

        // Configurable custom max_bytes bound also rejects before reading the stream.
        let custom_svc = DtnpmEchoService::new().with_max_bytes(256);
        let custom_recv = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut custom_stream = TrackingRejectStream {
            recv_called: custom_recv.clone(),
        };
        let custom_res = custom_svc
            .on_deliver(
                &parsed.bundle.primary.id,
                time::OffsetDateTime::now_utc(),
                257,
                &mut custom_stream,
            )
            .await;
        assert!(matches!(
            custom_res,
            Err(hardy_bpa::services::Error::PayloadTooLarge {
                size: 257,
                max: 256
            })
        ));
        assert!(!custom_recv.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn echo_clamps_lifetime_within_bounds() {
        let local: Eid = "dtn://statd/echo".parse().expect("local");
        let svc = DtnpmEchoService::new();
        svc.local_eid.call_once(|| local);

        let tiny = build_request_bytes(
            "dtn://stata/ping1",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(5),
            false,
        );
        let (_, _, raw_tiny) = svc.build_response(tiny).expect("tiny response");
        let parsed_tiny = parse(hardy_bpa::Bytes::from(raw_tiny)).expect("parse tiny");
        assert_eq!(
            parsed_tiny.bundle.primary.lifetime,
            std::time::Duration::from_secs(60)
        );

        let huge = build_request_bytes(
            "dtn://stata/ping2",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(86_400 * 365),
            false,
        );
        let (_, _, raw_huge) = svc.build_response(huge).expect("huge response");
        let parsed_huge = parse(hardy_bpa::Bytes::from(raw_huge)).expect("parse huge");
        assert_eq!(
            parsed_huge.bundle.primary.lifetime,
            std::time::Duration::from_secs(3600)
        );

        let mid = build_request_bytes(
            "dtn://stata/ping3",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(600),
            false,
        );
        let (_, _, raw_mid) = svc.build_response(mid).expect("mid response");
        let parsed_mid = parse(hardy_bpa::Bytes::from(raw_mid)).expect("parse mid");
        assert_eq!(
            parsed_mid.bundle.primary.lifetime,
            std::time::Duration::from_secs(600)
        );
    }

    #[test]
    fn echo_restricts_report_to_same_node_id() {
        let local: Eid = "dtn://statd/echo".parse().expect("local");
        let svc = DtnpmEchoService::new();
        svc.local_eid.call_once(|| local);

        // Third-party report_to (different DTN node) must become Eid::Null.
        let third_party = build_request_bytes(
            "dtn://stata/ping",
            "dtn://statd/echo",
            Some("dtn://victim/inbox"),
            std::time::Duration::from_secs(300),
            true,
        );
        let (_, _, raw_tp) = svc.build_response(third_party).expect("third_party resp");
        let parsed_tp = parse(hardy_bpa::Bytes::from(raw_tp)).expect("parse tp");
        assert_eq!(parsed_tp.bundle.primary.report_to, Eid::Null);

        // Same-node report_to (DTN) is preserved.
        let same_dtn = build_request_bytes(
            "dtn://stata/ping",
            "dtn://statd/echo",
            Some("dtn://stata/reports"),
            std::time::Duration::from_secs(300),
            true,
        );
        let (_, _, raw_same) = svc.build_response(same_dtn).expect("same_dtn resp");
        let parsed_same = parse(hardy_bpa::Bytes::from(raw_same)).expect("parse same");
        assert_eq!(
            parsed_same.bundle.primary.report_to,
            "dtn://stata/reports".parse::<Eid>().expect("eid")
        );

        // Third-party IPN report_to must become Eid::Null.
        let ipn_tp = build_request_bytes(
            "ipn:1.10",
            "dtn://statd/echo",
            Some("ipn:2.20"),
            std::time::Duration::from_secs(300),
            true,
        );
        let (_, _, raw_ipn_tp) = svc.build_response(ipn_tp).expect("ipn_tp resp");
        let parsed_ipn_tp = parse(hardy_bpa::Bytes::from(raw_ipn_tp)).expect("parse ipn_tp");
        assert_eq!(parsed_ipn_tp.bundle.primary.report_to, Eid::Null);

        // Same-node IPN report_to is preserved.
        let ipn_same = build_request_bytes(
            "ipn:1.10",
            "dtn://statd/echo",
            Some("ipn:1.20"),
            std::time::Duration::from_secs(300),
            true,
        );
        let (_, _, raw_ipn_same) = svc.build_response(ipn_same).expect("ipn_same resp");
        let parsed_ipn_same = parse(hardy_bpa::Bytes::from(raw_ipn_same)).expect("parse ipn_same");
        assert_eq!(
            parsed_ipn_same.bundle.primary.report_to,
            "ipn:1.20".parse::<Eid>().expect("eid")
        );
    }

    #[test]
    fn echo_rate_limits_per_node_and_globally() {
        let local: Eid = "dtn://statd/echo".parse().expect("local");
        let svc = DtnpmEchoService::new();
        svc.local_eid.call_once(|| local);

        // Flood from different service suffixes on the same attacker node must hit per-node cap.
        let mut accepted_same_node = 0usize;
        for i in 0..50 {
            let req = build_request_bytes(
                &format!("dtn://attacker/svc-{i}"),
                "dtn://statd/echo",
                None,
                std::time::Duration::from_secs(300),
                false,
            );
            if svc.build_response(req).is_some() {
                accepted_same_node += 1;
            }
        }
        assert!(
            accepted_same_node > 0 && accepted_same_node < 50,
            "expected per-node rate limit to cap same-node flood, accepted={accepted_same_node}"
        );

        // Distinct legitimate node must still be served until global cap is reached.
        let legit_req = build_request_bytes(
            "dtn://legit/ping",
            "dtn://statd/echo",
            None,
            std::time::Duration::from_secs(300),
            false,
        );
        assert!(
            svc.build_response(legit_req).is_some(),
            "legit node should not be blocked by attacker's per-node limit"
        );

        // Flood from many distinct nodes must hit the global cap.
        let mut rejected_global = false;
        for i in 0..200 {
            let req = build_request_bytes(
                &format!("dtn://bot-{i}/ping"),
                "dtn://statd/echo",
                None,
                std::time::Duration::from_secs(300),
                false,
            );
            if svc.build_response(req).is_none() {
                rejected_global = true;
                break;
            }
        }
        assert!(
            rejected_global,
            "expected global rate limit to cap multi-node echo flood"
        );
    }
}
