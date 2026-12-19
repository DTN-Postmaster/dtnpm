# ADR 26: CLA Lifecycle Invariants, Backoff, Cascading Controls, and Lossless Config Persistence

## Status
Accepted

## Context
Experience operating heterogeneous Convergence Layer Adapters (`tcpclv4`, `mercury-arq`, `ltp`, `hqfbp`, `file-cla`, and custom `dtnpm-cla-*` plugins) under [ADR 24](0024-cla-runtime-supervisor-live-cockpit-and-kiss-hardware-abstraction.md), [ADR 14](0014-dynamic-static-routing-and-tcpcl-peering-coordinator.md), and [ADR 8](0008-mercury-connected-cla-and-contact-coordinator.md) revealed seven gaps in the specification of CLA and peer lifecycle semantics:

1. Connection retry behavior varied across CLAs (some used a fixed 1-second cooldown, others exponential backoff, and manual `open-window` dials lacked standardized backoff).
2. The persistence boundary between `DISABLED` (configuration state) and `PAUSED_BY_USER` (runtime state), as well as their RF safety guarantees (immediate TX abort and inbound connection rejection), were not uniformly defined.
3. Hot configuration updates using `serde` / `toml::Value` re-serialization stripped operator comments, whitespace, and key ordering.
4. Cascading semantics when acting on a CLA (abort, pause, resume, disable, enable) relative to its configured peers were unspecified.
5. Disabling/enabling or pausing/resuming a CLA or peer risked reinstantiating runtime objects, causing duplicate tasks, lost telemetry counters, or Hardy BPA registration races.
6. Scheduled and one-shot CLAs could dial or spawn modems at daemon startup (e.g., ADR 14's TCPCLv4 startup auto-connect), risking unexpected RF transmissions after unattended reboots.

## Decisions

### 1. Exponential Backoff with Jitter on All Failed Connections
- Every failed **transport/modem** connection (e.g., KISS TCP, Mercury control/data sockets, serial) and every failed **peer dial attempt** (continuous peers, peers inside active scheduled contact windows, and manual `open-window` triggers) MUST retry using **exponential backoff with jitter**.
- The backoff state MUST reset:
  - Upon a successful connection, and
  - Whenever the CLA or peer is paused (`PAUSED_BY_USER`) or disabled (`DISABLED`).
- Where applicable, an optional `max_retries` limit may be configured.
- For scheduled peer contact windows with a bounded duration, all retry attempts MUST stop unconditionally when the contact window expires and the window closes.

### 2. Disable/Enable vs. Pause/Resume Semantics and RF Safety
- **Disable / Enable (Persisted, Persist-First)**:
  - Disabling or enabling a CLA or peer MUST persist the change **first** via atomic configuration write (`.tmp` file with `0600` permissions -> `fsync` -> atomic `rename`) *before* applying the runtime state transition. If persistence fails, the operation MUST return an error and leave runtime state unchanged.
  - Disabling a CLA sets only `cla.enabled = false` on disk and MUST preserve each peer's individual `peer.enabled` flag.
- **Pause / Resume (Runtime-Only)**:
  - Pausing or resuming a CLA or peer (`PAUSED_BY_USER`) is strictly a runtime action and MUST NOT modify the configuration file (restarting the daemon reverts to the persisted configuration).
- **Immediate Abort & Full Silence (RF Protection)**:
  - Transitioning to either `DISABLED` or `PAUSED_BY_USER` MUST immediately abort active sessions and in-flight transmissions (to protect radio hardware/PAs), stop outbound dials and schedules, and **reject inbound connections** (full TX/RX silence).

### 3. Lossless Configuration Persistence (`toml_edit`)
- All runtime TOML configuration mutations (CLA/peer enable/disable, CLA CRUD, static routes, etc.) MUST patch the file in-place using `toml_edit` (Concrete Syntax Tree mutation) and MUST NOT use full `toml::Value` / `serde` re-serialization. User comments, whitespace, and key ordering MUST be preserved.
- `config.toml` is the canonical mutable configuration format with guaranteed lossless comment/formatting preservation.
- Legacy `.yaml` hot-writes are treated as best-effort and MUST emit a `warn!` log noting that comments and formatting are not preserved in YAML.

### 4. CLA-to-Peer Cascading Controls
- Aborting, pausing, or disabling a CLA MUST cascade immediately to all of its peers: aborting active sessions, cancelling and resetting backoff timers, pausing/stopping contact coordinators, and withdrawing active peer routes from Hardy BPA (`Sink::remove_peer`).
- `Resume CLA` uniformly clears `PAUSED_BY_USER` on the CLA and all of its enabled peers, while keeping individually disabled peers (`peer.enabled = false`) disabled.
- `Enable CLA` activates only peers whose persisted `peer.enabled` flag is `true`.

### 5. In-Place Runtime Structure Reuse (No Reinstantiation)
- Lifecycle transitions (disable/enable, pause/resume, abort, open-window) MUST operate as in-place state and command transitions on long-lived runtime structures (`ClaManager` entry, `ObservedCla` wrapper and telemetry counters, Hardy BPA `Sink` registration, `Driver` actor and bounded command channels, `ContactCoordinator`, and peer state slots). Runtime structures MUST NOT be dropped, unregistered, or reinstantiated on lifecycle toggles.
- CLAs configured with `enabled = false` at daemon startup MUST be pre-instantiated **dormant** in the `DISABLED` state (opening zero sockets, spawning zero managed modem subprocesses, and performing zero dials), ensuring the first Enable executes the exact same code path as subsequent re-enables.
- Structural reconfiguration (changing hardware/network addresses, serial devices, CLA type, or deleting a CLA) is a distinct operation guarded by `409 SESSION_ACTIVE_LOCK` when active.

### 6. Startup Behavior in Schedule and One-Shot Modes (Mid-Window Catch-Up)
- At daemon startup, a CLA operating in **schedule** or **one-shot** mode MUST register its dormant runtime structures and enter `IDLE_SCHEDULED` or `IDLE_MANUAL` without dialing peers, activating links, or spawning managed modem subprocesses.
- **Mid-Window Catch-Up**: If daemon startup occurs strictly inside an already-active scheduled or one-shot contact window, the CLA joins the in-progress window for its remaining duration (allowing recovery of an active satellite or HF pass after a brief reboot).
- Only **continuous / always-on** CLAs (enabled, with no schedule and not one-shot) start unconditionally at boot. This supersedes [ADR 14](0014-dynamic-static-routing-and-tcpcl-peering-coordinator.md) for scheduled or one-shot TCPCLv4 peers.

## Consequences
- Eliminates duplicate background tasks, lost telemetry, and BPA registration races across enable/disable and pause/resume cycles.
- Protects radio hardware and preserves operator-authored `config.toml` comments and layout across WebUI/API mutations.
- Guarantees zero unintended RF transmissions after unattended reboots outside active contact windows while still salvaging in-progress satellite/HF passes.
