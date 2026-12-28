# Configuration

op-mavlink reads one TOML file, given with `--config` (`-c`). Unknown keys
are an error, so a typo stops the bridge at start instead of being ignored.
Check a file without running it:

```bash
op-mavlink check -c /etc/op-mavlink/op-mavlink.toml
```

Logging is set with the `OP_MAVLINK_LOG` environment variable, using
`tracing` filter syntax. The default is
`info,offline_protocol=warn,openmls=warn`. Use `OP_MAVLINK_LOG=debug` to see
every stream, send failure and dropped body.

## `[node]`

| Key | Default | Meaning |
|---|---|---|
| `name` | required | Profile name, 1 to 64 letters, digits, `-` or `_`. With `app_label` it selects the identity in `data_dir`. Changing it creates a new identity with a new address. |
| `data_dir` | required | Directory for the sealed identity (`identity/`), delivery state (`state/`) and the session id of the last run (`session-<name>`, see below). Created with mode 0700. Back it up together with the store key. |
| `app_label` | `"op-mavlink"` | The SDK application label. Use the same value on every bridge of one deployment. Changing it creates a new identity. |
| `store_key_env` | `"OFFLINE_PROTOCOL_STORE_KEY"` | Environment variable that holds the store key, 64 hex digits. |
| `store_key_file` | unset | File that holds the store key (hex, surrounding whitespace ignored). Used instead of the environment variable when set. Keep it mode 0600. |

The store key seals the identity on disk. Create one with
`op-mavlink keygen`. If you lose it, the identity cannot be opened and the
bridge refuses to start; delete `data_dir` to start over with a new address
(and update the allow lists of the other bridges).

Only one process can open a `data_dir` at a time. `op-mavlink identity`
fails while the bridge is running with the same `data_dir`.

Every run of the bridge has a session id, which other bridges use to tell
that it restarted. The id is based on the clock but is always higher than
the last one, which is kept in `data_dir/session-<name>`, so restarts are
recognised at once even on a computer whose clock goes back after a power
cycle (a Raspberry Pi without a real-time clock or network time). If the
file cannot be written, the bridge logs a warning and still runs; other
bridges then accept its telemetry after a short wait instead of at once
(see [ARCHITECTURE.md](ARCHITECTURE.md), "Restarts").

## `[mesh]`

| Key | Default | Meaning |
|---|---|---|
| `listen` | unset | `ip:port` to accept peer streams on, for example `"0.0.0.0:14600"`. Unset means this bridge only dials out. |
| `peers` | `[]` | Bridges to dial, as `[[mesh.peers]]` tables (below). |
| `allow` | `[]` | Addresses (`off1...`) allowed to exchange MAVLink with this bridge, in addition to every `address` under `peers` that has `mavlink = true`. |
| `relay_allow` | `[]` | Addresses allowed to hold a peer stream with this bridge so the SDK can forward through it, but not to exchange MAVLink with it. On a relay, list the bridges it relays between here. An address cannot be in both `allow` and `relay_allow`. |
| `allow_any_peer` | `false` | Admit any device that proves an identity. Explicit relay-only addresses still carry only relay traffic. For lab use only: anyone who can reach `listen` could then send commands to your vehicle. |
| `max_streams` | `16` | Peer streams held at once. Inbound streams are also capped at 12 in total and 4 per remote IP. |

### `[[mesh.peers]]`

| Key | Default | Meaning |
|---|---|---|
| `host` | unset | `host:port` to dial. Host names are resolved at every attempt. The bridge keeps one stream up: 1 s after a working stream goes down it dials again, then backs off from 1 s to 30 s while dials fail. |
| `address` | unset | The peer's address. When set, the stream must prove exactly this address or it is closed, and the address is allowed. |
| `mavlink` | `true` | Exchange MAVLink with this peer. Set `false` for a relay: the stream is held so the SDK can forward messages through it, but the bridge sends the relay no MAVLink and drops any it sends. Needs `address`. |

At least one of `host` and `address` is required. An entry with only
`address` allows that peer without dialling it (it dials you). An entry
with only `host` dials, but the peer is admitted only if its address is
allowed somewhere else or `allow_any_peer` is on.

Both bridges may dial each other. When two streams prove the same address,
the one opened by the lower address is kept, as every Offline Protocol
implementation does, so the pair settles on one stream.

## `[[endpoint]]`

At least one endpoint is required, except on a pure relay: a bridge with no
MAVLink peers (only `relay_allow` or `mavlink = false` entries, and
`allow_any_peer` off) may have none. Each endpoint has a `type` and an
optional `name` used in logs.

