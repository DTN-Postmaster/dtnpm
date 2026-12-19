# ADR 17: Unified Static Release Packaging and Out-of-the-Box Distribution

## Status
Accepted (Amended — P2-05 unified `dtnpm` static archive layout, `bin/`, `dtnatlas`, and `musl`/`+crt-static` cross-compilation)

## Context
Deploying DTN applications across diverse radio stations, remote repeaters, and field laptops requires reproducible, zero-dependency static binaries and coherent software distributions.

Previously:
1. `dtn-hdy-ham` had an experimental packaging workflow (`.github/workflows/package-ham.yml`) producing an isolated archive without essential CLI utilities.
2. The core command-line utilities in `src/bin/` (`dtnatlas`, `dtnbib`, `dtnfiles`, `dtnforward`, `dtnping`, `dtnprint`, `dtnquery`, `dtnsend`, `dtntrigger`, `hdy-stats`) were not all distributed together as precompiled static release assets.
3. Users downloading a release package lacked immediate onboarding assets (ready-to-use configuration templates, quickstart guide, systemd service units), creating friction for new operators.
4. Linux ARM64 (AArch64), a dominant architecture in amateur radio (Raspberry Pi 3/4/5 running 64-bit OS), needed first-class static packaging.
5. After the workspace modularization into `dtnpm` and sibling crates, the Basket gateway and client (`dtnbasket`, `dtnbasket-cli`) moved into their own repository ([`dtnpm-app-basket`](https://github.com/DTN-Postmaster/dtnpm-app-basket)) with an independent release workflow, while `dtnatlas` was added to `dtnpm` ([ADR 25](0025-atlas-neighbor-directory-and-dtnatlas.md)).

## Decision

> **Amended (P2-05 Reconciliation):** Rather than splitting `dtn-hdy-ham` and `dtn-hdy-utils` into two overlapping archives, `dtnpm` publishes a single **unified versioned `dtnpm` release archive** per platform containing the `dtnpm` daemon, all 10 bundled CLI utilities (including `dtnatlas`), precompiled WebUI assets, onboarding templates, documentation, and examples. `dtnbasket` and `dtnbasket-cli` are packaged independently in [`dtnpm-app-basket`](https://github.com/DTN-Postmaster/dtnpm-app-basket).

We establish a unified, automated multi-platform static packaging and release pipeline in `.github/workflows/release.yml`:

### 1. Unified `dtnpm` Distribution Package
Each platform release produces a single coherent archive named `dtnpm-<version>-<platform>.<ext>` (`.tar.gz` on Linux/macOS, `.zip` on Windows), where `<version>` is the SemVer string without leading `v` (from the `v*` Git tag on tag pushes, or `[package].version` in `Cargo.toml` on manual `workflow_dispatch` runs).

- **Binaries included in `bin/`** (all 11 `[[bin]]` targets declared in `Cargo.toml`, with `.exe` on Windows):
  - `dtnpm` — Main DTN BPv7 node daemon, interactive setup wizard (`dtnpm init`), Web UI server, and convergence layer engine.
  - `dtnatlas` — `/atlas` neighbor, alias, and contact directory query CLI ([ADR 25](0025-atlas-neighbor-directory-and-dtnatlas.md)).
  - `dtnbib` — BIBE bundle decapsulator.
  - `dtnfiles` — Incoming file bundle receiver.
  - `dtnforward` — BIBE bundle forwarder.
  - `dtnping` — BPv7 ping / RTT diagnostic tool.
  - `dtnprint` — Incoming textual bundle receiver.
  - `dtnquery` — Local bundle store query tool.
  - `dtnsend` — BPv7 bundle sender.
  - `dtntrigger` — Incoming bundle command trigger daemon.
  - `hdy-stats` — DTN statistics collector and responder.
- **Precompiled WebUI assets**:
  - `web/dist/` — Prebuilt Preact WebUI bundle (also embedded into the `dtnpm` binary).
- **Onboarding assets & documentation**:
  - [`QUICKSTART.md`](../QUICKSTART.md) — Step-by-step first-launch guide aligned with the `bin/` layout and default Web Dashboard address `http://127.0.0.1:8088`.
  - `config.example.toml` and `config.example.yaml` — Documented reference configurations matching the default Web Dashboard port `8088` and fail-closed gRPC defaults.
  - `dtnpm.service` (and legacy `dtn-hdy-ham.service`) *(Unix archives)* — Hardened systemd service unit templates ([ADR 22](0022-security-hardening-and-cra-compliance.md)).
  - `docs/cla-mercury-arq.md`, `docs/cla-mercury-broadcast-ltp-kiss.md` — Convergence layer setup guides.
  - `examples/` — Reference configurations, scripts, and E2E demonstrators.
  - `README.md`, `CHANGELOG.md`, `LICENSE.md`, `SECURITY.md`.
- **Out-of-repo companion packages**:
  - `dtnbasket` and `dtnbasket-cli` are built and packaged independently by [`dtnpm-app-basket`](https://github.com/DTN-Postmaster/dtnpm-app-basket).

### 2. Archive Structure
Every archive extracts into a versioned, self-contained root directory to avoid polluting the working directory:
```text
dtnpm-<version>-<platform>/
├── bin/
│   ├── dtnpm[.exe]
│   ├── dtnatlas[.exe]
│   ├── dtnbib[.exe]
│   ├── dtnfiles[.exe]
│   ├── dtnforward[.exe]
│   ├── dtnping[.exe]
│   ├── dtnprint[.exe]
│   ├── dtnquery[.exe]
│   ├── dtnsend[.exe]
│   ├── dtntrigger[.exe]
│   └── hdy-stats[.exe]
├── web/
│   └── dist/
├── docs/
│   ├── cla-mercury-arq.md
│   └── cla-mercury-broadcast-ltp-kiss.md
├── examples/
├── QUICKSTART.md
├── config.example.toml
├── config.example.yaml
├── dtnpm.service          # Unix archives only
├── dtn-hdy-ham.service    # Unix archives only
├── README.md
├── CHANGELOG.md
├── LICENSE.md
└── SECURITY.md
```

### 3. Target Architectures, Static Linking & Native C Cross-Compilation
Four release platforms are built:
1. `linux-x86_64`: Static `musl` libc (`x86_64-unknown-linux-musl`, `RUSTFLAGS="-C target-feature=+crt-static"`), cross-compiled via `cargo-zigbuild` and verified post-build to have zero dynamic `(NEEDED)` shared-library dependencies and no `PT_INTERP` loader.
2. `linux-aarch64`: Static `musl` libc for 64-bit ARM (`aarch64-unknown-linux-musl`, `RUSTFLAGS="-C target-feature=+crt-static"`), cross-compiled via `cargo-zigbuild` and verified post-build to be fully static.
3. `windows-x86_64`: Static MSVC runtime (`x86_64-pc-windows-msvc`, `RUSTFLAGS="-C target-feature=+crt-static"`), avoiding external Visual C++ Redistributable (`vcruntime140.dll`) dependencies.
4. `macos-universal`: Universal Mach-O binary combining `x86_64-apple-darwin` and `aarch64-apple-darwin` via `lipo` (linking against macOS system libraries as required by Darwin).

Target-scoped `+crt-static` flags for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, and `x86_64-pc-windows-msvc` are also declared in `.cargo/config.toml` without affecting native glibc Linux development builds (`x86_64-unknown-linux-gnu`) or macOS builds.

**Native C/Assembly Dependencies (`aws-lc-sys` & Bundled SQLite):**
- `dtnpm` links `aws-lc-sys` (via `rustls` `aws-lc-rs`, providing TLS 1.3 + post-quantum key exchange) and bundled SQLite (`rusqlite` / `libsqlite3-sys` with the `bundled` feature).
- On Linux `musl` targets, `cargo-zigbuild` supplies Zig's self-contained `musl` libc and Linux kernel headers (`zig cc` / `zig ar`), avoiding host glibc header leakage and missing `musl-gcc` kernel headers.
- The release workflow sets `AWS_LC_SYS_CMAKE_BUILDER=0` and `AWS_LC_SYS_STATIC=1` on Linux `musl` so `aws-lc-sys` builds its C/assembly sources (`aws-lc`, `s2n-bignum`, `jitterentropy`) statically via `CcBuilder` (`cc-rs` → `zig cc`) uniformly alongside `libsqlite3-sys`, while verifying `cmake` and `clang` availability on the runner as fallback tooling.
- On Windows `x86_64-pc-windows-msvc`, `cc-rs` and `libsqlite3-sys` automatically detect `+crt-static` (`CARGO_CFG_TARGET_FEATURE`) and compile with `/MT`, while `rustls` enables `aws-lc-rs/prebuilt-nasm` for Windows assembly routines.

### 4. Release Automation, SBOM & Checksums
- Orchestrated in `.github/workflows/release.yml` with SHA-1-pinned GitHub Actions and minimal `contents: read` workflow permissions (elevating to `contents: write` only in `publish-release`).
- Triggers:
  - **Tag push (`v*`)**: Builds all 4 platform archives, generates a CycloneDX SBOM (`sbom.cdx.json`), verifies per-archive `.sha256` checksums, generates a consolidated `SHA256SUMS` manifest, and automatically publishes a GitHub Release (marking tags containing `-` as `--prerelease`).
  - **Manual `workflow_dispatch`**: Runs the full multi-platform build, static-linking verification, packaging, per-archive `.sha256` generation, and SBOM job, uploading downloadable workflow artifacts for pre-release validation without publishing a GitHub Release.
- Published GitHub Release assets include:
  - All 4 versioned archives (`dtnpm-<version>-<platform>.tar.gz` / `.zip`).
  - Per-archive `<archive>.sha256` files (GNU `sha256sum -c`-compatible format on all platforms, including Windows).
  - Consolidated `SHA256SUMS` covering all archives and `sbom.cdx.json`.
  - CycloneDX SBOM (`sbom.cdx.json`).

## Consequences
- Operators receive a single, consistent, out-of-the-box `dtnpm` release archive whose `bin/` layout, binary list, Web Dashboard port (`8088`), and `QUICKSTART.md` instructions match end-to-end.
- Embedded and field operators on Linux (`x86_64` and Raspberry Pi `aarch64`) obtain fully static `musl` binaries verified in CI against accidental glibc/shared-library regressions, and Windows operators obtain static-CRT binaries without external MSVC runtime installers.
- Local glibc Linux development builds (`cargo build`, `cargo test`, `cargo clippy`, `cargo llvm-cov`) remain completely unaffected.
- `dtnpm-app-basket` evolves and releases independently without duplicating binaries across archives.
