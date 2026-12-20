# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-20

### Added
- **CLA Lifecycle Invariants & Per-Peer Connectivity (ADR-0026)**: Unified dormant startup, pause/disable teardown, lossless config persistence, live alias/peer edits under session lock, bounded TCPCLv4 backoff, per-peer connectivity state tracking (`ClaManager`), and live cockpit peer status display.
- **Process-Policy Trust Boundary & Modem/CAT Probing**: Added external modem and `rigctld` process-policy trust boundary, availability probing, and WebUI supervision.
- **TOML Configuration Tooling & Default UDS gRPC (ADR-0006)**: Added `dtnpm convert-config` (YAML/JSON to TOML), defaulted `generate-config` to TOML, exposed `/api/v1/config?format=toml`, and enabled default Unix domain socket auto-binding and client auto-discovery.
- **HQFBP Contact Execution & LTP Interoperability**: Wired `ContactCoordinator` / `ContactExecutionEndpoint` for HQFBP (ADR-0008), added persistent per-engine LTP session counters across restarts, derived default LTP Engine ID from BPv7 EID in WebUI, and added ION-DTN interoperability documentation.
- **Legacy SQLite Storage Migration**: Automatic migration of legacy Hardy SQLite metadata databases on launch.
- **WebUI Modernization**: Upgraded frontend stack to Vite 8, Preact 11, Tailwind CSS 4, and TypeScript 7; replaced UI emojis with zero-dependency Lucide icons; unified shared `@dtnpm/*` Vite aliases with deterministic cross-repo parity and ADR invariant gates; refreshed documentation screenshots.

### Changed
- **Static Release Packaging (ADR-0017)**: Unified static `musl` / `+crt-static` release archives with `bin/` layout and bundled `dtnatlas`.
- **Mercury ARQ & Cron Defaults**: Aligned Mercury ARQ defaults (`180s` connect, `60s` grace, `120s` idle), standardized `mn` duration notation and 5-field cron expressions, and removed the legacy background expiration reaper per ADR-0016.

### Fixed / Hardened
- **Security & Fail-Closed Defaults**: Hashed IAM session tokens before SQLite storage, enabled `PRAGMA foreign_keys`, guarded non-loopback WebUI against `AuthMode::None`, defaulted gRPC to loopback with auth enabled, enforced atomic `0600` wizard config writes, rejected disallowed URI schemes in `dtnpm-app-basket` SSRF checks, treated CBOR bundle parse errors as `Invalid` instead of `Unsigned`, emitted `VerifyPolicy::Warn` logs consistently across services/CLIs, and upgraded `serde_json` (`1.0.157`), `rusqlite` (`0.43`), and `vite` (`CVE-2026-140097`).
- **CLA, Routing & Module Fixes**: Fixed Mercury paused-inbound abort control socket, CSCL keepalive reset, directional MRU clamping, LTP `HalfDuplexPacer` session matching and dynamic route withdrawal, HQFBP duplicate chunk accounting, `Origin::Recovered` Rego ingress handling, PWA service worker caching/notifications, SSE-aware Chat polling, and SenML post-commit metric caching.

## [0.3.0-rc.3] - 2026-12-06

### Added
- **Atlas Composite Neighbor Directory & `dtnatlas` CLI (ADR-0025)**: Added persistent `HeardStore` and `AtlasDirectory` (`dtnpm-core`), built-in `DtnpmAtlasService` (`dtn://<node>/atlas`) with Text/CBOR codecs and BPSec/rate-limit enforcement, `dtnatlas` CLI, `/api/v1/atlas` WebUI (`AtlasView`) with editable Target Peer dropdown, Mercury `MONITOR ON` passive beacon/RF call parsing, and `input.heard` injection into Rego `dtn.routing`/`dtn.egress` (`RegoAtlasProvider`).
- **CSCL v02 & Mercury CLA Enhancements**: Implemented `draft-f4jxq-dtn-cscl-02` framing and link control, deferred disconnect drain (`until_drained`), HF timers, compact `HELLO`, telemetry bridge, `--ui` launcher, and defaulted manual CLA contact window duration to `180s`.
- **Chat Routing Options & Outbound gRPC Mirroring**: Added `hop_limit`, `aprs_path`, `spray_quota`, and `status_reports` options to the Chat API/UI and generic bundle sender, and enabled outbound gRPC CLA chat bundle mirroring into local storage and SSE.
- **Workspace Build & Documentation Gates**: Added recursive `scripts/fetch-deps.sh` and `Makefile` deps/build targets, plus `scripts/check-doc-links.py` integrated into `check-security.sh` pre-commit gates across all repositories.

