# Integration guide

Step-by-step recipes for putting op-mavlink into a real setup. Each recipe
says what it changes and how to check it worked. Read the README's limits
and security sections first.

Every recipe has the same three steps at the start:

1. Install op-mavlink on both machines (Debian package, tarball or source).
2. Give each bridge a store key and a data directory.
3. Exchange addresses: run `op-mavlink identity -c <config>` on each machine
   and put each address into the other machine's configuration.

## Before you start

### Network between the bridges

The bridges need an IP path between them on one TCP port (14600 in these
examples). That can be an IP mesh radio, a Wi-Fi link, Ethernet, a private
LTE APN, or a VPN. Only one side needs to be reachable: put `listen` on the
side that can accept connections and `[[mesh.peers]] host` on the other. If
both can reach each other, configure both; they settle on one stream.

Open the port on the firewall of the listening side:

```bash
sudo ufw allow 14600/tcp       # or the equivalent nftables/iptables rule
```

### Storage for data_dir

The SDK flushes its state to `data_dir` on every message it stores, on the
same thread that moves all mesh traffic, so a slow disk delays commands and
telemetry in both directions. Use fast local storage: an SSD or eMMC, or at
least an industrial or high-endurance SD card. Avoid USB sticks and network
file systems. If the bridge logs `the SDK held the engine thread`, the
storage is too slow (see TROUBLESHOOTING). Do not put `data_dir` on tmpfs
in production: it holds the identity, and a bridge that loses it gets a new
address that every peer must allow again.

### Keeping clocks in sync

The SDK judges message expiry by the receiver's clock. op-mavlink allows
for a difference between the two bridges' clocks (it measures it and adds
it to the expiry it stamps), and CI tests a two-minute difference. Keeping
the clocks in sync is still better: a bridge cannot allow for a difference
before it has heard from the peer, and logs are easier to compare. A
companion computer with no real-time clock (Raspberry Pi) has the wrong
time after every power cycle until something sets it.

Over the same IP link the bridges use, chrony can serve time from the
ground station to the vehicle. On the ground station (`/etc/chrony/chrony.conf`):

```text
local stratum 8
allow 10.42.0.0/24
```

On the companion computer:

```text
server 10.42.0.1 iburst
makestep 1 -1
```

