# op-mavlink

op-mavlink carries MAVLink between drones and ground stations when they are
not on the same network. You run one bridge on the drone's companion computer
(a Raspberry Pi or Jetson running Linux) and one on the ground station
machine. The two bridges reach each other through the
[Offline Protocol](https://offlineprotocol.com) SDK, which handles identity,
end-to-end encryption, acknowledgement, retry and store-and-forward. Your
ground software (QGroundControl, Mission Planner, MAVProxy, pymavlink
scripts) and your flight controller keep speaking plain MAVLink on their own
side and do not need to change.

It is meant for telemetry, missions, parameters and commands. It is not for
manual stick control or video: those need a low-latency link with steady
bandwidth, and a mesh hop over Bluetooth or a long-range radio can carry only
a few kilobytes per second.

Who it is for:

- Teams flying vehicles beyond the reach of one Wi-Fi network, over an IP
  mesh radio, a private LTE network, or a chain of devices.
- Integrators who want MAVLink over an encrypted, authenticated link with
  device identities, without running a VPN.
- Developers who already use mavlink-router or MAVProxy and want the same
  endpoint model over an Offline Protocol mesh.

## How it works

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
   go ahead of telemetry, are acknowledged and retried by the SDK, and the
   receiving bridge delivers each one once and in send order. If one is
   lost for longer than `reorder_hold_ms` (2 s), the bridge stops waiting
   for it and delivers the ones behind it; if the lost one still turns up
   later, it is delivered then, out of order. Telemetry is **latest value
   only**: the bridge keeps the newest frame of each message per vehicle
   and sends it at a configured rate (2 Hz by default, HEARTBEAT at 1 Hz).
   Manual control streams and bulk transfers are **dropped**.
3. Batches of frames travel as Offline Protocol messages to the other
   bridge's address. Reliable batches use the SDK's acknowledged delivery
   with an expiry (15 s by default), so a stale command is never acted on
   late. Telemetry goes once over a direct link and is never retried. With
   no direct link (for example through a relay), telemetry goes through the
   SDK's acknowledged delivery with a 3 s expiry instead, so it can be
   forwarded; set `telemetry_without_direct_link = "drop"` to not send it.
4. The receiving bridge checks the sender is on its allow list, drops
   duplicates, and writes each frame to the local endpoints that need it,
   routing by system and component id the way mavlink-router does.

The details are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Quickstart (about 10 minutes)

This runs both bridges on one Linux or macOS machine, with a pymavlink
vehicle (or ArduPilot SITL on Linux) on one side and a ground station on
the other. On real hardware you do the same on two machines and change the
addresses. CI runs this quickstart exactly as written, with the fake
vehicle, on Linux and macOS (`tests/e2e/quickstart.sh`).

### 1. Get the bridge

From a release (Linux x86_64, arm64, armv7): unpack the tarball and work
inside its directory, which holds `op-mavlink`, these docs and the two test
scripts used below (`tests/e2e/fake_pair.py`, `tests/e2e/sitl_check.py`):

```bash
tar xzf op-mavlink-0.1.1-linux-x86_64.tar.gz
cd op-mavlink-0.1.1-linux-x86_64
export PATH="$PWD:$PATH"
```

Or build from source with Rust 1.89 or newer (this is the only option on
macOS):

```bash
git clone https://github.com/Offline-Protocol/offline-protocol-mavlink
cd offline-protocol-mavlink
cargo build --release
export PATH="$PWD/target/release:$PATH"
```

### 2. Install the Python tools

The fake vehicle and the checks use pymavlink; MAVProxy is optional:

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

`air.toml`, the vehicle side. The autopilot (SITL, or the fake vehicle)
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

### 5. Let each side allow the other

Print each bridge's address (this creates its identity the first time):

```bash
op-mavlink identity -c air.toml       # off1...  (call it AIR)
op-mavlink identity -c ground.toml    # off1...  (call it GROUND)
```

Replace both files with these versions, which add the other side's
address (one `allow` line in `air.toml`, one `address` line in
`ground.toml`; put in your real addresses):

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

A bridge exchanges MAVLink only with addresses it allows. This is what stops
another device on the network from sending commands to your vehicle.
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

**Option A, any machine: the fake vehicle.** It listens on 5760 like SITL,
sends HEARTBEAT and 50 Hz ATTITUDE, and answers commands:

```bash
python3 tests/e2e/fake_pair.py --role vehicle --vehicle tcpin:127.0.0.1:5760 &
python3 tests/e2e/fake_pair.py --role gcs --gcs udpout:127.0.0.1:14560
```

The second command is a ground station that checks HEARTBEAT, rate-limited
ATTITUDE, a COMMAND_LONG round trip and 20 STATUSTEXT in order, and prints
`PASS`.

**Option B, Linux x86_64: ArduPilot SITL.** Download and start SITL as in
[docs/INTEGRATION.md, Recipe 5](docs/INTEGRATION.md#recipe-5-ardupilot-sitl-in-a-lab-two-machines-or-two-namespaces)
(it listens on TCP 5760), then run the same checks CI runs (mission upload
and readback, GUIDED, arm, takeoff, land):

```bash
python3 tests/e2e/sitl_check.py --gcs udpout:127.0.0.1:14560
```

or watch it in MAVProxy:

```bash
mavproxy.py --master=udpout:127.0.0.1:14560
```

For two machines, set `listen = "0.0.0.0:14600"` on one side and use the
other machine's IP in `[[mesh.peers]] host`.

## Install options

- **Release tarballs** for Linux x86_64, arm64 (Raspberry Pi 4/5 with a
  64-bit OS, Jetson) and armv7 (32-bit Raspberry Pi OS). Each holds the
  binary, the systemd unit, example configurations, these docs and the two
  test scripts the quickstart uses.
- **Debian packages** (`op-mavlink_<version>-1_<arch>.deb`, for example
  `op-mavlink_0.1.1-1_arm64.deb`; amd64, arm64, armhf). Install with
  `sudo apt install ./op-mavlink_0.1.1-1_arm64.deb`. The package installs `/usr/bin/op-mavlink`, a systemd unit
  (`op-mavlink.service`, not started until you enable it), a starting
  configuration in `/etc/op-mavlink/op-mavlink.toml`, creates the
  `op-mavlink` system user (in `dialout`, for serial ports) and generates a
  store key in `/etc/op-mavlink/store-key.env` (mode 0600).
- **From source** with `cargo build --release` (Rust 1.89 or newer). Cross
  builds for arm use [cross](https://github.com/cross-rs/cross):
  `cross build --release --target aarch64-unknown-linux-gnu`.

Release artifacts are attached to the GitHub Releases of this repository.
They are not published to any package registry.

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

## Limits

- **Bandwidth.** Over an IP link the bridge sends at most
  `traffic.max_bytes_per_sec` per peer (16,000 bytes/s by default, counting
  an estimate of encryption and framing overhead). If the mesh path to a
  peer runs through other Offline Protocol devices over Bluetooth LE (not
  tested with this bridge), expect a few kilobytes per second at best.
  Lower the budget and the telemetry rates to match the slowest hop.
- **Latency.** Measured in CI, command to COMMAND_ACK through two bridges:

  | Path | Clean link | 64 kbit/s, 50 ms delay, 1% loss |
  |---|---|---|
  | Two bridges, ArduPilot SITL | about 50 ms | 330 to 980 ms |
  | Two bridges, pymavlink vehicle | about 100 ms | about 470 ms |
  | Three bridges, relay in the middle | 250 to 400 ms | 1.2 to 1.6 s |

  A 5-item mission uploads in about 0.45 s on the clean link and 2.6 s on
  the constrained one. Most of the clean-link time is the 50 ms flush
  interval in each direction. Do not use the bridge for anything that needs
  a fixed latency bound.
- **What not to send.** Manual control (`MANUAL_CONTROL`,
  `RC_CHANNELS_OVERRIDE`, `SET_ATTITUDE_TARGET`), log downloads, image
  transfer (`ENCAPSULATED_DATA`) and RTCM corrections are dropped by default.
  You can enable them per message in `[traffic.classes]`, but they will
  crowd out telemetry and commands on a slow path.
- **Telemetry is lossy by design.** A latest-class frame replaced by a newer
  value before it was sent is discarded, and telemetry toward a peer with no
  direct link is held for at most 3 s.
- **Reliable frames expire.** A command not delivered within
  `command_ttl_ms` (15 s) is dropped by the SDK rather than delivered late.
- **Peers.** At most 16 peer streams per bridge (12 inbound, 4 from one IP).
- **Local clients.** A `udp-server` endpoint sends to at most 32 client
  addresses, a `tcp-server` endpoint holds at most 16 clients.
- **Restarts.** After either bridge restarts, telemetry is back within a
  few seconds (measured in CI, below). Commands the SDK stored for a bridge
  that was down are delivered when it is back, unless they expired.
- **System ids must be unique** across everything connected through the
  bridges, as MAVLink requires.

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
  lab use only.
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

## What is tested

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
  sent ahead for HEARTBEAT), reliable queue overflow, restoring send order on the receiving side (early,
  late, lost and overtaken batches, sender restarts), the batch codec,
  configuration parsing and validation,
  the stream rule of one stream per address, and the allow list. Then a
  loopback run: two bridges on one machine, a pymavlink vehicle and ground
  station, with MAVLink 2 signing on.
- **minimum Rust version (1.89)**: `cargo check`.
- **cross build and unit tests (aarch64, armv7)**: the unit tests run under
  QEMU and the release binary builds for each target.
- **e2e fake vehicle (udp | serial-tcp, clean | constrained link)**: two
  bridges in separate Linux network namespaces joined by one veth pair, with
  firewall rules that let only the peer-stream port cross. The run checks
  the SITL/vehicle port is unreachable from the ground side. A pymavlink
  vehicle and ground station check: HEARTBEAT arrives; ATTITUDE sent at
  50 Hz arrives rate limited (at most 4 Hz); COMMAND_LONG gets a
  COMMAND_ACK; a burst of 20 STATUSTEXT arrives complete and in order; with
  MAVLink 2 signing on both sides, every signed frame verifies on the other
  side and none is rejected. The `serial-tcp` variant puts the vehicle on a
  serial port (a socat pty pair), the ground station on a TCP server
  endpoint, and checks a UDP client endpoint delivers HEARTBEAT to a
  listener. `constrained` shapes the link to 64 kbit/s, 50 ms delay, 1% loss.
- **e2e three bridges, relay in the middle (clean | constrained link)**:
  three network namespaces in a chain, vehicle, relay and ground. The relay
  namespace does not forward IP, and the run checks the vehicle side is
  unreachable from the ground side, so the only path is the SDK's mesh
  forwarding through the middle bridge, which has no MAVLink of its own.
  The vehicle and ground bridges list each other by address only. The same
  pymavlink checks as above run end to end, MAVLink 2 signing included, in
  both directions.
- **e2e ArduPilot SITL (clean | constrained link)**: ArduPilot Copter SITL
  (prebuilt stable binary from firmware.ardupilot.org) in the vehicle
  namespace, connected to bridge A over TCP. A pymavlink ground station in
  the other namespace, through bridge B, checks: HEARTBEAT; ATTITUDE,
  SYS_STATUS, GLOBAL_POSITION_INT and GPS_RAW_INT after REQUEST_DATA_STREAM;
  a 5-item mission uploads with MISSION_ACK accepted and reads back
  identical; COMMAND_LONG DO_SET_MODE to GUIDED is acknowledged and the
  heartbeat shows GUIDED; arming is acknowledged and the heartbeat shows
  armed; NAV_TAKEOFF is acknowledged and the vehicle climbs above 5 m; LAND
  is acknowledged. On the clean link MAVProxy runs as a second ground
  station at the same time and must report the vehicle online.

Workflow `release` (`.github/workflows/release.yml`) builds the binaries
and Debian packages for x86_64, arm64 and armv7, installs the amd64 package
on a clean runner, checks the user, the store key file and its mode, and
starts the systemd service.

## Not yet tested

- Real radios of any kind (IP mesh radios, LTE, Wi-Fi links between two
  machines). CI uses virtual Ethernet with shaping.
- Bluetooth LE. This bridge carries peer streams over IP only; it has no
  Bluetooth transport of its own.
- Relaying over more than one bridge in the middle. One relay hop is
  tested.
- Phones or other Offline Protocol apps on the same mesh.
- PX4 SITL and PX4 hardware. Only ArduPilot Copter SITL is tested.
- QGroundControl and Mission Planner. Only pymavlink and MAVProxy are used
  as ground stations in CI. QGroundControl and Mission Planner speak the
  same UDP MAVLink, but nobody has run them against the bridge in CI.
- Real flight controllers on a UART, and real Raspberry Pi or Jetson
  hardware. Serial is tested with a pty pair; arm builds are tested under
  QEMU.
- More than one vehicle bridge per ground bridge, long runs (hours), and
  restarts during a mission upload.
- Windows.

## Documentation

- [docs/INTEGRATION.md](docs/INTEGRATION.md): deployment recipes
  (companion computer with mavlink-router, QGroundControl, MAVProxy, SITL in
  a lab, several vehicles, systemd).
- [docs/CONFIGURATION.md](docs/CONFIGURATION.md): every option.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): message flow, priority,
  rate limiting, deduplication, failure handling.
- [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md): symptoms and fixes.
- [docs/SDK-ASKS.md](docs/SDK-ASKS.md): what this bridge works around in
  the SDK today.
- [CHANGELOG.md](CHANGELOG.md), [CONTRIBUTING.md](CONTRIBUTING.md).

## License

op-mavlink is licensed under the GNU Affero General Public License v3.0
(AGPL-3.0-only); the full text is in [LICENSE](LICENSE). If you cannot meet
the AGPL's terms, for example to ship it inside a closed-source product, a
commercial license is available from Offline Protocol, Inc.:
https://offlineprotocol.com. The Offline Protocol SDK it builds on is
licensed the same way.