| `type` | Keys | Behaviour |
|---|---|---|
| `serial` | `device`, `baud` (default 57600) | Opens the port 8N1 without flow control. Reopens every 2 s while the device is missing. |
| `udp-server` | `listen` | Binds `listen`. Sends to every address that sent it a datagram in the last 60 s, at most 32 of them; when a 33rd address sends, the one heard from least recently is dropped. This is mavlink-router's server mode; MAVProxy `--master=udpout:HOST:PORT` and pymavlink `udpout:` connect to it. |
| `udp-client` | `remote`, `listen` (optional bind address) | Sends to `remote` and accepts datagrams from anyone. QGroundControl and Mission Planner listen on UDP 14550, so `remote = "127.0.0.1:14550"` reaches them. |
| `tcp-server` | `listen` | Accepts TCP clients, at most 16 at once (more are refused with a warning). Each client is a separate endpoint for routing. |
| `tcp-client` | `remote` | Connects to a TCP server (ArduPilot SITL on 5760, mavlink-router, MAVProxy `--out tcpin:`). Reconnects every 2 s. |

MAVLink endpoints carry plain MAVLink. Bind servers to `127.0.0.1` unless
another machine must reach them.

Frames read on one endpoint are also forwarded to the other local endpoints
(see `traffic.local_forwarding`), routed by target system and component.

## `[traffic]`

| Key | Default | Meaning |
|---|---|---|
| `max_bytes_per_sec` | `16000` | Budget per peer, in bytes per second. It counts the frames, base64 growth and an estimated 160 bytes of SDK overhead per message. Reliable frames always go and spend it; telemetry waits while it is spent. Minimum 256. |
| `flush_interval_ms` | `50` | How often queued frames are handed to the SDK. Lower means less latency and more, smaller messages. 1 to 5000. |
| `max_batch_bytes` | `2048` | Largest batch of frames in one SDK message. 280 to 65536. |
| `default_rate_hz` | `2.0` | Rate for telemetry messages without their own entry in `[traffic.rates]`. |
| `heartbeat_rate_hz` | `1.0` | Rate for HEARTBEAT. |
| `command_ttl_ms` | `15000` | Lifetime of a reliable frame starting when the bridge queues it for a peer. Waiting for the next flush or the peer clock consumes this time. Frames batched together share the earliest expiry, up to 50 ms earlier for newer frames. Minimum 1000. |
| `telemetry_ttl_ms` | `3000` | Expiry of telemetry sent through acknowledged delivery (see below). Minimum 1000. |
| `telemetry_max_age_ms` | `3000` | A telemetry value that waited this long in the bridge is discarded unsent. |
| `telemetry_without_direct_link` | `"reliable"` | Toward a peer with no direct stream: `"reliable"` sends telemetry through the SDK's acknowledged delivery with `telemetry_ttl_ms` expiry and low priority (so the SDK can carry it over more than one hop); `"drop"` sends no telemetry to that peer. |
| `reliable_queue_frames` | `1024` | Reliable frames queued per peer before the oldest are dropped. |
| `forward_unknown` | `true` | Forward message ids that are not in the bundled ArduPilot dialect (which includes `common`). Their CRC cannot be checked. They are treated as telemetry. |
| `local_forwarding` | `true` | Forward frames between local endpoints, as mavlink-router does. Set `false` if another router already does this. |
| `dedup_window_ms` | `1000` | An identical frame seen again within this window is a duplicate or an echo and is dropped. |
| `reorder_hold_ms` | `2000` | A reliable batch that arrives before one sent earlier waits this long for it, then the bridge skips the missing one and moves on. Longer waits keep order through slower relays; shorter waits cut the delay a lost batch adds to the commands behind it. It also sets how long a receiver waits before it accepts telemetry from a peer whose session id went backwards: the longer of 5 s and twice this value. |
| `stats_interval_s` | `60` | How often counters are logged at info level. `0` turns it off. |

### `[traffic.rates]`

Per-message telemetry rates in Hz, by MAVLink name or numeric id. `0`
means never send that message over the mesh.

```toml
[traffic.rates]
GLOBAL_POSITION_INT = 4
ATTITUDE = 4
VFR_HUD = 2
SYS_STATUS = 1
"33" = 4          # by id
SERVO_OUTPUT_RAW = 0
```

The rate applies per vehicle, component and message, and per instance for
messages that carry several (BATTERY_STATUS by `id`, DISTANCE_SENSOR by
`id`, SERVO_OUTPUT_RAW by `port`, NAMED_VALUE_FLOAT and NAMED_VALUE_INT and
DEBUG_VECT by `name`, DEBUG by `ind`).