`makestep 1 -1` lets chrony step the clock at any time instead of slewing
it slowly, which matters when it starts minutes off. Open UDP 123 on the
ground station's firewall. A GPS receiver with PPS on the companion
computer (gpsd and chrony's `refclock`) works without the ground station.
Neither setup is tested in CI.

### Store keys

With the Debian package, the key is generated at install time in
`/etc/op-mavlink/store-key.env` and the systemd unit reads it. Back it up
(with `/var/lib/op-mavlink`) if you need the bridge to keep its address
after a reinstall.

Without the package:

```bash
op-mavlink keygen | sudo tee /etc/op-mavlink/store.key >/dev/null
sudo chmod 600 /etc/op-mavlink/store.key
```

and in the configuration:

```toml
[node]
store_key_file = "/etc/op-mavlink/store.key"
```

### Getting the address with the package installed

The identity is created the first time the bridge or `identity` opens the
data directory. Stop the service, print the address as the service user,
start it again:

```bash
sudo systemctl stop op-mavlink
sudo bash -c 'set -a; . /etc/op-mavlink/store-key.env; \
  runuser -u op-mavlink -- op-mavlink identity -c /etc/op-mavlink/op-mavlink.toml'
sudo systemctl start op-mavlink
```

The address is also logged at every start: `journalctl -u op-mavlink | grep address`.

## Recipe 1: Companion computer on the drone, flight controller on a UART

For a Raspberry Pi or Jetson wired to the flight controller's TELEM port.

1. On the flight controller, set the TELEM port to MAVLink 2 at the baud
   rate you will use. For ArduPilot on SERIAL2: `SERIAL2_PROTOCOL = 2`,
   `SERIAL2_BAUD = 921`. On a Raspberry Pi, disable the serial console and
   enable the UART (`raspi-config`, Interface Options, Serial Port: login
   shell no, hardware yes).
2. Install the arm64 or armhf package:
   `sudo apt install ./op-mavlink_0.1.1-1_arm64.deb` (`armhf` for 32-bit
   Raspberry Pi OS).
3. Edit `/etc/op-mavlink/op-mavlink.toml`:

   ```toml
   [node]
   name = "drone-1"
   data_dir = "/var/lib/op-mavlink"

   [mesh]
   listen = "0.0.0.0:14600"
   [[mesh.peers]]
   host = "10.42.0.1:14600"          # the ground bridge, if reachable
   address = "off1...ground"

   [[endpoint]]
   name = "flight-controller"
   type = "serial"
   device = "/dev/ttyAMA0"            # /dev/ttyTHS1 on Jetson, /dev/ttyACM0 over USB
   baud = 921600

   [traffic.rates]
   GLOBAL_POSITION_INT = 4
   ATTITUDE = 4
   ```

4. `sudo systemctl enable --now op-mavlink`, then
   `journalctl -u op-mavlink -f`. You should see `serial open`, and once
   the ground bridge is up, `peer stream up` and `secure session ready`.

The service user is in the `dialout` group, which owns serial devices on
Debian and Raspberry Pi OS. On Jetson the UART may belong to `tty`; add the
user to it (`sudo usermod -aG tty op-mavlink`).

## Recipe 2: Sharing the flight controller with mavlink-router or MAVProxy

If something else already owns the UART (mavlink-router, MAVProxy, a
companion app), give op-mavlink one of its outputs instead of the port.

mavlink-router (`/etc/mavlink-router/main.conf`):

```ini
[UartEndpoint fc]
Device = /dev/ttyAMA0
Baud = 921600

[UdpEndpoint op-mavlink]
Mode = Normal
Address = 127.0.0.1
Port = 14551
```

op-mavlink, as the UDP server that mavlink-router sends to:

```toml
[[endpoint]]
name = "mavlink-router"
type = "udp-server"
listen = "127.0.0.1:14551"

[traffic]
local_forwarding = false   # mavlink-router already routes between its endpoints
```

With MAVProxy on the companion computer:
`mavproxy.py --master=/dev/ttyAMA0,921600 --out=udpout:127.0.0.1:14551`.

Check: `journalctl -u op-mavlink` shows no errors and the ground station sees
the vehicle. A loop between the two routers is caught by the echo guard
(the `echoes` counter in the stats line rises instead of traffic doubling).

## Recipe 3: Ground station laptop with QGroundControl or Mission Planner

QGroundControl and Mission Planner listen on UDP 14550 and connect to
whatever sends to that port.

```toml
[node]
name = "ground-1"
data_dir = "/var/lib/op-mavlink"

[mesh]
listen = "0.0.0.0:14600"
[[mesh.peers]]
host = "10.42.0.2:14600"           # the drone bridge
address = "off1...drone"

[[endpoint]]
name = "qgroundcontrol"
type = "udp-client"
remote = "127.0.0.1:14550"
```

Start the bridge, then QGroundControl. Leave QGroundControl's default UDP
link on 14550 (Application Settings, Comm Links, AutoConnect to UDP). The
vehicle appears when its first heartbeat arrives.

Make the ground station fit the link:

- QGroundControl and Mission Planner download all parameters on connect.
  On ArduPilot that is about a thousand PARAM_VALUE messages (or an FTP
  transfer), sent reliably. On a slow link this takes a while and delays
  other reliable traffic; let it finish before sending commands.
- Telemetry rates on the ground station side do not change what crosses
  the mesh; `[traffic.rates]` on the drone bridge does.

Note: CI tests the UDP client endpoint with a pymavlink listener and the
full ground station role with pymavlink and MAVProxy. QGroundControl and
Mission Planner themselves are not run in CI.

## Recipe 4: MAVProxy or pymavlink scripts on the ground

```toml
[[endpoint]]
name = "scripts"
type = "udp-server"
listen = "127.0.0.1:14560"
```

```bash
mavproxy.py --master=udpout:127.0.0.1:14560
```

```python
from pymavlink import mavutil
m = mavutil.mavlink_connection("udpout:127.0.0.1:14560", source_system=255)
m.mav.heartbeat_send(mavutil.mavlink.MAV_TYPE_GCS, mavutil.mavlink.MAV_AUTOPILOT_INVALID, 0, 0, 0)
print(m.recv_match(type="HEARTBEAT", blocking=True, timeout=10))
```

A `udpout:` client must send first (a heartbeat is enough) so the bridge
learns where to send. Several clients can share one UDP server endpoint.
For a TCP connection use `type = "tcp-server"` and `tcp:127.0.0.1:5770`.

Ask for telemetry once connected; ArduPilot only streams what a ground
station requests:

```python
m.mav.request_data_stream_send(1, 0, mavutil.mavlink.MAV_DATA_STREAM_ALL, 4, 1)
```

`tests/e2e/sitl_check.py` is a complete example: it waits for the vehicle,
requests streams, uploads and reads back a mission, changes mode, arms and
takes off, all through the bridges.

## Recipe 5: ArduPilot SITL in a lab, two machines or two namespaces

Use this to try the bridge with no hardware, the same way CI does.

On the vehicle side (Linux x86_64; this is the prebuilt Copter stable
binary CI uses, with the default parameters from the same ArduPilot commit):

```bash
base=https://firmware.ardupilot.org/Copter/stable/SITL_x86_64_linux_gnu
curl -fsSLO "$base/arducopter" && chmod +x arducopter
commit="$(curl -fsSL "$base/git-version.txt" | head -1 | awk '{print $2}')"
curl -fsSL -o copter.parm \
  "https://raw.githubusercontent.com/ArduPilot/ardupilot/$commit/Tools/autotest/default_params/copter.parm"
./arducopter --model + --speedup 1 --defaults copter.parm -I0 --serial0 tcp:0 \
  --home -35.363261,149.165230,584,353
```

`--serial0 tcp:0` puts SITL's first MAVLink port on TCP 5760 and makes it
wait for a connection there. It prints `Waiting for connection ... on TCP
port 5760`; start the bridge then.

with the bridge's endpoint:

```toml
[[endpoint]]
name = "sitl"
type = "tcp-client"
remote = "127.0.0.1:5760"
```

On one Linux machine you can reproduce the CI setup exactly: two network
namespaces joined only by the peer-stream port, optionally shaped to a
64 kbit/s radio link:

```bash
cargo build --release
python3 -m venv .venv && .venv/bin/pip install pymavlink MAVProxy
PYTHON=.venv/bin/python tests/e2e/run.sh sitl target/release/op-mavlink ./arducopter ./copter.parm constrained
```

`run.sh fake target/release/op-mavlink clean` does the same with a
pymavlink vehicle instead of SITL.

### Without SITL: the fake vehicle

`tests/e2e/fake_pair.py` (also in the release tarball) plays a vehicle that
sends HEARTBEAT and 50 Hz ATTITUDE and answers COMMAND_LONG, and a ground
station that checks what arrives. It needs `pip install pymavlink`. Point
the vehicle at the vehicle bridge's endpoint and the ground station at the
ground bridge's endpoint:

| Vehicle bridge endpoint | `--vehicle` |
|---|---|
| `udp-server` on 127.0.0.1:14551 | `udpout:127.0.0.1:14551` |
| `tcp-client` to 127.0.0.1:5760 (as in the README quickstart) | `tcpin:127.0.0.1:5760` |
| `serial` on a pty | the other end of the pty, for example `/tmp/ttyVehicle` |

```bash
# vehicle side, runs until Ctrl-C
python3 tests/e2e/fake_pair.py --role vehicle --vehicle tcpin:127.0.0.1:5760
# ground side, prints PASS or FAIL
python3 tests/e2e/fake_pair.py --role gcs --gcs udpout:127.0.0.1:14560
```

With `tcpin:` the fake vehicle listens and the bridge's `tcp-client`
endpoint connects to it, just as it would to SITL. Start the vehicle first,
or wait for the bridge's next retry (every 2 s).

## Recipe 6: Several vehicles and one ground station

Give every vehicle a unique MAVLink system id (ArduPilot `SYSID_THISMAV`)
and its own bridge identity. The ground bridge lists every vehicle:

```toml
[mesh]
listen = "0.0.0.0:14600"

[[mesh.peers]]
host = "10.42.0.11:14600"
address = "off1...drone1"

[[mesh.peers]]
host = "10.42.0.12:14600"
address = "off1...drone2"
```

Each drone bridge allows only the ground bridge. Commands addressed to
system 2 go only to the bridge where system 2 was heard; broadcast traffic
goes to all. Budgets are per peer, so the ground side's total is the sum.

## Recipe 6b: A relay in the middle

If a vehicle cannot reach the ground station directly, a vehicle or mast in
the middle can run a bridge that holds streams to both sides
([examples/relay.toml](../examples/relay.toml)). Relaying is the SDK's job:
the SDK on the relay passes the end bridges' encrypted messages along, and
the relay bridge itself takes part in no MAVLink. Set it up like this:

- The relay bridge listens, lists both end addresses in
  `mesh.relay_allow`, and has no `[[endpoint]]`. `relay_allow` lets those
  addresses hold a stream so the SDK can forward through it, and nothing
  else: the relay neither sends them MAVLink nor accepts any from them.
- Each end bridge dials the relay with `host`, `address` and
  `mavlink = false`, and lists the far end as a peer by `address` only, with
  no `host`, since it cannot reach it directly. That entry is what tells the
  bridge to send to the far end.

```toml
# air.toml (the ground side is the mirror image)
[[mesh.peers]]
address = "off1...ground"           # the far end: MAVLink peer, no host

[[mesh.peers]]
host = "10.42.1.1:14600"            # the relay: stream only
address = "off1...relay"
mavlink = false
```

```toml
# relay.toml
[mesh]
listen = "0.0.0.0:14600"
relay_allow = ["off1...air", "off1...ground"]
```

Without `mavlink = false` the end bridges would treat the relay as a
MAVLink peer: every broadcast frame would also be sent to it (so the first
hop carries everything twice), and the relay could send commands to the
vehicle. 0.1.0 had no way to say this; set it when you upgrade.

CI runs exactly this chain, with one relay bridge between two network
namespaces that have no IP path to each other (`tests/e2e/relay.sh`), and
checks that the relay received no MAVLink and that neither end queued any
for it. In those runs a command through the relay was acknowledged in 0.2 to 0.5 s on a clean link and 0.9 to 1.4 s on the constrained one (64 kbit/s, 50 ms delay, 1% loss per hop). Chains with more than one relay are not tested.
Telemetry toward a peer with no direct stream goes through acknowledged
delivery with a 3 s expiry (`telemetry_without_direct_link`), so keep the
rates low on relayed paths.

## Recipe 7: Running under systemd without the package

```bash
sudo useradd --system --home /var/lib/op-mavlink --shell /usr/sbin/nologin op-mavlink
sudo usermod -aG dialout op-mavlink
sudo install -m 755 op-mavlink /usr/bin/op-mavlink
sudo install -d -m 755 /etc/op-mavlink
sudo install -m 644 op-mavlink.toml /etc/op-mavlink/op-mavlink.toml
printf 'OFFLINE_PROTOCOL_STORE_KEY=%s\n' "$(op-mavlink keygen)" | sudo tee /etc/op-mavlink/store-key.env >/dev/null
sudo chmod 600 /etc/op-mavlink/store-key.env
sudo install -m 644 op-mavlink.service /etc/systemd/system/op-mavlink.service
sudo systemctl daemon-reload
sudo systemctl enable --now op-mavlink
```

The unit runs as `op-mavlink`, keeps state in `/var/lib/op-mavlink`
(`StateDirectory`), restarts on failure after 2 s, and runs with a read-only
system (`ProtectSystem=strict`).

## Recipe 8: Containers

There is no published image. To run in a container, copy the binary into a
small base image, mount the data directory and pass the store key:

```dockerfile
FROM debian:bookworm-slim
COPY op-mavlink /usr/bin/op-mavlink
ENTRYPOINT ["/usr/bin/op-mavlink", "run", "-c", "/etc/op-mavlink/op-mavlink.toml"]
```

```bash
docker run --rm --network host \
  -v /etc/op-mavlink:/etc/op-mavlink:ro -v /var/lib/op-mavlink:/var/lib/op-mavlink \
  --env-file /etc/op-mavlink/store-key.env \
  --device /dev/ttyAMA0 op-mavlink
```

`--network host` keeps UDP endpoints simple. Containers are not tested in CI.

## Checking it works

- `journalctl -u op-mavlink` (or the terminal) shows `peer stream up` and
  `secure session ready` for each peer.
- Every `stats_interval_s` (60 s) there is a `stats` line and one
  `peer stats` line per peer. `frames_out` should rise on both sides;
  `coalesced` rising on the drone side is normal (telemetry being thinned).
- A `peer stream refused: the address is not on the allow list` warning
  means a device outside your allow list tried to connect. `refused` above
  zero in the stats line means batches from such an address reached the
  bridge through the mesh and were dropped.
- `OP_MAVLINK_LOG=debug` shows every refused stream with the reason.

See [TROUBLESHOOTING.md](TROUBLESHOOTING.md) when something is off.
