# Agent Guide — `dtnpm`

## 🎯 Mission
Provide the standalone `dtnpm` BPA daemon, the interactive configuration assistant (`wizard`), the DTN command-line utilities (`dtnprint`, `dtnsend`, `dtnquery`, `dtntrigger`, `dtnping`, `dtnfiles`, `dtnforward`, `dtnbib`, `hdy-stats`), as well as the orchestration of convergence layers (`dtnpm-cla-ltp-kiss`, `dtnpm-cla-hqfbp-kiss`, `dtnpm-cla-mercury-arq`, `dtnpm-cla-cscl-bluetooth`, `dtnpm-cla-aprs-kiss`), WebUI modules (`dtnpm-web-core`, `dtnpm-mod-*`), and the Basket application (`dtnpm-app-basket`), interacting directly with `hardy`'s DTN BPv7 implementation.

---

## 📝 Documentation & User Interface Language

- **English by Default (Docs & UI)**:
  - **Documentation**: English must be used for all documentation, unless the file is suffixed with `.fr.md` or another language is explicitly requested in the prompt.
  - **User Interface (100% English)**: Every user-facing string in the WebUI (`dtnpm-web-core`, `dtnpm-mod-*`, `template-dtnpm-mod`) and CLI/error messages MUST be written in English — including navigation tabs, headings, form labels, placeholders, buttons, badges, `title` tooltips, `aria-label` attributes, status banners, `alert()`/`confirm()` prompts, and Playwright E2E test assertions. Never leave or introduce French or mixed-language copy in UI components or templates.
  - **GitHub-Valid Documentation Links**: All Markdown links must be valid once published on GitHub — never use `file://` URIs, OS-absolute paths, untracked/gitignored targets, or relative `../` paths that escape the repository root (use full `https://github.com/DTN-Postmaster/...` URLs for cross-repo references, and keep `#heading` anchors valid). Enforced in `pre-commit` via `./scripts/check-doc-links.py`.

## 🧭 WebUI Navigation & Sub-Tab Architecture

- **Global Navbar (`dtnpm-web-core/ui/src/components/Navbar.tsx`)**: Reserved strictly for top-level operational workflows (`NavTabId`: `'station' | 'chat' | 'files' | 'senml' | 'send'` — `Station`, `Chat`, `Files`, `SenML`, `Send Bundle`). Do **not** promote administrative, routing, filtering, security, storage, or diagnostic screens to the global navbar.
- **Station Sub-Tabs (`dtnpm-web-core/ui/src/components/ConfigView.tsx`)**: Station administration and routing/policy panels MUST live as sub-tabs under **Station** (`StationSubTab`) in the exact order: `Links & Radio` (`radio`) → `Atlas` (`atlas`) → `Routing (RIB)` (`routes`) → `Rego Routing` (`rego_routing`) → `BPSec Security` (`security`) → `Storage & Bundles` (`bundles`) → `Logs & Diagnostics` (`logs`) → `JSON Config` (`advanced`). Module-backed sub-tabs (such as `rego_routing`) must be capability-gated via `enabledModules` (`/api/capabilities`).
- **Shared Component Parity**: Shared UI primitives (`SecurityBadge.tsx`, `utils/markdown.ts`) live canonically in `dtnpm-web-core/ui/src/` (imported via `@dtnpm/web-core-ui/*`), while module views (`ChatView.tsx`, `FilesView.tsx`, `SenmlView.tsx`, `RegoRoutingView.tsx`) live canonically in `dtnpm-mod-*/ui/src/` (imported by `dtnpm-web-core/ui` via `@dtnpm/mod-*-ui` Vite aliases). Never duplicate these files across repos; enforced deterministically via `./scripts/check-parity.py` (and `make check-parity` at workspace root). Whenever `dtnpm-web-core/ui/src/` or linked module UI sources change, rebuild `dtnpm-web-core/ui/dist/` (`pnpm build`).

---

## 🛡️ Security Frameworks and Regulatory Requirements

Every agent and developer working on this repository MUST integrate the following requirements by design:

### 1. Cyber Resilience Act (CRA - EU Regulation 2024/2847)
- **Secure-by-Default**: All features must be configured in their most protective state by default.
- **Least Privilege and System Isolation**:
  - Strict `0600` / `0700` permissions on configuration files containing secrets (`config.toml`, keystores, tokens).
  - Systemd services (`dtnpm.service`, `dtn-hdy-ham.service`) running under an unprivileged user (`User=dtnpm`, `Group=dtnpm`) with active sandboxing (`ProtectSystem=strict`, `ProtectHome=true`, `NoNewPrivileges=true`, `RestrictSUIDSGID=true`, `StateDirectory=dtnpm`, `ConfigurationDirectory=dtnpm`).