### `[traffic.classes]`

Moves a message to another class: `"reliable"`, `"latest"` or `"drop"`.

```toml
[traffic.classes]
GPS_RTCM_DATA = "latest"        # send RTK corrections, latest value only
FILE_TRANSFER_PROTOCOL = "drop" # make ground stations use PARAM_REQUEST_LIST
```

Defaults:

- **reliable**: SET_MODE, PARAM_REQUEST_READ, PARAM_REQUEST_LIST,
  PARAM_VALUE, PARAM_SET, the mission protocol (MISSION_ITEM,
  MISSION_ITEM_INT, MISSION_REQUEST, MISSION_REQUEST_INT, MISSION_COUNT,
  MISSION_REQUEST_LIST, MISSION_REQUEST_PARTIAL_LIST,
  MISSION_WRITE_PARTIAL_LIST, MISSION_SET_CURRENT, MISSION_CLEAR_ALL,
  MISSION_ITEM_REACHED, MISSION_ACK), SET_GPS_GLOBAL_ORIGIN,
  REQUEST_DATA_STREAM, COMMAND_INT, COMMAND_LONG, COMMAND_ACK,
  COMMAND_CANCEL, FILE_TRANSFER_PROTOCOL, AUTOPILOT_VERSION,
  AUTOPILOT_VERSION_REQUEST, FENCE_POINT, FENCE_FETCH_POINT, RALLY_POINT,
  RALLY_FETCH_POINT, SET_HOME_POSITION, STATUSTEXT, PARAM_EXT_REQUEST_READ,
  PARAM_EXT_REQUEST_LIST, PARAM_EXT_VALUE, PARAM_EXT_SET, PARAM_EXT_ACK.
  COMMAND_LONG, COMMAND_INT, COMMAND_ACK, COMMAND_CANCEL and SET_MODE go at
  the SDK's critical priority, the rest at high priority.
- **drop**: PING, MANUAL_CONTROL, RC_CHANNELS_OVERRIDE, MANUAL_SETPOINT,
  SET_ATTITUDE_TARGET, TIMESYNC, LOG_REQUEST_DATA, LOG_DATA,
  GPS_INJECT_DATA, DATA_TRANSMISSION_HANDSHAKE, ENCAPSULATED_DATA,
  GPS_RTCM_DATA, LOGGING_DATA, LOGGING_DATA_ACKED, LOGGING_ACK.
- **latest**: everything else.

## Sizing the budget

Start from the slowest hop between the two bridges and leave headroom for
the SDK's own acknowledgements and session traffic:

| Path | Suggested `max_bytes_per_sec` | Suggested telemetry |
|---|---|---|
| Wi-Fi or Ethernet | 16000 (default) or more | defaults, or 4 to 10 Hz for position and attitude |
| IP mesh radio at a few hundred kbit/s | 8000 to 16000 | 2 to 4 Hz |
| Radio link around 64 kbit/s | 3000 to 4000 | defaults (2 Hz, heartbeat 1 Hz) |
| Any path with a Bluetooth LE hop | 1000 to 2000 | 1 Hz, and drop what you do not watch |

The CI constrained runs use 4000 bytes/s on a 64 kbit/s link.

## Example: drone

```toml
[node]
name = "drone-1"
data_dir = "/var/lib/op-mavlink"

[mesh]
listen = "0.0.0.0:14600"
[[mesh.peers]]
host = "10.42.0.1:14600"
address = "off1...ground"

[[endpoint]]
name = "flight-controller"
type = "serial"
device = "/dev/ttyAMA0"
baud = 921600

[traffic.rates]
GLOBAL_POSITION_INT = 4
ATTITUDE = 4
```

## Example: ground station

```toml
[node]
name = "ground-1"
data_dir = "/var/lib/op-mavlink"

[mesh]
listen = "0.0.0.0:14600"
[[mesh.peers]]
host = "10.42.0.2:14600"
address = "off1...drone"

[[endpoint]]
name = "qgroundcontrol"
type = "udp-client"
remote = "127.0.0.1:14550"
```

## Example: relay in the middle

A bridge that only lets the SDK forward between two others, with no
MAVLink of its own and no endpoint:

```toml
[node]
name = "relay-1"
data_dir = "/var/lib/op-mavlink"

[mesh]
listen = "0.0.0.0:14600"
relay_allow = ["off1...drone", "off1...ground"]
```

and on each end bridge, the relay as a stream-only peer:

```toml
[[mesh.peers]]
host = "10.42.1.1:14600"
address = "off1...relay"
mavlink = false
```

More in [examples/](../examples).