### Fixed / Hardened
- **Security & Dependencies**: Migrated `rustls` from `ring` to `aws-lc-rs` (`>= 0.23.48`), dropped unused CLI TLS/`ring` dependencies, and updated `pin-project-lite` to `0.2.19` across repositories.
- **Atlas & Mercury Monitor Hardening**: Resolved `HeardStore` lock deadlock, bounded CBOR/SQLite/reply sizes, added `UnregisterGuard` and concurrency semaphore in WebUI Atlas queries, validated untrusted RF fields, gated `MONITOR ON` on `monitor_beacons`, and ignored idle `WRONG` responses on legacy Mercury TNCs.
- **Release CI & Documentation**: Fixed cross-platform `protoc`/`zigbuild` setup in `dtnpm-app-basket` release workflow and repaired broken documentation links across repositories.

## [0.3.0-rc.2] - 2026-12-04

### Added
- **CLA Runtime Supervisor & Live Cockpit (ADR-0024)**: Added unified CLA lifecycle management (`ClaRuntimeHandle`, `HamClaEngineFactory` hot-reload), Live Cockpit WebUI, CAT `rigctld` telemetry/PTT control, KISS `SetHardware` abstraction, and manual contact window opening across CLAs.
- **Multi-Instance `file-cla` & Pre-Flight Validator (ADR-0023)**: Added `hardy-file-cla` multi-instance support with APRS aliases, `dtnpm check-config` dry-run validator, and startup sweep / corrupt-bundle disposal handling.
- **Built-in `ansrvr` & Route-Free Mesh Replies**: Wired `AnsrvrService` with expiry pruning, added TREB traceback replies (`dtnping`, `echo`, `dtntrigger` `DTN_RETURN_PATH`), and route-free APRS / Spray-and-Wait forwarding.
- **Profiles & Radio Examples**: Added the minimal `station` Cargo feature profile and `STATA`/`STATB` ESP-NOW KISS example configurations for LTP and HQFBP.
- **Uniform UTC WebUI Timestamps**: Added a `Time (UTC)` column to the Rego Decision Audit Log and standardized all WebUI timestamps and labels to UTC.

### Fixed / Hardened
- **CAT `rigctld` Connection Stability**: Switched `RigctldClient` to a persistent connection to eliminate connect/disconnect churn.
- **`file-cla` & Supply-Chain Security**: Enforced `0700` spool directory creation, strict path boundaries (`HOME`, cwd, station dir, root), default `64 MiB` max bundle size cap, and upgraded `url` (`RUSTSEC-2026-0592`).
- **BPA Recovery & Test Teardown**: Attached Rego SQLite storage prior to BPA recovery and migrated integration tests to graceful `HamServer::cancel_token()` shutdown (eliminating `TaskPool` `SIGABRT` races).

## [0.3.0-rc.1] - 2026-11-20

### Added
- **OPA/Rego Routing & Filtering (`dtnpm-mod-rego-routing`)**: Integrated Rego policy routing (`RegoRib`, `ObservedCla`, `RegoRoutingConfig`) into `desktop` and `webui-remote` profiles, with APRS path, hop limit, and Spray-and-Wait options in `dtnsend` and extension block display in `dtnprint`.
- **IAM & Access Control**: Added local Argon2id operator accounts (`dtnpm user`), Bearer API tokens (`dtnpm token`), gRPC security gateway, Unix Domain Socket support, and reverse-proxy SSO configuration in `dtnpm init`.
- **CLA Operations Guides**: Added step-by-step setup and operations guides for Mercury Connected ARQ (`docs/cla-mercury-arq.md`) and LTP over Mercury Broadcast KISS (`docs/cla-mercury-broadcast-ltp-kiss.md`), plus updated WebUI screenshots in `README.md`.

### Changed
- **Rebranded to DTN Postmaster (`dtnpm`)**: Updated WebUI, CLI wizard, example configurations, `QUICKSTART.md`, and screenshots from `DTN HdyHam` / `dtn-hdy-ham` to **DTN Postmaster** / `dtnpm`.
- **Default Config & Data Paths**: Updated default user configuration path to `~/.config/dtnpm/` (`config.yaml` / `config.toml`), system path to `/etc/dtnpm/`, and default storage directory to `~/.local/share/dtnpm`.
- **Cargo Feature Profiles**: Renamed the default `emcom` feature profile to `desktop`.
- **Release Packaging**: Bundled `web/dist`, `CHANGELOG.md`, and `docs/cla-mercury-*.md` into `.tar.gz` and `.zip` release archives.

