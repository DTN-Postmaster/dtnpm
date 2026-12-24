# APRS/AX.25 over Direwolf KISS TCP Convergence Layer (`aprs-kiss`)

`dtnpm` embeds [`dtnpm-cla-aprs-kiss`](https://github.com/DTN-Postmaster/dtnpm-cla-aprs-kiss) as a library-only crate under the `cla-aprs` Cargo feature (included in `desktop` and `node-headless`). It connects to a KISS-over-TCP TNC such as **Direwolf** (`127.0.0.1:8001`) to bridge legacy amateur radio APRS 1.01 packets (`AX.25 UI`, `Control 0x03`, `PID 0xF0`) with Hardy BPv7 bundles while shielding the shared 1200-baud AFSK channel from DTN mesh flooding.

For architectural rationale and wire specifications, see [`dtnpm-cla-aprs-kiss` ADRs](https://github.com/DTN-Postmaster/dtnpm-cla-aprs-kiss/blob/main/adr/README.md):

- [ADR 0001: APRS KISS Transport and AX.25 Architecture](https://github.com/DTN-Postmaster/dtnpm-cla-aprs-kiss/blob/main/adr/0001-aprs-kiss-transport-and-ax25-architecture.md)
- [ADR 0002: Pre-Bundle APRS Ingress Rego Policy and Security](https://github.com/DTN-Postmaster/dtnpm-cla-aprs-kiss/blob/main/adr/0002-aprs-ingress-rego-policy-and-security.md)
- [ADR 0003: APRS Weather and Telemetry to RFC 8428 SenML Ingress](https://github.com/DTN-Postmaster/dtnpm-cla-aprs-kiss/blob/main/adr/0003-aprs-sensors-to-senml-ingress.md)

## Phase 1: Bidirectional APRS Messaging <-> `/chat`

- **Direwolf KISS TCP & AX.25 UI Transport**: Connects to `kiss-addr` (default `127.0.0.1:8001`) on KISS port nibble `kiss-port` (`0..=15`, default `0`). Encodes and decodes AX.25 UI frames (`Control 0x03`, `PID 0xF0`) using the experimental `APZDTN` destination tocall (operator-configurable) and `tx-path` (up to 8 digipeater hops, e.g. `["WIDE1-1", "WIDE2-1"]`). Emits zero unsolicited KISS hardware control frames.
- **Local Callsign Inbox**: Inbound APRS messages (`:ADDR9    :text{msgno`) addressed to any callsign listed in `local-callsigns` are routed by the default ingress policy to `local-target-eid` (for example `dtn://n0call-10/chat`).
- **`DTN` Alias Forwarding**: Inbound APRS messages whose final unrepeated AX.25 digipeater alias is `"DTN"` are bridged into the DTN mesh toward `dtn://<addressee_dtn_node>/chat` (derived from the normalized APRS addressee).
- **Virtual Gateway Peer & `APRS` Alias**: When active and connected to the TNC, the CLA registers a single logical gateway peer `dtn://aprs-gw/` (configurable via `gateway-eid`) carrying the canonical **`APRS`** transport alias (automatically merged with any operator band aliases such as `2M` or `VHF`). Outbound bundles can also target the gateway via Block 200 APRS trajectory aliases (`APRS1-1`).
- **Explicit Recipient Routing (`explicit-destinations`)**: Blanket wildcard flooding onto 1200-baud RF is avoided. Operators declare `explicit-destinations` directly on the `aprs-kiss` CLA (or explicit `[[routes]]` targeting `next-hop = "dtn://aprs-gw/"`):
  - Bare callsigns (e.g. `"F4ABC-7"`) automatically install `dtn://f4abc-7/chat -> Via(dtn://aprs-gw/)` in the in-memory `AprsExplicitRoutesAgent`, leaving non-`/chat` traffic free to fall back to other CLAs.
  - Explicit BPv7 EID patterns (e.g. `"dtn://k2stat/**"`) are honored verbatim and guarded by upstream `dtn.routing`/`dtn.egress` filters.
  - Explicit routes are automatically installed only while the CLA is active and withdrawn on `pause`, `disable`, `abort`, or window expiration so dormant CLAs never shadow fallback routes.
- **ASCII Transliteration (`<= 67` Bytes, No Fragmentation)**: Outbound UTF-8 `/chat` payloads are deterministically transliterated to printable 7-bit ASCII (`0x20..=0x7E`, transliterating common Latin diacritics and stripping `{`, `|`, `~` and control bytes). Payloads that are empty or exceed **67 bytes** after transliteration are rejected cleanly with no multi-packet RF fragmentation.
- **RF Hygiene & Reliability**:
  - **Anti-Echo**: Inbound frames whose AX.25 source equals the local `callsign` are dropped immediately.
  - **`ack`/`rej` Filtering & Retries**: `ack<msgno>` and `rej<msgno>` control responses correlate pending outbound `{msgno}` retries (`tx-retry-delays-secs = [15, 30, 60]`, capped by `max-pending-tx = 32`) and are never injected as BPv7 bundles.
  - **Bounded Deduplication**: Keyed on `(kind, src, dst, msgno, sha256)` with bounded capacity (`dedup-max-entries = 1024`) and TTL (`dedup-ttl-secs = 120`).
  - **RF Leaky-Bucket Pacing**: All outbound messages and rate-limited `ack<msgno>` replies share a single leaky bucket (`rate-limit-bytes-per-sec = 120`, `burst-capacity-bytes = 256`, `rf-rate-limit-per-min = 30`).
- **BPSec Trustfulness**: Legacy APRS has no cryptographic authentication, so inbound APRS bundles are strictly **unsigned** (`AuthStatus::Unsigned`) and are never signed with the local station's outbound BPSec key. BPSec verification policy (`policy = "warn"`, the default) is configured in `<data-dir>/keystore.toml` or via WebUI **Station -> BPSec Security** to deliver unsigned APRS bundles to `/chat` and `/senml` with the neutral unsigned badge (`policy = "strict"` drops them fail-closed).

## Phase 2: APRS Weather & Telemetry -> RFC 8428 SenML Ingress

Sensor ingestion is **opt-in and disabled by default** (`senml-target-eid` unset). Setting `senml-target-eid` (e.g. `senml-target-eid = "dtn://n0call-10/senml"`, YAML/TOML alias `senml_target_eid`) activates Rule 3 of the default `dtn.aprs.ingress` policy to translate APRS weather and telemetry packets into RFC 8428 `application/senml+json` bundles (`"bn": "urn:dev:aprs:<CALLSIGN>:"`) compatible with [`dtnpm-mod-senml`](https://github.com/DTN-Postmaster/dtnpm-mod-senml).

- **APRS Weather Reports (APRS 1.01 Ch. 12)**: Parses positionless (`_MMDDhhmm...`) and position-prefixed (`!`, `=`, `/`, `@` with symbol code `_`) weather packets and converts imperial encodings deterministically to SI units (omitting unavailable dot/space fields):

| APRS Tag | Raw Encoding | SenML Name (`n`) | SenML Unit (`u`) | Conversion |
| --- | --- | --- | --- | --- |
| `c` or `ddd/` | Wind direction (`000..=360`) | `wind_dir` | `deg` | `deg` |
| `s` or `/sss` | Sustained wind speed (mph) | `wind_speed` | `m/s` | `mph * 0.44704` |
| `g` | Wind gust (mph) | `wind_gust` | `m/s` | `mph * 0.44704` |
| `t` | Temperature (°F) | `temp` | `Cel` | `(F - 32) * 5 / 9` |
| `r` / `p` / `P` | Rain 1h / 24h / since midnight (0.01 in) | `rain_1h` / `rain_24h` / `rain_midnight` | `mm` | `val * 0.254` |
| `h` | Relative humidity (`00` = 100%, `01..=99`) | `humidity` | `%RH` | `if h == 0 { 100 } else { h }` |
| `b` | Barometric pressure (0.1 mbar / 0.1 hPa) | `pressure` | `Pa` | `val * 10.0` |
| `L` / `l` | Solar radiation (W/m²) | `luminosity` | `W/m2` | `L: val`, `l: val + 1000` |

- **APRS Telemetry (`T#seq,a1..a5,bits`) & Metadata (`PARM.`, `UNIT.`, `EQNS.`, `BITS.`)**:
  - `PARM.`, `UNIT.`, `EQNS.`, and `BITS.` definition messages are intercepted at the codec layer (never injected into `/chat`, never ACKed) and cached strictly per transmitting `ax25.source` callsign in a bounded `TelemetryMetaCache` (`telemetry-meta-max-stations = 256`, `telemetry-meta-ttl-secs = 86400`).
  - Analog channels apply quadratic scaling `a*v^2 + b*v + c` (verified strictly finite via `f64::is_finite()`); digital bits apply `BITS.` polarity sense and emit SenML boolean `vb` values.
- **Mandatory No-ACK Invariant**: Broadcast weather and telemetry frames never transmit RF ACKs — Rust unconditionally forces `send_ack = false` whenever `packet.kind != "message"`, even if a custom Rego policy requests `send_ack: true`.

## Pre-Bundle `package dtn.aprs.ingress` Policy & Upstream Filtering

### 1. Pre-Bundle Admission (`package dtn.aprs.ingress`)

Every inbound APRS frame passing anti-echo, `ack`/`rej` filtering, and deduplication is evaluated **before BPv7 bundle construction** against `data.dtn.aprs.ingress.decision` (using the embedded fail-closed default policy or an external file via `ingress-policy-path`):

- **Strict Fail-Closed Contract**: Responses deserialize with `#[serde(deny_unknown_fields)]` into either `status: "rejected"` or `status: "accepted"` (`kind: "chat" | "senml"`, `source_eid`, `target_eid`, `send_ack`, `lifetime_secs`, `hop_limit`, `routing: {mode: "default" | "spray_and_wait" | "aprs_path"}`).
- **Strict Separation from `dtn.routing`**: Peer/CLA selection fields (`next_hop`, `peer_id`, `cla`) are forbidden in `dtn.aprs.ingress` and fail closed on deserialization; dispatched bundles enter Hardy BPA's standard `dtn.ingress -> dtn.routing -> dtn.egress` pipeline.
- **Non-Bypassable Rust Anti-Amplification Caps**: Regardless of custom Rego rules, Rust enforces hard ceilings on `max-spray-quota` (default `4`, hard max `16`), `max-lifetime-secs` (default `3600`, hard max 30 days), `max-hop-limit` (default `8`, hard max `32`), and `aprs_path` length (`<= 8` hops).

### 2. Upstream `dtn.routing` & `dtn.egress` Channel Protection

In [`dtnpm-mod-rego-routing`](https://github.com/DTN-Postmaster/dtnpm-mod-rego-routing), default policies shield the APRS frequency alongside in-CLA defense-in-depth checks:

- **`dtn.routing` (`RegoRib`)**: `aprs-kiss` / `dtn://aprs-gw/` peers are **excluded from Spray-and-Wait replication by default** (explicit opt-in only via `aprs_snw_allowed_peers`), and fallback routes to APRS peers are blocked for ineligible bundles.
- **`dtn.egress` (`RegoEgressRewriter`)**: Contacts on `aprs-kiss` / `aprs` admit only **`/chat`** bundles with payload length **`1..=67` bytes**; all non-`/chat` services (`/files`, `/senml`, `/atlas`, etc.) and payloads `> 67` bytes evaluate to `SKIP` before reaching `AprsKissCla::forward`.

### 3. ADR 0026 Lifecycle & Schedule Compliance

`aprs-kiss` enforces all seven invariants of [ADR 0026](https://github.com/DTN-Postmaster/dtnpm/blob/main/adr/0026-cla-lifecycle-invariants-and-lossless-config-persistence.md):

- **Dormant Startup & In-Place Reuse**: CLAs with `enabled = false` or a `schedule` / one-shot window register dormant at boot (zero TCP connections, zero explicit routes installed) and transition in-place across `enable`, `disable`, `pause`, `resume`, `abort`, and `open-window`.
- **Immediate Silence**: `pause`, `disable`, and `abort` immediately drop the KISS TCP socket, clear queued RF transmissions, withdraw `dtn://aprs-gw/` from Hardy BPA, and withdraw `explicit-destinations` routes.
- **Exponential Backoff with Jitter**: Failed KISS TCP dials retry with exponential backoff and jitter (`reconnect-initial-ms = 1000`, `reconnect-max-ms = 60000`, optional `max-retries`), resetting on successful connect and lifecycle transitions.

## Configuration (`config.toml`)

```toml
callsign = "N0CALL-10"
node-id = "dtn://n0call-10/"

# Note: BPSec verification policy (`policy = "warn"`, the default) is configured in
# `<data-dir>/keystore.toml` or via WebUI **Station -> BPSec Security**.

[[clas]]
name = "aprs0"
type = "aprs-kiss"
enabled = true
aliases = ["2M", "VHF"]
kiss-addr = "127.0.0.1:8001"
kiss-port = 0
callsign = "N0CALL-10"
tocall = "APZDTN"
tx-path = ["WIDE1-1", "WIDE2-1"]
gateway-eid = "dtn://aprs-gw/"

# Phase 1: Local callsign inbox & explicit outbound destinations
local-callsigns = ["N0CALL", "N0CALL-10"]
local-target-eid = "dtn://n0call-10/chat"
explicit-destinations = ["F4ABC-7", "dtn://k2stat/**"]

# Phase 2: Opt-in APRS Weather & Telemetry -> RFC 8428 SenML JSON
# senml-target-eid = "dtn://n0call-10/senml"
telemetry-meta-max-stations = 256
telemetry-meta-ttl-secs = 86400

# Optional custom pre-bundle Rego policy (`package dtn.aprs.ingress`)
# ingress-policy-path = "/etc/dtnpm/aprs_ingress.rego"

# Non-bypassable anti-amplification ceilings & RF pacing
max-spray-quota = 4
max-lifetime-secs = 3600
max-hop-limit = 8
rate-limit-bytes-per-sec = 120
burst-capacity-bytes = 256
rf-rate-limit-per-min = 30
dedup-ttl-secs = 120
dedup-max-entries = 1024
```

## Key Parameters

| Field | Default | Description |
| --- | --- | --- |
| `callsign` | *(required / inherits station `callsign`)* | Local amateur radio callsign (`CALL[-SSID]`) used for AX.25 UI TX and anti-echo. |
| `kiss-addr` | `"127.0.0.1:8001"` | Direwolf / KISS-over-TCP endpoint (`host:port`). |
| `kiss-port` | `0` | KISS port nibble (`0..=15`). |
| `tocall` | `"APZDTN"` | Experimental APRS destination tocall. |
| `tx-path` | `[]` | Outbound AX.25 digipeater path (max 8 hops, e.g. `["WIDE1-1", "WIDE2-1"]`). |
| `gateway-eid` | `"dtn://aprs-gw/"` | Virtual gateway peer NodeId registered in Hardy BPA (always advertises `APRS` alias). |
| `local-callsigns` | `[]` | Callsigns admitted into `local-target-eid` by default Rule 1. |
| `local-target-eid` | `None` | Destination BPv7 EID for local inbox APRS messages (e.g. `"dtn://n0call-10/chat"`). |
| `explicit-destinations` | `[]` | Callsigns (`"F4ABC-7"` -> `dtn://f4abc-7/chat`) or BPv7 patterns routed via `gateway-eid` while active. |
| `senml-target-eid` | `None` | Opt-in BPv7 target EID for Phase 2 Weather/Telemetry -> SenML JSON (disabled when unset). |
| `ingress-policy-path` | `None` | Optional external `.rego` file overriding the embedded fail-closed `package dtn.aprs.ingress` policy. |
| `max-spray-quota` | `4` *(hard max `16`)* | Non-bypassable Spray-and-Wait copy cap enforced on policy decisions. |
| `max-lifetime-secs` | `3600` *(hard max 30d)* | Non-bypassable BPv7 bundle lifetime ceiling in seconds. |
| `max-hop-limit` | `8` *(hard max `32`)* | Non-bypassable RFC 9171 Hop Count Block limit ceiling. |
| `rate-limit-bytes-per-sec` | `120` | RF leaky-bucket average byte rate (1200-baud AFSK duty cycle). |
| `burst-capacity-bytes` | `256` | RF leaky-bucket burst ceiling in bytes. |
| `dedup-ttl-secs` / `dedup-max-entries` | `120` / `1024` | Inbound deduplication cache TTL and maximum entry count. |
| `telemetry-meta-max-stations` / `telemetry-meta-ttl-secs` | `256` / `86400` | Bounded per-station cache capacity and TTL for `PARM.`/`UNIT.`/`EQNS.`/`BITS.` definitions. |
