# Bluetooth RFCOMM/SPP CSCL-02 Convergence Layer (`cscl-bluetooth`)

`dtnpm` embeds [`dtnpm-cla-cscl-bluetooth`](https://github.com/DTN-Postmaster/dtnpm-cla-cscl-bluetooth) under the `cla-bluetooth` Cargo feature (included in `desktop`). It exchanges BPv7 bundles over Bluetooth Classic RFCOMM/SPP using the symmetric CSCL-02 protocol ([`draft-f4jxq-dtn-cscl-02.md`](https://github.com/DTN-Postmaster/dtnpm-cscl/blob/main/draft-f4jxq-dtn-cscl-02.md)), enabling direct interoperability with **DTN-Android-Messenger** and other CSCL-02 peers.

## Prerequisites

- **Build**: `libdbus-1-dev` and `pkg-config` on Linux (required by `bluer`).
- **Runtime**: BlueZ (`bluetoothd`) running on the host with a powered Bluetooth controller, and paired/trusted peer devices (when `require-authentication = true`, the default).

```bash
bluetoothctl power on
bluetoothctl pair <PEER_MAC>
bluetoothctl trust <PEER_MAC>
```

## Configuration (`config.toml`)

```toml
[[clas]]
name = "bt0"
type = "cscl-bluetooth"
enabled = true
listen = true
require-authentication = true
max-sessions = 16
connect-timeout = "30s"
session-idle-close = "25s"

[clas.cscl]
local-mru = 16384
ack-enabled = true
ack-rto = "15s"
ack-max-retries = 3
keepalive-idle = "15s"
keepalive-max-retries = 3

[[clas.peers]]
mac = "04:29:2E:CF:DF:B4"
node-id = "dtn://f4jxq-15/"
enabled = true

[[routes]]
pattern = "dtn://f4jxq-15/**"
cla = "bt0"
next-hop = "dtn://f4jxq-15/"
```

## Key Parameters

| Field | Default | Description |
| --- | --- | --- |
| `adapter` | `None` | Optional BlueZ adapter name (e.g. `"hci0"`). Uses default adapter when omitted. |
| `spp-uuid` | `00001101-0000-1000-8000-00805f9b34fb` | Bluetooth Serial Port Profile (SPP) UUID. |
| `listen` | `true` | Accept inbound RFCOMM connections via BlueZ `ProfileManager1`. |
| `require-authentication` | `true` | Require Bluetooth link-layer pairing before accepting connections. |
| `max-sessions` | `16` | Maximum concurrent active RFCOMM sessions. |
| `session-idle-close` | `25s` | Close idle RFCOMM sessions to conserve peer battery. |
| `cscl.local-mru` | `16384` | Advertised CSCL-02 Maximum Receive Unit in `FRAME_HELLO`. |
