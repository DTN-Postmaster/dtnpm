# ADR 0002: `secrecy` CLI Secret Hygiene, Bounded In-Memory Resources, and CI Hardening

- **Status:** Accepted
- **Date:** 2026-12-31
- **Scope:** `dtnpm` (`src/lib.rs`, `src/main.rs`, `src/wizard.rs`, `src/server.rs`, `src/atlas_service.rs`, `src/bin/*`, `scripts/check-security.sh`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`)
- **Reference:** `dtnpm-core/adr/0007-bounded-resources-secrecy-and-ci-hardening.md`

## Context

`dtnpm-core` ADR 0007 (`dtnpm-core/adr/0007-bounded-resources-secrecy-and-ci-hardening.md`) established shared application-security primitives across the `dtn-postmaster` ecosystem:

1. `dtnpm_core::{SecretString, SecretBox, ExposeSecret}` and `dtnpm_core::secure_fs` (`open_regular_nofollow`, `warn_if_permissive_mode`, `read_secret_file`, `resolve_cli_token`, `DEFAULT_MAX_TOKEN_FILE_BYTES`) for symlink-safe, FIFO-safe, bounded, `Debug`-redacted, zeroizing secret ingestion.
2. `dtnpm_core::bounded::{BoundedVecDeque, BoundedSet}` for panic-free, DoS-resilient queues and deduplication sets.
3. Hardened GitHub Actions CI workflows and local/CI static workflow auditing via `zizmor`.

`dtnpm` ships 11 CLI binaries, the station BPA server, and release/CI workflows that directly ingest bearer tokens, IAM passwords, BPSec key files, and peer-triggered state.

## Decision

1. **`secrecy` & `secure_fs` Migration across `dtnpm` CLI and Server:**
   - Re-export `ExposeSecret`, `SecretBox`, `SecretString`, `bounded`, and `secure_fs` from `dtnpm`.
   - Delegate `dtnpm::resolve_bearer_token` to `dtnpm_core::secure_fs::resolve_cli_token(..., DEFAULT_MAX_TOKEN_FILE_BYTES)`, preferring `--token-file` over inline `--token` / `DTN_HDY_TOKEN`, rejecting symlinks/FIFOs/oversized/empty files, and warning on permissive Unix file modes (`mode & 0o077 != 0`).
   - Migrate CLI bearer tokens (`--token`), IAM user passwords (`dtnpm user add` / `passwd`, `wizard`), API token generation output, and inline BPSec signing/verification keys (`--sign-key`, `--verify-key`) across all CLI binaries (`dtnpm`, `dtnatlas`, `dtnbib`, `dtnfiles`, `dtnforward`, `dtnping`, `dtnprint`, `dtnsend`, `dtntrigger`, `hdy-stats`) to `SecretString` / `ExposeSecret`, and redact `dtnquery` PostgreSQL `database-url` in `Debug` output.
   - Validate sensitive key/keystore files (`--keystore`, `--sign-key-file`, `--verify-key-file`, station `keystore.toml`, and SQLite pre-migration backup sources) with `open_regular_nofollow` and `warn_if_permissive_mode` (plus a 64 KiB cap for CLI key/keystore files).

2. **Bounded In-Memory Collections:**
   - Replace `DtnpmAtlasService`'s global reply rate-limit window `VecDeque<Instant>` with `BoundedVecDeque<Instant>`.
   - Replace `dtnping`'s `replied` `HashSet<u32>` with `BoundedSet<u32>` and cap per-ping recorded `path_hops` using `BoundedVecDeque<PathHop>` to prevent memory growth from status-report floods.

3. **CI & Security-Gate Hardening:**
   - Add `zizmor --offline .github/workflows` as step `[10/10]` in `scripts/check-security.sh` with `--staged-only` filtering, failing in CI or full `--strict` runs if `zizmor` is absent or reports findings, and emitting `[WARN]` locally when absent.
   - Harden `.github/workflows/ci.yml` and `.github/workflows/release.yml` with workflow-level `concurrency` (`cancel-in-progress: true`), workflow-level `permissions: {}` paired with least-privilege per-job `permissions` (`contents: read`, or `contents: write` strictly on `publish-release`), `step-security/harden-runner` (`egress-policy: audit`) pinned by full commit SHA as the first step of every job, `persist-credentials: false` on every `actions/checkout`, SHA-256 verification plus caching for `protoc`, `gitleaks`, and `zizmor` v1.33.1 in `ci.yml`, and cache-free SHA-256-verified release builds in `release.yml` to prevent cache-poisoning attacks.

## Consequences

- CLI arguments and service state no longer expose bearer tokens, passwords, signing keys, or database credentials in `Debug` output and zeroize secret buffers on drop.
- Secret-file ingestion deterministically rejects symlinks, FIFOs, and oversized files across both server and CLI utilities.
- Every CI and release job enforces minimal `GITHUB_TOKEN` permissions, egress auditing, verified third-party tool archives, and automated `zizmor` static analysis.
