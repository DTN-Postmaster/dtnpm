# ADR 8: Mercury Connected CLA and Shared Contact Coordinator

## Status
Accepted (Amended by [ADR 26](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md) and P2-06 reconciliation: 5-field minute-granularity cron & `dtnpm-cla-hqfbp-kiss` `ContactCoordinator` integration; Decision 1 wire framing superseded by [`dtnpm-cla-mercury-arq` ADR 0003](https://github.com/DTN-Postmaster/dtnpm-cla-mercury-arq/blob/main/adr/0003-cscl-v02-framing-and-link-control.md))

> [!IMPORTANT]
> **Amended by [ADR 26](0026-cla-lifecycle-invariants-and-lossless-config-persistence.md) & Partially Superseded by [`dtnpm-cla-mercury-arq` ADR 0003](https://github.com/DTN-Postmaster/dtnpm-cla-mercury-arq/blob/main/adr/0003-cscl-v02-framing-and-link-control.md)**:
> - **CSCL v02 Wire Framing (`dtnpm-cla-mercury-arq` ADR 0003)**: CSCL (`draft-f4jxq-dtn-cscl-02`) COBS + CRC-16/CCITT-FALSE framing is now the standard data-channel protocol for Mercury ARQ and future ARQ CLAs, superseding Decision 1's original 4-byte big-endian `u32` length-prefixed framing (`[Length: 4 bytes][Bundle CBOR]`).
> - `ContactCoordinator` in schedule or one-shot mode must remain dormant at daemon startup (no dials, no modem subprocess) unless catching up mid-window.
> - Failed modem/peer connections must use exponential backoff with jitter (reset on connect and on pause/disable, optional `max_retries`, hard stop on window expiry).
> - CLA abort/pause/disable cascades immediately to all peers with immediate TX abort and inbound rejection, reusing runtime structures in-place.

## Context
Deploying DTN BPv7 in amateur radio (HAM) environments requires leveraging real-time modems (such as Mercury TNC) over HF/VHF channels. Mercury offers both broadcast modes (using KISS over TCP) and reliable connected ARQ modes (over dedicated TCP control and data ports, typically 8300 and 8301).

Amateur radio operations over scheduled HF links typically rely on contact schedules (recurring cron schedules or planned time windows) to bring up links, exchange traffic, and disconnect cleanly.
Furthermore, the RADIANT project proposal specifies that node identifiers for amateur radio operators should naturally default to `dtn://<callsign>/`, avoiding redundant or repetitive configuration across the node and convergence layers.

## Decisions

### 1. Dedicated CLA Crate: `dtnpm-cla-mercury-arq`
A dedicated crate `dtnpm-cla-mercury-arq` (originally `mercury-cla/` / `hardy-mercury-cla`) implements the execution endpoint for Mercury's connected ARQ mode:
- **Control Interface (TCP 8300)**: Issues `CONNECT <my_callsign> <peer_callsign>` and `DISCONNECT` commands; monitors for status responses (`CONNECTED <my_call> <peer_call> <bps>`, `DISCONNECTED`).
- **Data Interface (TCP 8301)**: Carries bundle traffic.
- **Wire Framing** *(Superseded by [`dtnpm-cla-mercury-arq` ADR 0003](https://github.com/DTN-Postmaster/dtnpm-cla-mercury-arq/blob/main/adr/0003-cscl-v02-framing-and-link-control.md))*: Originally specified as 4-byte big-endian `u32` length-prefixed raw CBOR bundles (`[Length: 4 bytes][Bundle CBOR]`); superseded by **CSCL v02 (`draft-f4jxq-dtn-cscl-02`) COBS + CRC-16/CCITT-FALSE framing**, which is the standard for Mercury ARQ and future ARQ CLAs.
- **Bidirectional Transfer**: Operates full-duplex session handling—allowing concurrent transmission and reception over the ARQ data stream while connected.

### 2. Reusable `ContactCoordinator`
A shared `ContactCoordinator` module in `dtnpm-core/src/coordinator/` (originally introduced in `dtn-hdy-ham/src/coordinator/`):
- **Execution Endpoint Separation**: The CLA acts as a pure execution endpoint (`ContactExecutionEndpoint`: `start_contact`, `end_contact`, `is_active`). The coordinator orchestrates the contact lifecycle.
- **Timing Engine**: Supports recurring contacts (5-field minute-granularity `cron` expressions plus `@` shortcuts, paired with a `duration`; 6-field sub-minute expressions are explicitly rejected) and `one-shot` scheduled windows (`start` and `end` timestamps).
- **Graceful Teardown with Hard Backstop**:
  - `grace-period` (e.g. 30s): Allows the in-flight bundle transmission to complete before issuing teardown/disconnect.
  - `idle-timeout` (e.g. 20s): Closes the session early if both TX and RX queues remain idle, freeing the radio frequency.
- **Routing Integration**: Integrates directly with Hardy's standard peer registration (`sink.add_peer(&node_id)` upon contact start, `sink.remove_peer(&node_id)` upon teardown), ensuring all existing routing mechanisms in Hardy remain unaffected.
- **Multi-CLA Reuse**: Implemented for both `dtnpm-cla-mercury-arq` (`MercuryCla`) and `dtnpm-cla-hqfbp-kiss` (`HqfbpCla`), as well as scheduled TCPCLv4 peers (`TcpclContactEndpoint`). In `dtnpm`, scheduled `hqfbp` CLAs (at startup and hot-registration) wire `ContactCoordinator` around `HqfbpCla` in contact-gated mode so transports remain dormant outside active windows and honor ADR 26 pause/disable/abort and window-expiry hard-stop invariants.

### 3. Simplified Configuration & RADIANT Callsign Defaults
Following the RADIANT project conventions:
- **Root-level `callsign`**: Specifying `callsign` at the top level of `HamConfig` automatically defaults the administrative node EID to `dtn://<callsign>/` (lowercased) if `node-id` is omitted.
- **CLA Callsign Inheritance**: The top-level `callsign` is automatically inherited as the default `my-callsign` for all CLAs.
- **Peer `callsign` & `node-id` Defaulting**: For CLA peers, specifying `callsign` automatically defaults the peer's `node-id` to `dtn://<callsign>/`.

Example simplified configuration:
```yaml
callsign: "STATA" # Defaults node-id to dtn://stata/

clas:
  - name: "mercury-arq"
    type: "mercury-arq"
    control-addr: "127.0.0.1:8300"
    data-addr: "127.0.0.1:8301"
    idle-timeout: "20s"
    grace-period: "30s"
    peers:
      - callsign: "STATB" # Defaults node-id to dtn://statb/
        schedule:
          type: "recurring"
          cron: "*/15 * * * *"
          duration: "3m"
```

## Consequences
- Clean separation between transport execution (`dtnpm-cla-mercury-arq`, `dtnpm-cla-hqfbp-kiss`) and timing/scheduling (`ContactCoordinator`).
- Minimal configuration burden for amateur radio operators through RADIANT callsign defaulting.
- Unified scheduling semantics (5-field minute-granularity cron, one-shot windows, ADR 26 dormant startup, exponential backoff with jitter, and window-expiry hard stop) shared across Mercury ARQ, HQFBP, and TCPCLv4 CLAs.