### Security
- **CRA & OWASP Hardening (ADR-0022)**: Enforced gRPC registration gate, hardened CLI tools and `dtnpm.service` (`User=dtnpm`, `ProtectSystem=strict`, `ProtectHome=true`, `NoNewPrivileges=true`), and integrated CI/release security checks (`gitleaks`, `cargo-audit`, `cargo-deny`, CycloneDX SBOM).

## [0.2.0] - 2026-11-08

### Added

#### `dtn-hdy-ham` Daemon
- **Standalone Amateur Radio BPA Daemon**: Tailored BPv7 Delay-Tolerant Networking node daemon for amateur radio operators.
- **Embedded Web Management UI & PWA**: Responsive web dashboard built with Preact and Tailwind CSS, featuring PWA offline caching, mobile bottom navigation, and bundle inspector.
- **SenML Telemetry Gateway & Open MCT Dashboard (RFC 8428)**: Ingestion of CBOR/JSON SenML telemetry packs, SQLite timeseries storage, and live NASA Open MCT telemetry visualization.
- **BPSec Security & Keystore (RFC 9172)**: Integrated Block Integrity Block (BIB) signer and verifier using HMAC-SHA256 with EID pattern matching and access control.
- **Chat, Voice Notes & File Transfer**: Delay-tolerant text messaging with adjustable lifetime presets, RFC 7845 Ogg/Opus voice notes, and payload file transfers.
- **Dynamic Routing & Peering**: Gateway peering coordinator supporting unencrypted Hamnet TCPCLv4 (`require-tls: false`) and dynamic static routing.
- **Interactive First-Time Setup Wizard**: `dtn-hdy-ham init` command for guided node configuration.
- **Real-Time SSE Event Stream**: Server-Sent Events endpoint and live log console with visual filtering and levels.

#### Convergence Layer Adapters (CLAs)
- **`hardy-ltp` & `hardy-ltp-cla`**: Pure Rust sans-I/O implementation of the Licklider Transmission Protocol (RFC 5326 / RFC 7122), KISS TNC framing, half-duplex dwell pacing, and leaky-bucket token rate limiter.
- **`hardy-hqfbp-cla`**: Hamradio Quick File Broadcasting Protocol CLA with Reed-Solomon FEC, CRC32/CRC16 verification, chunk fragmentation, and KISS pacing.
- **`hardy-mercury-cla`**: Mercury connected ARQ mode CLA and contact coordinator for reliable packet radio contacts.
- **`cla-commons`**: Shared token-bucket / leaky-bucket pacing and half-duplex link modeling utilities.

#### BPv7 CLI Utilities Suite
- **`dtnsend`**: Simple bundle transmission utility supporting payload pipes and metadata flags.
- **`dtnprint`**: Bundle receiver displaying payload contents and header details.
- **`dtnquery`**: Bundle inspection and database status query client.
- **`dtntrigger`**: Event-driven bundle receiver executing shell commands upon bundle receipt.
- **`dtnping`**: Delay-tolerant ping utility measuring RTT over DTN hops.
- **`dtnfiles`**: Out-of-band file distribution client.
- **`dtnforward`**: Store-and-forward bundle relaying service.
- **`dtnbib`**: BPSec Block Integrity Block cryptographic validator.
- **`dtnbasket` & `dtnbasket-cli`**: Delay-tolerant resource proxy service and client (draft-f4jxq-dtn-basket-00).
- **`hdy-stats`**: Metrics collector and status tailing utility.

#### CI/CD & Multi-Platform Distribution
- **Automated Multi-Platform Packaging**: GitHub Actions release workflow assembling standalone static distributions:
  - Linux `x86_64-unknown-linux-musl` (fully static)
  - Linux `aarch64-unknown-linux-musl` (cross-compiled static)
  - Windows `x86_64-pc-windows-msvc`
  - macOS `universal` (arm64 + x86_64 combined binary)
- **Software Bill of Materials (SBOM)**: Automated SPDX and CycloneDX SBOM generation.

### Fixed
- Fixed missing web dist assets in release archives and automated relative static directory discovery.
- Fixed encoding deserialization validation in `hardy-hqfbp-cla`.
- Removed broken symlink `examples/dtnsend` preventing Windows and macOS release packaging.
- Hardened CI and Release pipelines with Protoc download fallback and SBOM error tolerance.
- Addressed security, accessibility, and OWASP recommendations in the web frontend.

---

## [0.1.0] - 2026-08-16

### Added
- Initial project skeleton and `dtn-fortune` utility.