- **Zero Secrets in Command Lines**:
  - NEVER force passing tokens or passwords via CLI arguments visible in `/proc/<pid>/cmdline`.
  - Systematically use `--token-file <PATH>` or environment variables (`DTN_HDY_TOKEN_FILE`, `DTN_HDY_TOKEN`), and `--password-stdin` for user administration commands.
- **Supply-Chain & VEX (Vulnerability Exploitability eXchange)**:
  - Any `cargo-audit` / `cargo-deny` security advisory must be immediately resolved or formally justified with a VEX document in `.cargo/audit.toml` and `deny.toml` (e.g., `RUSTSEC-2026-0459` marked `not_affected` because the SQLite session extension is unused).
  - Automatic generation of CycloneDX SBOM (`sbom.cdx.json`) and cryptographic checksums (`SHA256SUMS`) during releases.
  - Cryptographic pinning of CI dependencies: all GitHub Actions must be pinned by full 40-character SHA-1 hash with minimal permissions block `permissions: contents: read`.
- **Vulnerability Disclosure Policy**: Documented and kept up to date in [SECURITY.md](SECURITY.md).

### 2. OWASP (Top 10 / ASVS / API Security)
- **A01 Broken Access Control & IAM**:
  - The local gRPC gateway uses a secure registration gate (`GrpcRegistrationGate` / `GuardedBpaRegistration`) preventing any TOCTOU race window at startup.
  - PBAC (Policy-Based Access Control) via the Rego engine and strict role isolation (`operator`, `admin`).
- **A02 Cryptographic Failures**:
  - Systematic use of SHA-256 for digests (banning SHA-1 for integrity).
  - Strict BPSec (RFC 9172) verification by default: rejection of unsigned bundles or bundles with unknown keys.
- **A03 Injection & Sanitization**:
  - Strict sanitization of input strings, endpoint identifiers (EIDs), amateur radio callsigns (`[A-Z0-9/-]+`), and filenames (stripping path traversals `..`, dangerous characters, and enforcing length limits).
  - Shell-less subprocess execution (`tokio::process::Command::kill_on_drop(true)` with bounded timeout, vectorized arguments, and `--` separator).
- **A05 Security Misconfiguration & Explicit Opt-In**:
  - Enabling insecure behavior or degraded modes (e.g., unsigned network links, disabling gRPC authentication in lab environments, generic RF callsign `N0CALL`, allowing private addresses) is ONLY allowed if the user EXPLICITLY requests it (e.g., `--allow-unauthenticated-udp`, `--allow-unidentified-rf`, `--allow-third-party-report-to`).

---

## 🦀 Rust Engineering Best Practices

1. **Zero Panic / Zero Unwrap Rule**:
   - Production code (`src/lib.rs`, `src/main.rs`, `src/bin/*.rs`) MUST be 100% free of `.unwrap()`, `.expect()`, and `panic!` macro invocations.
   - Use error propagation `?`, `.ok_or_else()`, or `thiserror` / `anyhow` error types.
   - Strict linter enforced in CI and pre-commit: `-D warnings -D clippy::unwrap_used -D clippy::panic`.
2. **Architecture Process and Traceability (ADR) & Deprecation Discipline**:
   - Any architectural decision, protocol evolution, or component addition MUST be documented in the `adr/` directory as a numbered Architectural Decision Record, and indexed in [adr/README.md](adr/README.md).
   - **ADR Superseding & Deprecation Discipline**: Whenever an ADR supersedes a previous mechanism (e.g., ADR 16 replacing the background expiration reaper with synchronous 4-tier LRU eviction), immediately delete or mark `#[deprecated]` the old entrypoint in the same commit, forbid `#[allow(deprecated)]` in production `src/`, update stale log/UI copy/docs, and add both a regression test and a deterministic check in `./scripts/check-adr-invariants.py`.
3. **Robustness and Resource Bounding**:
   - Always bound memory allocations, stream reads (`.take()`), concurrent process semaphores, and peer tracking tables.
   - Prevent Denial-of-Service (DoS) attacks via memory exhaustion (OOM) or CPU saturation.
4. **Mandatory Test Authoring (Non-Regression Policy)**:
   - **No feature or bugfix is complete without tests**:
     - Every new Rust module, codec, store, or DTN service MUST include unit tests AND an end-to-end integration test covering every exposed HTTP verb (`GET`/`POST`/`PUT`/`DELETE`) and DTN service endpoint (including `dtn://`-only stations, not just `ipn:`).
     - Every new WebUI view, sub-tab, form, popover, or interactive control MUST add or extend a Playwright E2E spec in `../dtnpm-web-core/ui/tests/` asserting every rendered section and interactive flow, and `pnpm test:e2e` MUST be run before completion.
     - Every bugfix MUST include a regression test reproducing the root cause.

---

