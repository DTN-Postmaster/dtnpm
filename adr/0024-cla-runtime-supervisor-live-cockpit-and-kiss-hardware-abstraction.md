# ADR 24: CLA Runtime Supervisor, Live Operation Cockpit, and Generic KISS Hardware Abstraction

## Status
Accepted (Amended by [ADR 26](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md))

> [!IMPORTANT]
> **Amended by [ADR 26](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md)**:
> - Failed transport/modem and peer dials (including manual `open-window`) must use exponential backoff with jitter (reset on connect and on pause/disable, optional `max_retries`, hard stop on window expiry).
> - `DISABLED` is persisted **persist-first** (preserving per-peer `enabled` flags when disabling a CLA), whereas `PAUSED_BY_USER` is strictly runtime-only; both immediately abort active TX/sessions and reject inbound connections.
> - All TOML config mutations must use `toml_edit` (preserving comments/formatting; `.yaml` hot-writes are legacy best-effort with a `warn!`).
> - CLA abort/pause/disable cascades to all peers (`Resume CLA` resumes all enabled peers); runtime structures are pre-instantiated dormant at boot and reused in-place (never reinstantiated); scheduled/one-shot CLAs stay dormant at boot unless catching up mid-window.

## Context
Amateur radio DTN nodes (`dtnpm`) simultaneously manage heterogeneous Convergence Layer Adapters (`tcpclv4`, `mercury-arq`, `ltp`, `hqfbp`, `file-cla`, and custom plugins). Previously, `dtnpm-web-core` only exposed read-only CLA cards and a basic peer connect button, lacking:
1. A unified 10-state operational model distinguishing scheduled idle, opportunistic readiness, active session draining (`grace-period`), manual pause (`PAUSED_BY_USER` to prevent cron call loops), modem startup, and link errors.
2. Industrial RF safety guards: **Stale Data Guard (> 3s)** to prevent displaying stale green `RX` indicators when SSE freezes, and **TX Time-Out Timer (TOT > 60s)** to detect stuck PTT conditions.
3. Vendor-neutral KISS `SetHardware (0x06)` support for `esp-pdu-tnc` (ESP-NOW 250-byte MTU channels/TX power/PHY rates) as well as Direwolf, Kenwood, and generic ASCII/raw-hex KISS TNCs.
4. Zero-config LAN discovery (mDNS/Avahi), optional Hamlib `rigctld` CAT telemetry, managed external modem CLI subprocesses, and atomic hot configuration persistence.

## Decisions
1. **10-State Supervisor & Anti-Loop Scheduling (`dtnpm-core`)**:
   - Introduced `ClaOperationalState` (`DISABLED`, `MODEM_STARTING`, `IDLE_SCHEDULED`, `IDLE_MANUAL`, `LISTENING`, `CONNECTING`, `CONNECTED`, `DRAINING`, `PAUSED_BY_USER`, `ERROR`) in `dtnpm-core/src/cla_supervisor.rs` and `ClaManager`.
   - `ContactCoordinator` supports runtime `PauseByUser`, `Resume`, `OpenOpportunisticWindow`, and `DRAINING` grace-period countdowns.
   - `ObservedCla` wraps `Receiver<Segment>` with `MeteredSegmentReceiver` to track real-time `in_flight` bundle transfer percentage.
2. **Generic KISS `SetHardware (0x06)` Codec (`dtnpm-core/src/kiss_hw.rs`)**:
   - Implemented `KissHardwareProfile` (`auto`, `esp-pdu-tnc`, `direwolf`, `kenwood`, `ascii`, `raw`, `none`) with full binary encoding/decoding for `esp-pdu-tnc` (`0x01..0x09`, `0x85` 18-byte `Status`, `0x88` 6-byte `PeerMac`, `EspPhyRate` `0x00..0x21`) and safe fallback for ASCII/raw KISS TNCs.
3. **Pure-Rust CAT `rigctld`, Availability Probing & `process-policy` (`cat_rigctld.rs`, `cla_supervisor.rs`, `mdns_discover.rs`)**:
   - Implemented without external C libraries or additional crates to preserve `--offline` builds and EU CRA supply-chain hygiene.
   - `ModemProcessSupervisor` probes the CLA control/KISS-TCP or `rigctld-addr` socket before spawning (skipping launch if already reachable externally and recovering on demand before contact windows or during CAT polling), with shared `rigctld` supervision deduplicated per `rigctld-addr`.
   - Enforced a host-only `process-policy` trust boundary (`allowed-dirs`, `allowed-binaries`, `allow-custom-binaries-from-config` in local `HamConfig`) alongside strict execution invariants (no shell, symlink canonicalization, non-world-writable checks, no `/tmp`).
4. **REST API + 1 Hz SSE Telemetry (`dtnpm-web-core`)**:
   - Extended `/api/v1/clas/*` with CRUD, dry-run validation (`POST /validate` with 3-window cron preview), mDNS/TCP/CAT probes, and session control (`open-window`, `abort`, `resume`, `restart-modem`, `hardware`, `raw-command`), enforcing soft session locking (`409 SESSION_ACTIVE_LOCK`) on active sessions while allowing live APRS alias and peer edits.
   - Extended `GET /api/v1/events?cla_telemetry=true` with 1 Hz timestamped `cla_telemetry` ticks driving the frontend Stale Data Guard.
5. **100% English Preact WebUI under `Station > Links & Radio`**:
   - Implemented Multi-CLA operational priority sorting, per-engine configuration forms, Live Operation Cockpit, WCAG 2.1 AA/AAA triple encoding, keyboard shortcuts (`Escape`, `Ctrl+Shift+X`), and `< 640px` QRP mobile layout (`48px` touch targets).

## Consequences
- Operators gain full real-time RF observability and emergency abort controls from desktop and mobile browsers without SSH access.
- Atomic `.tmp` (`0600`) + `rename` persistence keeps `config.yaml`/`config.toml` synchronized with hot WebUI changes. *(Amended by [ADR 26](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md): `config.toml` is canonical and patched in-place via `toml_edit` to preserve comments/formatting; `.yaml` hot-writes are legacy best-effort with a `warn!`.)*
