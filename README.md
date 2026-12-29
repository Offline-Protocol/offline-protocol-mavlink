<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Offline-Protocol/offline-protocol-sdk/0f8df3f605ef7780cda600639d70e7d3983f92fc/docs/assets/logo-white.png">
    <img src="https://raw.githubusercontent.com/Offline-Protocol/offline-protocol-sdk/0f8df3f605ef7780cda600639d70e7d3983f92fc/docs/assets/logo-black.png" width="120" alt="Offline Protocol logo">
  </picture>
</p>

# Offline Protocol MAVLink Bridge

> Exchange MAVLink telemetry and commands between vehicle and ground networks over a bandwidth-limited IP link.

[![CI](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/ci.yml?query=branch%3Amain)
[![release v0.1.4](https://img.shields.io/badge/release-v0.1.4-orange.svg?logo=github)](https://github.com/Offline-Protocol/offline-protocol-mavlink/releases/tag/v0.1.4)
[![crates.io offline-protocol-mavlink](https://img.shields.io/crates/v/offline-protocol-mavlink.svg?logo=rust&label=crates.io)](https://crates.io/crates/offline-protocol-mavlink)
[![Rust SDK v0.36.0](https://img.shields.io/badge/Rust%20SDK-v0.36.0-orange.svg?logo=rust)](https://crates.io/crates/offline-protocol/0.36.0)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only%20or%20Commercial-blue.svg)](#license)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS-lightgrey.svg)](#install)

One bridge runs on the companion computer and another at the ground station.
Each presents a local MAVLink interface, so integrators can retain the existing flight controller and ground software while setting traffic priorities for the link.

**Licensing** — [AGPL-3.0-only](LICENSE) or a [commercial agreement](#license) with Offline Protocol, Inc.

## Features

- **MAVLink 1 and 2** — Forward the original frame bytes, including MAVLink 2 signatures and extension fields.
- **Local Connections** — Connect a flight controller over serial, UDP or TCP and use QGroundControl, Mission Planner or MAVProxy on the ground ([setup guide](docs/INTEGRATION.md)).
- **Message Routing** — Route traffic by system and component ID so multiple vehicles can share a ground station.
- **Traffic Priority** — Send commands, acknowledgments, mission transfers and parameter exchanges ahead of telemetry.
- **Telemetry Rates** — Keep the newest sample for each message and vehicle. Set individual rates for HEARTBEAT, ATTITUDE and other messages ([configuration](docs/CONFIGURATION.md)).
- **Bandwidth Limits** — Set a byte budget for each peer and batch frames to reduce overhead ([sizing guide](docs/CONFIGURATION.md#sizing-the-budget)).
- **Delivery and Expiry** — Retry traffic that needs an acknowledgment within a time limit, suppress duplicate batches and wait briefly for missing batches ([ordering](docs/ARCHITECTURE.md)).
- **End-to-End Encryption** — The [Offline Protocol SDK](https://github.com/Offline-Protocol/offline-protocol-sdk) encrypts batches with MLS between the two bridges.
- **Relay Support** — Let an intermediate bridge forward encrypted traffic without granting it access to the MAVLink data ([example](examples/relay.toml)).
- **Simulation** — Validate the message path with a simulated pymavlink vehicle or ArduPilot SITL ([quick start](#quick-start)).

> **Link limits** — Commands can arrive late, and a missing acknowledgment leaves the outcome uncertain. Use a separate low-latency link for manual stick control and video. See [Limits](#limits).

## Integration assessment

The bridge uses the published [MAVLink common](https://mavlink.io/en/messages/common.html) and [ArduPilotMega](https://mavlink.io/en/messages/ardupilotmega.html) definitions. It routes frames by system and component ID, applies delivery policies and preserves the original frame bytes. It can carry commands, missions and unknown dialect messages. The [mesh envelope](docs/ARCHITECTURE.md) is specific to this bridge. Enforce command authorization at the endpoints.

Measure acknowledgment times and expired messages at the expected packet loss and latency. CI covers simulated vehicles and ArduPilot SITL. Validate the target controller, radio and ground station together before deployment.

[Integration guide](docs/INTEGRATION.md) · [Security model](#security-model) · [Test coverage](#what-is-tested) · [Validation gaps](#not-yet-tested)

## Install

| Platform | Package | Install |
|---|---|---|
| Linux x86_64, arm64 or armv7 | [Release archive](https://github.com/Offline-Protocol/offline-protocol-mavlink/releases/tag/v0.1.4) | Unpack the tarball and add its directory to `PATH` as in the [quick start](#quick-start). |
| Debian or Ubuntu on amd64, arm64 or armhf | [Debian package](https://github.com/Offline-Protocol/offline-protocol-mavlink/releases/tag/v0.1.4) | For arm64, run `sudo apt install ./op-mavlink_0.1.4-1_arm64.deb` after downloading it. |
| macOS or Linux | [crates.io](https://crates.io/crates/offline-protocol-mavlink) | With Rust 1.89 or newer, run `cargo install offline-protocol-mavlink --version 0.1.4 --locked` (installs `op-mavlink`). To build a checkout instead, see [building the bridge](#building-the-bridge). |

The release archives include the binary, systemd unit, examples, documentation and quick start scripts.
The Debian package installs `/usr/bin/op-mavlink`, creates the `op-mavlink` user in `dialout` and writes
`/etc/op-mavlink/op-mavlink.toml` and `/etc/op-mavlink/store-key.env` (mode 0600 for the key).
The `op-mavlink.service` unit stays inactive until you start it. Check downloads against `SHA256SUMS` from the same release.

## Quick Start

**Local evaluation · 10 minutes.** Run two bridges on one Linux or macOS host with a simulated vehicle and ground station. Confirm that telemetry rates match the configuration and that the ground station receives a command acknowledgment. [CI runs this procedure](tests/e2e/quickstart.sh) on both platforms. Linux x86_64 also supports the ArduPilot SITL example.

### 1. Get the bridge

The [release](https://github.com/Offline-Protocol/offline-protocol-mavlink/releases/tag/v0.1.4) includes Linux archives for x86_64, arm64 and armv7.
For Linux x86_64, download and unpack the archive, which includes the bridge and test scripts.

```bash
curl -LO https://github.com/Offline-Protocol/offline-protocol-mavlink/releases/download/v0.1.4/op-mavlink-0.1.4-linux-x86_64.tar.gz
tar xzf op-mavlink-0.1.4-linux-x86_64.tar.gz
cd op-mavlink-0.1.4-linux-x86_64
export PATH="$PWD:$PATH"
```

On macOS, or anywhere else with Rust 1.89 or newer, clone the repository
for the test scripts and build the bridge (`cargo install offline-protocol-mavlink`
installs only the binary):

```bash
git clone https://github.com/Offline-Protocol/offline-protocol-mavlink
cd offline-protocol-mavlink
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

### 2. Install the Python tools

The simulated vehicle and verification scripts require pymavlink. MAVProxy is optional.

```bash
python3 -m venv .venv
. .venv/bin/activate
pip install pymavlink MAVProxy
```

### 3. Create a store key

Each bridge seals its identity on disk with a 32-byte key you supply. Create
one and keep it:

```bash
export OFFLINE_PROTOCOL_STORE_KEY="$(op-mavlink keygen)"
```

### 4. Write two configurations

`air.toml`, the vehicle side. The autopilot (SITL or the simulated vehicle)
listens on TCP 5760:

```toml
[node]
name = "air"
data_dir = "./air-data"

[mesh]
listen = "127.0.0.1:14600"

[[endpoint]]
name = "autopilot"
type = "tcp-client"
remote = "127.0.0.1:5760"
```

`ground.toml`, the ground station side. The ground station will connect to
UDP 14560:

```toml
[node]
name = "ground"
data_dir = "./ground-data"

[[mesh.peers]]
host = "127.0.0.1:14600"

[[endpoint]]
name = "gcs"
type = "udp-server"
listen = "127.0.0.1:14560"
```

### 5. Authorize the peer identities

Print each bridge's address (this creates its identity the first time):

```bash
op-mavlink identity -c air.toml       # off1...  (call it AIR)
op-mavlink identity -c ground.toml    # off1...  (call it GROUND)
```

Use the following configurations with the addresses generated above. In `air.toml`, replace `off1...GROUND` with the ground station address. In `ground.toml`, replace `off1...AIR` with the vehicle address.

```toml
# air.toml
[node]
name = "air"
data_dir = "./air-data"

[mesh]
listen = "127.0.0.1:14600"
allow = ["off1...GROUND"]

[[endpoint]]
name = "autopilot"
type = "tcp-client"
remote = "127.0.0.1:5760"
```

```toml
# ground.toml
[node]
name = "ground"
data_dir = "./ground-data"

[[mesh.peers]]
host = "127.0.0.1:14600"
address = "off1...AIR"

[[endpoint]]
name = "gcs"
type = "udp-server"
listen = "127.0.0.1:14560"
```

With these settings, each bridge accepts MAVLink traffic from the configured peer identity.
`op-mavlink check -c air.toml` confirms a file is valid.

### 6. Run

```bash
op-mavlink run -c air.toml &
op-mavlink run -c ground.toml &
```

Each prints `peer stream up` and then `secure session ready`. The air
bridge also warns `TCP connect failed; retrying every 2 s` until something
listens on 5760 (next step). A warning from the SDK on the first run,
`Key package private key no longer in provider storage`, is harmless (see
[TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md)).

### 7. Connect a vehicle and a ground station

**Option A · pymavlink simulation on Linux or macOS.** The simulator listens on TCP port 5760,
sends HEARTBEAT and 50 Hz ATTITUDE, and answers commands:

```bash
python3 tests/e2e/fake_pair.py --role vehicle --vehicle tcpin:127.0.0.1:5760 &
python3 tests/e2e/fake_pair.py --role gcs --gcs udpout:127.0.0.1:14560
```

The second command is a ground station that checks HEARTBEAT, rate-limited
ATTITUDE, a COMMAND_LONG round trip and 20 STATUSTEXT in order, and prints
`PASS`.

**Option B · ArduPilot SITL on Linux x86_64.** Download and start SITL as in
[docs/INTEGRATION.md, Recipe 5](docs/INTEGRATION.md#recipe-5-ardupilot-sitl-in-a-lab-two-machines-or-two-namespaces)
(it listens on TCP 5760), then run the same checks CI runs (mission upload
and readback, GUIDED, arm, takeoff, land):

```bash
python3 tests/e2e/sitl_check.py --gcs udpout:127.0.0.1:14560
```

To monitor the simulation in MAVProxy, run the following command.

```bash
mavproxy.py --master=udpout:127.0.0.1:14560
```

For two machines, set `listen = "0.0.0.0:14600"` on one side and use the
other machine's IP in `[[mesh.peers]] host`.

## Building the Bridge

Use Rust 1.89 or newer from the repository root. The release build produces `target/release/op-mavlink`.

```bash
cargo build --release --locked
target/release/op-mavlink --help
```

For ARM cross-compilation, use [cross](https://github.com/cross-rs/cross) with `cross build --release --target aarch64-unknown-linux-gnu`.

## Architecture

```mermaid
flowchart LR
  FC[Flight controller<br/>UART or SITL] -- MAVLink --> BA
  subgraph Drone companion computer
    BA[op-mavlink<br/>bridge A]
  end
  BA <-- "Offline Protocol peer stream<br/>MLS encrypted, TCP over any IP link" --> BB
  subgraph Ground station
    BB[op-mavlink<br/>bridge B]
  end
  BB -- MAVLink UDP 14550 --> QGC[QGroundControl /<br/>Mission Planner]
  BB -- MAVLink UDP/TCP --> MP[MAVProxy /<br/>pymavlink scripts]
```

1. Each bridge reads MAVLink frames from its local endpoints (serial, UDP
   or TCP) and forwards them as the exact bytes it received. MAVLink 1 and
   MAVLink 2 both pass through, and MAVLink 2 signatures are never stripped
   or changed.
2. Frames are sorted into three classes. Commands, acknowledgements, and
   the mission, parameter, fence and rally protocols are **reliable**: they
   go ahead of telemetry and use SDK acknowledgments and retries. The
   receiving bridge suppresses duplicate batches and waits up to
   `reorder_hold_ms` (2 s by default) for a missing batch. A batch that
   arrives after that wait can be delivered out of order. With signed
   MAVLink, endpoints can reject a late acknowledgment if newer telemetry
   has already arrived. On a lossy relay path, size `reorder_hold_ms` for
   the expected delay. Longer waits also delay recovery from a lost batch. Telemetry is **latest value
   only**: the bridge keeps the newest frame of each message per vehicle
   and sends it at a configured rate (2 Hz by default, HEARTBEAT at 1 Hz).
   Manual control streams and bulk transfers are **dropped**.
3. Batches of frames travel as Offline Protocol messages to the other
   bridge's address. Reliable batches use the SDK's acknowledged delivery
   with an expiry (15 s by default). This includes outbound queue time.
   Receiver reordering and endpoint processing can add delay after SDK
   delivery. Over a direct link, telemetry is sent once and not retried. With
   no direct link (for example through a relay), telemetry goes through the
   SDK's acknowledged delivery with a 3 s expiry instead, so it can be
   forwarded; set `telemetry_without_direct_link = "drop"` to not send it.
4. The receiving bridge checks the sender is on its allow list, drops
   duplicates, and writes each frame to the local endpoints that need it,
   routing by system and component id the way mavlink-router does.

The details are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Configuration summary

One TOML file per bridge. Every option, with defaults, is in
[docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Section | What it sets |
|---|---|
| `[node]` | Profile name, data directory, where the store key comes from |
| `[mesh]` | Peer-stream listen address, peers to dial, allowed addresses, relay-only addresses |
| `[[endpoint]]` | `serial`, `udp-server`, `udp-client`, `tcp-server`, `tcp-client` |
| `[traffic]` | Byte budget per peer, flush interval, telemetry rates, expiries |
| `[traffic.rates]` | Per-message rate in Hz, by name (`ATTITUDE = 4`) |
| `[traffic.classes]` | Move a message between `reliable`, `latest` and `drop` |

Example files: [examples/drone.toml](examples/drone.toml),
[examples/ground.toml](examples/ground.toml),
[examples/relay.toml](examples/relay.toml).

## Security model

- **Identity.** Each bridge has an Ed25519 identity key created on first
  run. Its address (`off1...`) is derived from that key. The key lives in
  `data_dir/identity`, sealed with the store key; without the store key the
  directory cannot be opened.
- **Who can connect.** A bridge accepts TCP connections on `mesh.listen`.
  The first frame in each direction is a signed identity assertion; a stream
  that does not prove an address is closed before anything else is read. A
  proved address that is not in `mesh.allow` or `mesh.peers` is refused
  before the SDK hears about it, and batches from senders outside the list
  are dropped. `mesh.allow_any_peer = true` turns this off and is meant for
  lab use only. Explicit relays stay relay-only in this mode.
- **What the SDK encrypts.** Every batch of MAVLink frames is sealed with
  MLS (RFC 9420) in a 1:1 session between the two bridges, so anyone on the
  network, and a relay in the middle, sees only ciphertext. The receiving
  bridge learns the sender's address from the MLS session, not from
  anything a relay could change. This is the SDK's design; CI checks that a
  correctly configured relay bridge receives no MAVLink, not the
  cryptography itself.
- **Relays.** A relay must be configured as relay-only (`relay_allow` on
  the relay, `mavlink = false` for it on the ends; see
  [Recipe 6b](docs/INTEGRATION.md#recipe-6b-a-relay-in-the-middle)).
  Listed as an ordinary peer instead, it becomes a MAVLink peer of both
  ends: it receives and decrypts their MAVLink and can send commands to the
  vehicle.
- **What is exposed on the local network.** The `mesh.listen` TCP port, and
  any MAVLink endpoint you bind to a non-loopback address. MAVLink endpoints
  are plain, unauthenticated MAVLink: bind them to `127.0.0.1` or to an
  interface only your equipment can reach. The bridge makes no other
  connections; the SDK's telemetry uploader is not compiled in, and the
  bridge never contacts the internet.
- **MAVLink signing.** The bridge forwards signed frames byte for byte and
  never signs or verifies them itself. If you enable MAVLink 2 signing on
  the autopilot and the ground station, signatures are checked end to end
  by them, which protects commands even from a compromised bridge. The
  receiving bridge puts frames from one sender back in the order they were
  sent, and drops telemetry that was overtaken, so receivers' timestamp
  checks pass, including across a relay.
- **What the bridge does not protect against.** A device that holds an
  allowed identity and its store key, a compromised companion computer, or
  radio jamming.

## Limits

- **Command latency under packet loss.** Peer streams are TCP, so a lost
  packet holds everything behind it until it is sent again. In CI at 20 %
  loss with 300 ms delay, a quarter of commands took more than 5 s to be
  acknowledged and the longest took 17 s, and now and then a stream still
  stalls until it is dropped and dialled again (1 run in 12: 36 s without
  HEARTBEAT, 12 of 94 commands and 26 STATUSTEXT expired after
  `command_ttl_ms`, 15 s). A longer `command_ttl_ms` keeps them, but then
  delivers commands that late. At 50 % loss the link went down and came
  back when the loss stopped. The bridge suppresses duplicate batches.
  A ground station retry can be a new command. A missing acknowledgment
  does not establish whether the original command arrived.
- **Storage speed.** The SDK flushes its state to `data_dir` on the thread
  that moves every message, so slow storage stalls traffic both ways. Use
  an SSD, eMMC or a high-endurance SD card (see docs/INTEGRATION.md,
  Storage for data_dir); the bridge warns when it happens.
- **Bandwidth.** Over an IP link the bridge sends at most
  `traffic.max_bytes_per_sec` per peer (16,000 bytes/s by default, counting
  an estimate of encryption and framing overhead). If the mesh path to a
  peer runs through other Offline Protocol devices over Bluetooth LE (not
  tested with this bridge), expect a few kilobytes per second at best.
  Lower the budget and the telemetry rates to match the slowest hop.
- **Latency.** Command to COMMAND_ACK, from the logs of seven `ci`
  workflow runs on 2026-12-26. For the pymavlink vehicle, "later" is the
  four commands sent after the first; the figure is the range of each
  run's median, then the slowest single command seen.

  | Path | Clean link | 64 kbit/s, 50 ms delay, 1% loss |
  |---|---|---|
  | Two bridges, ArduPilot SITL (mode, arm, takeoff, land; 28 commands) | 95 to 115 ms | 340 to 730 ms |
  | Two bridges, pymavlink vehicle, later commands | 100 to 150 ms; slowest 350 ms | 375 to 440 ms (1.4 s in 1 of 10 runs); slowest 3.0 s |
  | Two bridges, pymavlink vehicle, first command | 50 to 100 ms; 0.7 s in 1 of 14 runs | 470 to 520 ms; 0.8 to 1.5 s in 4 of 14 runs |
  | Three bridges, relay in the middle, later commands | 310 to 480 ms; slowest 1.5 s | 0.9 to 2.0 s; slowest 2.4 s |
  | Three bridges, relay in the middle, first command | 210 to 440 ms | 1.1 to 1.5 s |

  A 5-item mission to ArduPilot SITL uploads in 0.57 to 0.61 s and reads
  back in about 0.6 s on the clean link; on the constrained one, 2.5 to
  3.0 s up and 2.9 to 3.7 s back. Most of the clean-link time is the 50 ms flush
  interval in each direction. The first reliable message in each direction
  after the bridges connect sometimes takes about a second longer inside
  the SDK; the cause is not known yet (docs/SDK-ASKS.md, item 13). Do not
  use the bridge for anything that needs a fixed latency bound.
- **What not to send.** Manual control (`MANUAL_CONTROL`,
  `RC_CHANNELS_OVERRIDE`, `SET_ATTITUDE_TARGET`), log downloads, image
  transfer (`ENCAPSULATED_DATA`) and RTCM corrections are dropped by default.
  You can enable them per message in `[traffic.classes]`, but they will
  crowd out telemetry and commands on a slow path.
- **Telemetry is lossy by design.** A latest-class frame replaced by a newer
  value before it was sent is discarded, and telemetry toward a peer with no
  direct link is held for at most 3 s.
- **Reliable frames expire.** The `command_ttl_ms` budget (15 s by default)
  includes the outbound queue and SDK retries. The receiver can still
  wait for earlier batches after SDK delivery. This limit cannot guarantee
  when a vehicle will act on a command.
- **Peers.** At most 16 peer streams per bridge (12 inbound, 4 from one IP).
- **Local clients.** A `udp-server` endpoint sends to at most 32 client
  addresses, a `tcp-server` endpoint holds at most 16 clients.
- **A flooded UDP endpoint loses datagrams in the kernel.** If anything
  else sends heavily to the UDP port your vehicle or ground station uses,
  the socket's receive buffer fills and the kernel drops datagrams before
  the bridge reads them, the vehicle's included (CI saw about 14,000 drops
  in 30 s of fuzzing one port). Give each vehicle and ground station its
  own endpoint, or use TCP or serial for the vehicle.
- **Restarts.** After either bridge restarts, telemetry is back within a
  few seconds (measured in CI, below). Commands the SDK stored for a bridge
  that was down are delivered when it is back, unless they expired.
- **System ids must be unique** across everything connected through the
  bridges, as MAVLink requires.

## What is tested

[![Chaos tests on main](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/chaos.yml/badge.svg?branch=main)](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/chaos.yml?query=branch%3Amain)
[![Soak on main](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/soak.yml/badge.svg?branch=main)](https://github.com/Offline-Protocol/offline-protocol-mavlink/actions/workflows/soak.yml?query=branch%3Amain)

CI runs unit tests, the quick start and simulated vehicle checks. The chaos and soak workflows measure delivery and recovery under packet loss, outages and sustained traffic.

<details>
<summary>Test scenarios, measurements and pass criteria</summary>

Workflow `ci` (`.github/workflows/ci.yml`) runs on every pull request and
on `main`:

- **unit tests (ubuntu-latest, macos-latest)**: `cargo fmt --check`,
  `cargo clippy -D warnings`, and the unit tests for frame scanning (v1, v2,
  split reads, garbage resync, CRC errors, signed frames unchanged, unknown
  ids, truncated v2 payloads), routing (broadcast, targeted, per-component,
  route expiry, never back to the mesh), duplicate and echo suppression,
  latest-value coalescing, per-message rate limits, the byte budget
  (commands go, telemetry waits), arrival order across classes, signed
  telemetry overtaken by a newer frame from the same sender (dropped, or
  sent ahead for HEARTBEAT), reliable queue overflow, restoring send order
  on the receiving side (early, late, lost and overtaken batches; a lost
  batch seen only through telemetry; sender restarts with a higher, lower
  or lost session id; old batches after a restart; commands stored while
  the receiver restarted; a randomised run of 600 simulated links that
  delay, reorder, duplicate and drop batches, with sender restarts, checking
  that no reliable batch is delivered twice and every one that arrives is
  delivered), session ids across restarts with the clock set
  back, the peer clock estimate, the batch codec (both wire versions),
  configuration parsing and validation (relay-only peers, a relay with no
  endpoint), the bounded UDP client table, the TCP server's client limit
  (refuses the 17th, accepts again when one leaves), the stream rule of one
  stream per address, and the allow list. Then two runs on one machine
  with no namespaces: a loopback run (two bridges, a pymavlink vehicle and
  ground station, MAVLink 2 signing on), and **the README quickstart as
  written** (`tests/e2e/quickstart.sh`: the same configuration files,
  `identity`, `check`, `run`, the fake vehicle on TCP 5760 and the ground
  station on UDP 14560; it checks `peer stream up` and `secure session
  ready` in both logs).
- **minimum Rust version (1.89)**: `cargo check`.
- **cross build and unit tests (aarch64, armv7)**: the unit tests run under
  QEMU and the release binary builds for each target.
- **e2e fake vehicle (udp | serial-tcp, clean | constrained link)**: two
  bridges in separate Linux network namespaces joined by one veth pair, with
  firewall rules that let only the peer-stream port cross. The run checks
  the vehicle port is unreachable from the ground side. A pymavlink vehicle
  and ground station check: HEARTBEAT arrives; ATTITUDE sent at 50 Hz
  arrives rate limited (measured over 6 s after a 3 s settle; the test
  fails above 3 Hz against the 2 Hz limit; measured 1.8 to 2.3 Hz in
  seven runs);
  COMMAND_LONG gets a COMMAND_ACK; a burst of 20 STATUSTEXT arrives
  complete and in order; with MAVLink 2 signing on both sides, every
  signed frame verifies on the other side and none is rejected. The
  `serial-tcp` variant puts the vehicle on a serial port (a socat pty
  pair), the ground station on a TCP server endpoint, and checks a UDP
  client endpoint delivers HEARTBEAT to a listener. `constrained` shapes
  the link to 64 kbit/s, 50 ms delay, 1% loss.
- **e2e three bridges, relay in the middle (clean | constrained link)**:
  three network namespaces in a chain, vehicle, relay and ground. The relay
  namespace does not forward IP, and the run checks the vehicle side is
  unreachable from the ground side, so the only path is the SDK's mesh
  forwarding through the middle bridge. The relay is configured relay-only
  (`relay_allow`, no endpoint; `mavlink = false` on the ends), and the run
  checks that the relay's `mesh_in` stays 0 and that neither end keeps
  peer stats (sends MAVLink) for it. The same pymavlink checks as above run
  end to end, MAVLink 2 signing included, in both directions. The clean link
  uses the default 2 s ordering window. The constrained link uses 5 s to
  match the acknowledgment deadline across two lossy hops.
- **e2e bridge restarts**: two bridges in namespaces, a pymavlink vehicle
  sending a numbered STATUSTEXT every second, and a ground station sending
  a COMMAND_LONG every 3 s. The vehicle bridge restarts with its clock two
  minutes back (libfaketime), first with its session file and then
  without it, then with the real clock; then the ground bridge is stopped
  for 8 s. After each restart the run checks HEARTBEAT is back (within
  20 s, 45 s without the session file) and steady, a command is
  acknowledged and STATUSTEXT flows again within 25 s; that every
  STATUSTEXT sent while the ground bridge was down arrives after it is
  back; that none arrives twice; and that both bridges warn about the
  two-minute clock difference.
- **e2e ArduPilot SITL (clean | constrained link)**: ArduPilot Copter SITL
  (prebuilt stable binary from firmware.ardupilot.org, with the default
  parameters from the same commit) in the vehicle namespace, connected to
  bridge A over TCP. A pymavlink ground station in the other namespace,
  through bridge B, checks: HEARTBEAT; ATTITUDE, SYS_STATUS,
  GLOBAL_POSITION_INT and GPS_RAW_INT after REQUEST_DATA_STREAM; a 5-item
  mission uploads with MISSION_ACK accepted (ArduPilot's out-of-sequence
  acks for a re-requested item on the slow link are counted and ignored, as
  ground stations do) and reads back with 5 items,
  items 1 to 4 identical to what was sent (item 0 is home, which ArduPilot
  replaces with the vehicle's own position, so only its presence and
  command are checked); COMMAND_LONG DO_SET_MODE to GUIDED is acknowledged
  and the heartbeat shows GUIDED; arming is acknowledged and the heartbeat
  shows armed; NAV_TAKEOFF is acknowledged and the vehicle climbs above
  5 m; LAND is acknowledged. On the clean link MAVProxy runs as a second
  ground station at the same time and must report the vehicle online.

Workflow `chaos` (`.github/workflows/chaos.yml`) runs on every push and pull
request. Each scenario job runs two bridges in network namespaces with a
pymavlink vehicle (HEARTBEAT, 50 Hz ATTITUDE, a numbered STATUSTEXT every
second) and a ground station that sends a numbered COMMAND_LONG every 2 s,
MAVLink 2 signing on, `data_dir` on tmpfs, and applies one scenario:

- **links**: 5 %, 20 % and 50 % loss; 300 ms delay with 100 ms jitter;
  20 % loss with 300 ms delay for 3 minutes (nothing promised during it
  but no harm; in 12 runs on 0.1.3, 87 to 100 % of commands were
  acknowledged during it); 25 % of packets reordered;
  25 % duplicated; a 30 s outage.
- **bridges**: SIGKILL and restart of each bridge in turn; the vehicle
  bridge's clock 50 minutes ahead, 50 minutes behind, 3 hours ahead, or
  3 days behind and set right after 60 s (as when GPS time arrives); the
  clock jumping 30 s back and then 10 minutes forward while the bridges run.
- **traffic**: MAVLink 1; 20,000 distinct ATTITUDE frames a second from a
  second source for 60 s; 64 extra UDP clients, 40 TCP clients and
  oversized datagrams on the ground bridge; random and mutated bytes into
  every endpoint and the peer-stream port; a copied identity assertion
  presented once a second for 40 s.

The scenarios check for duplicate STATUSTEXT, commands and COMMAND_ACKs.
An invalid signature always fails the test. A receiver can also reject an
older signed frame after receiving a newer one. For the numbered messages
above, that rejection fails the test when delivery was required. During
declared outages, the test reports such rejections separately. The report
lists total commands and acknowledgments alongside the subset required to
arrive. Each bridge must stay under 150 MB resident and 256 open files
and still be running at the end. Each scenario also has its own delivery,
ordering and recovery limits. On the 0.1.2
code every STATUSTEXT owed and every command was delivered in every
scenario. The longest HEARTBEAT gap outside a declared outage was 1.05 s,
except 1.23 s at 5 % loss, 1.33 s at 300 ms delay and 3.03 s at 20 % loss.
The median COMMAND_ACK round trip was 49 to 148 ms (625 ms at 300 ms
delay); the worst was 16.8 s, at 50 % loss and after the 30 s outage.

Also in `chaos`:

- **four bridges at once**: two vehicles and two ground stations, each
  ground station commanding both vehicles; every STATUSTEXT and command
  from and to each vehicle arrives once and in order.
- **a 3-minute soak** (the long one is below).
- **ArduPilot Copter SITL over impaired links**, with the checks above
  (mission upload and readback, mode, arm, takeoff, land), then a 30 s
  outage after which the link must be back within 30 s:
  - 10 % loss and 300 ms delay, required: 8 of 8 runs passed, every
    command after the outage acknowledged, link back in 6 to 10 s.
  - 20 % loss and 300 ms delay, run every time but reported only: 11 of
    12 runs passed (in the 8 measured together, every command after the
    outage acknowledged, link back in 6 to 17 s). The failure was ArduPilot
    cancelling the mission transfer three times running while a stream
    stalled.
  - 16 kbit/s with 100 ms delay, required (upload 15.6 s, read back
    15.1 s).

  On these links ArduCopter can cancel a mission upload when one TCP
  retransmission backoff outlasts its timeout, or disarm itself before a
  slow takeoff command arrives, and requests for telemetry can expire on
  the way; the check then uploads, arms or asks again, as an operator
  would, at most three times each, and reports how often it did.

Workflow `soak` (`.github/workflows/soak.yml`, on demand and weekly) runs
two bridges for 25 minutes over a link with 20 ms delay and 1 % loss,
carrying, besides the traffic above, 100 telemetry values a second over
300 names. It fails if memory, open files or queues keep growing, or if
any STATUSTEXT or command is lost or delivered twice. On the 0.1.2 code:
all 1,499 STATUSTEXT owed and all 754 commands arrived, none twice or out
of order; the longest HEARTBEAT gap was 1.09 s; the median COMMAND_ACK
round trip was 101 ms and the worst 531 ms; no signed frame was rejected;
each bridge stayed at or under 14.7 MB resident and 15 open files.

Workflow `release` (`.github/workflows/release.yml`) builds the binaries,
tarballs and Debian packages for x86_64, arm64 and armv7 and checks their
contents (the internal release checklist is not shipped; the tarball holds
the quickstart scripts). It installs the amd64 package on a clean runner,
checks the user, the store key file and its mode, and starts the systemd
service; it installs the arm64 and armhf packages in an emulated Debian 12
container (QEMU) and runs `op-mavlink --version` and `op-mavlink check` on
the installed configuration there (no systemd in the container).

</details>

## Not yet tested

- Real radios of any kind (IP mesh radios, LTE, Wi-Fi links between two
  machines). CI uses virtual Ethernet with shaping.
- Bluetooth LE. This bridge carries peer streams over IP only; it has no
  Bluetooth transport of its own.
- Relaying over more than one bridge in the middle. One relay hop is
  tested.
- That a relay's SDK cannot read what it forwards. CI checks the relay
  bridge receives no MAVLink; the encryption is the SDK's.
- Phones or other Offline Protocol apps on the same mesh.
- PX4 SITL and PX4 hardware. Only ArduPilot Copter SITL is tested.
- QGroundControl and Mission Planner. Only pymavlink and MAVProxy are used
  as ground stations in CI. QGroundControl and Mission Planner speak the
  same UDP MAVLink, but nobody has run them against the bridge in CI.
- Real flight controllers on a UART, and real Raspberry Pi or Jetson
  hardware. Serial is tested with a pty pair; arm builds and packages are
  tested under QEMU only, and the arm packages' systemd service is never
  started.
- A relay whose clock differs from the ends (the bridge only allows for
  the far end's clock; a relay's SDK may judge expiry by its own), and the
  chrony setup in docs/INTEGRATION.md.
- More than two vehicle bridges, runs longer than 25 minutes, restarts in
  the middle of a mission upload or parameter download, and a restart
  through a relay.
- Slow storage under `data_dir` (see Limits): CI keeps it on tmpfs in the
  chaos and soak runs. On the runner's disk, SDK calls of up to about 1 s
  paused traffic.
- On macOS, telemetry pacing counts only the bridge's own queue, not data
  in flight; slow links are tested on Linux only.
- Mixed versions: a 0.1.1 bridge reads 0.1.0's batches (unit tested), but
  a 0.1.0 bridge ignores 0.1.1's; 0.1.2 kept 0.1.1's batch format, but no
  mixed pair is run in CI.
- Windows.

## Documentation

| Guide | What it covers |
|---|---|
| [Integration](docs/INTEGRATION.md) | Companion computers, routers, ground stations and SITL |
| [Configuration](docs/CONFIGURATION.md) | Endpoints, routing, traffic classes and bandwidth limits |
| [Architecture](docs/ARCHITECTURE.md) | Frame batching, expiry and receive ordering |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Symptoms, diagnostics and fixes |
| [SDK limitations](docs/SDK-ASKS.md) | Known constraints and workarounds |
| [Example configurations](examples) | Reference configurations for evaluation and deployment |
| [Security model](#security-model) | Peer identity, trust and network exposure |
| [Test results](#what-is-tested) | CI coverage, [limits](#limits) and [untested scenarios](#not-yet-tested) |
| [Changelog](CHANGELOG.md) | Changes by version and [release downloads](https://github.com/Offline-Protocol/offline-protocol-mavlink/releases) |

## Integration and support

- **Deployment planning** — Review the [integration guide](docs/INTEGRATION.md), [security model](#security-model) and [operating limits](#limits).
- **Technical issues** — Use [GitHub Issues](https://github.com/Offline-Protocol/offline-protocol-mavlink/issues) to report a reproducible problem. Include the adapter version, platform and sanitized configuration.
- **Security reports** — Request a private reporting channel through [Offline Protocol](https://offlineprotocol.com). Keep credentials, network details and operational logs out of issue reports.
- **Commercial licensing** — Contact [legal@offlineprotocol.com](mailto:legal@offlineprotocol.com) with the intended deployment and distribution model.

## Support and trade compliance

The public repository provides software **as is**. It includes no dedicated technical support, custom integration or hosted services. Offline Protocol does not provide those services to restricted parties, in restricted jurisdictions or for restricted end uses where applicable sanctions or export controls prohibit them.

Use GitHub Issues for reproducible software defects and feature proposals. Share only synthetic examples. For U.S. guidance, consult [OFAC sanctions programs](https://ofac.treasury.gov/sanctions-programs-and-country-information) and [EAR Part 746](https://www.bis.gov/regulations/ear/746).

## Development

Run these checks from the repository root.

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full test setup and pull request guidelines.

## License

Copyright © Offline Protocol, Inc.

The bridge is **dual-licensed**.

- **GNU Affero General Public License v3.0 only** — See [LICENSE](LICENSE) for the AGPL-3.0-only terms.
- **Commercial license** — Contact [Offline Protocol, Inc.](mailto:legal@offlineprotocol.com) for terms covering this bridge.

The [Offline Protocol SDK](https://github.com/Offline-Protocol/offline-protocol-sdk#license) has its own licensing and
[trademark guidance](https://github.com/Offline-Protocol/offline-protocol-sdk/blob/main/TRADEMARKS.md).