## ⚡ Critical Verification Commands

Before ANY task finalization or commit proposal, you must run:

- **Formatting**: `cargo fmt --all -- --check`
- **Security & Quality Linter**: `cargo clippy --offline --workspace --lib --bins -- -D warnings -D clippy::unwrap_used -D clippy::panic`
- **Full Tests**: `cargo test --offline --all-targets`
- **Build Profiles**:
  - `cargo check --offline --no-default-features --features "amsat"`
  - `cargo check --offline --no-default-features --features "node-headless"`
  - `cargo check --offline --no-default-features --features "webui-remote"`
  - `cargo check --offline --no-default-features --features "minimal"`
- **WebUI Build & E2E Tests** (when modifying WebUI components or UI modules):
  - `pnpm build` and `pnpm test:e2e` inside `../dtnpm-web-core/ui` (and `pnpm test:e2e` in modified `../dtnpm-mod-*/ui` directories with Playwright suites)
  - Verify zero non-English UI strings remain across touched `.ts`/`.tsx`/`.html` files and Playwright assertions
- **Full Security Audit**: `./scripts/check-security.sh --strict`
- **ADR & Anti-Regression Invariants**: `python3 ./scripts/check-adr-invariants.py .`
- **Cross-Repo UI & Script Parity**: `python3 ./scripts/check-parity.py` (or `make check-all` at workspace root)
- **Documentation Links**: `python3 ./scripts/check-doc-links.py .` (or `make check-links` at workspace root)
- **Code Coverage**: `./scripts/check-coverage.sh --summary-only`
- **Install Local Git Hooks**: `./scripts/install-hooks.sh` (or `make install-hooks` at workspace root)

---

## 🗺️ Organization Map & Project Repository Layout

- `src/`: Standalone `dtnpm` BPA daemon, `wizard` assistant, gRPC security gateway, and CLI binaries in `src/bin/`.
- `../dtnpm-core`: Core data models, internal gRPC client (`create_remote_bpa`), PBAC IAM gateway, BPSec keystore, contact-plan scheduling.
- `../dtnpm-cscl`: Shared CSCL-02 (`draft-f4jxq-dtn-cscl-02`) COBS framing, CRC-16, and async session.
- `../dtnpm-web-core`: Axum HTTP/Web gateway, `WebModule` interface, IAM authentication, proxying, and secure Preact UI components.
- `../dtnpm-cla-ltp-kiss`: LTP convergence layer (RFC 5326 / RFC 7122) and UDP/KISS gateway.
- `../dtnpm-cla-hqfbp-kiss`: HQFBP radio convergence layer over KISS TCP/Serial/UDP with FEC error correction.
- `../dtnpm-cla-mercury-arq`: Mercury ARQ connected HF radio convergence layer.
- `../dtnpm-cla-cscl-bluetooth`: Bluetooth RFCOMM/SPP CSCL-02 convergence layer.
- `../dtnpm-cla-aprs-kiss`: APRS/AX.25 over Direwolf KISS TCP convergence layer (Phase 1 `/chat` + Phase 2 SenML ingress with `dtn.aprs.ingress` Rego policy).
- `../dtnpm-mod-chat`: BPSec-secured DTN instant messaging WebUI application module.
- `../dtnpm-mod-files`: DTN file sharing and transfer WebUI application module with quota controls.
- `../dtnpm-mod-rego-routing`: OPA/Rego bundle filtering and dynamic routing WebUI module (Station sub-tab).
- `../dtnpm-mod-senml`: SenML (RFC 8428) telemetry collection and visualization WebUI application module.
- `../dtnpm-app-basket`: Daemon (`dtnbasket`) and CLI (`dtnbasket-cli`) for the DTN Basket protocol with SSRF mitigation.
- `adr/`: Architecture Decision Records registry (ADRs).
- `agent_docs/`: Technical deep-dive documentation for autonomous agents.
- `examples/`: Reference configurations, notification scripts, and demonstrators.
- `scripts/`: Security validation scripts (`check-security.sh`), coverage (`check-coverage.sh`), and Git hooks.

---

## 📚 Documentation Index

1. [agent_docs/conventions.md](agent_docs/conventions.md): Naming conventions, I/O streams, time handling, and Zero-Unwrap rules.
2. [agent_docs/testing_guidelines.md](agent_docs/testing_guidelines.md): Integration testing strategy, offline mocks, and coverage.
3. [agent_docs/architecture.md](agent_docs/architecture.md): System architecture, secure gRPC gateway, and data flows.
4. [agent_docs/deployment.md](agent_docs/deployment.md): Secure deployment guide with systemd (CRA sandboxing).
5. [adr/README.md](adr/README.md): Index of all Architectural Decision Records.
6. [SECURITY.md](SECURITY.md): Security policy and vulnerability disclosure process.
