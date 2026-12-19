# Quickstart Guide — `dtnpm` (DTN Postmaster)

Welcome to **DTN Postmaster** (`dtnpm`), the Delay-Tolerant Networking (DTN) BPv7 Bundle Processing Agent tailored for amateur radio operators and field communication.

This release package contains self-contained binaries built with static C runtime linking on Linux (`musl` with `+crt-static`, requiring no external shared libraries) and Windows (`+crt-static`, requiring no Visual C++ Redistributable), and as a Universal (`x86_64` + `arm64`) binary on macOS.

---

## 1. Package Contents

Each archive extracts into a versioned self-contained directory `dtnpm-<version>-<platform>/`:

- `bin/` *(with `.exe` extension on Windows)*:
  - `dtnpm`: Main DTN BPv7 node daemon, interactive setup wizard (`dtnpm init`), Web UI server, and convergence layer engine.
  - `dtnatlas`: Query local or remote `/atlas` neighbor, alias, and contact directories over BPv7.
  - `dtnbib`: Receive and decapsulate Bundle-in-Bundle Encapsulation (BIBE) bundles.
  - `dtnfiles`: Save incoming BPv7 bundles to a directory with auto-detected file extensions.
  - `dtnforward`: Forward received BPv7 bundles wrapped in an outer BIBE bundle.
  - `dtnping`: Send BPv7 ping bundles and measure round-trip time.
  - `dtnprint`: Receive and print textual BPv7 bundles.
  - `dtnquery`: Query the local Hardy / DTN Postmaster bundle store.
  - `dtnsend`: Send BPv7 bundles from standard input or files.
  - `dtntrigger`: Execute a configured command when incoming bundles arrive on a service endpoint.
  - `hdy-stats`: Collect and respond to DTN node statistics queries.
- `web/dist/`: Precompiled static web assets for the web dashboard (also embedded in `dtnpm`).
- `config.example.toml`: Documented configuration template (TOML format).
- `config.example.yaml`: Documented configuration template (YAML format).
- `dtnpm.service` *(Unix archives)*: Hardened systemd service unit template for Linux systems (along with legacy `dtn-hdy-ham.service`).
- `docs/`: Convergence layer guides (`cla-mercury-arq.md`, `cla-mercury-broadcast-ltp-kiss.md`).
- `examples/`: Reference configurations, scripts, and E2E demonstrator files.
- `QUICKSTART.md`, `README.md`, `CHANGELOG.md`, `LICENSE.md`, `SECURITY.md`: Documentation, changelog, license, and security policy.

> **Note:** `dtnbasket` and `dtnbasket-cli` (DTN Basket gateway and client) are packaged independently in the [`dtnpm-app-basket`](https://github.com/DTN-Postmaster/dtnpm-app-basket) repository.

---

## 2. Fast Setup (30 Seconds)

### Step 2.1 — Configuration
You can either run the interactive setup wizard:
```bash
./bin/dtnpm init
```
Or copy the reference configuration and customize your callsign:
```bash
cp config.example.toml config.toml
# Edit config.toml with your favorite editor (e.g. nano config.toml)
```

### Step 2.2 — Start the Node
```bash
./bin/dtnpm -c config.toml
```

### Step 2.3 — Open the Web Dashboard
Open your web browser and navigate to:
```
http://127.0.0.1:8088
```
From the Web Dashboard, you can:
- **Chat**: Send and receive DTN messages in real-time with other stations.
- **Files**: Share files, inspect incoming payloads, and mark files as *Sticky*.
- **SenML**: Inspect normalized RFC 8428 telemetry metrics and history.
- **Station**: Manage links & radio CLAs, Atlas neighbors, RIB & Rego routing, BPSec keys, bundle storage, and live logs.

---

## 3. Using the Bundled CLI Tools

All bundled CLI tools connect to the local `dtnpm` gRPC interface (`127.0.0.1:50051` by default). When gRPC authentication is enabled (`[grpc.auth].enabled = true`, the fail-closed default), pass `--token-file <path>` (or set `DTN_HDY_TOKEN_FILE`) or connect over a protected Unix Domain Socket (`--socket <path>`).

### Send a Text Message or File (`dtnsend`)
```bash
# Send a simple text string from stdin:
echo "Hello over DTN!" | ./bin/dtnsend -r "dtn://peer.ampr.org/incoming"

# Send the contents of a file:
./bin/dtnsend -r "dtn://peer.ampr.org/incoming" /path/to/document.txt
```

### Listen for Incoming Bundles (`dtnprint`)
```bash
# Listen on service 'incoming' and print received textual bundle payloads to stdout:
./bin/dtnprint -s incoming
```

### Save Incoming File Bundles (`dtnfiles`)
```bash
# Listen on service 'files' and save received payloads into ./received-files:
./bin/dtnfiles -s files ./received-files
```

### Query Neighbor & Contact Directories (`dtnatlas`)
```bash
# Query the local node's /atlas directory:
./bin/dtnatlas --local

# Query a remote station's /atlas directory:
./bin/dtnatlas "dtn://peer.ampr.org/"
```

### Execute Scripts on Bundle Reception (`dtntrigger`)
```bash
# Run a custom shell command whenever a bundle arrives at 'dtn://<node>/alert':
./bin/dtntrigger -e alert -c "logger Received emergency DTN alert"
```

---

## 4. Running as a Background Systemd Service (Linux)

To run `dtnpm` continuously on Linux (e.g. Raspberry Pi or server):

1. Copy the binaries to your path (or keep them in `/opt/dtnpm/bin`):
   ```bash
   sudo cp bin/* /usr/local/bin/
   ```

2. Copy and customize configuration:
   ```bash
   sudo mkdir -p /etc/dtnpm
   sudo cp config.example.toml /etc/dtnpm/config.toml
   sudo nano /etc/dtnpm/config.toml
   ```

3. Install the systemd unit:
   ```bash
   sudo cp dtnpm.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now dtnpm
   ```

4. View logs:
   ```bash
   journalctl -u dtnpm -f
   ```
