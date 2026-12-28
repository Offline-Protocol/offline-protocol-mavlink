# Troubleshooting

Turn on detail first: `OP_MAVLINK_LOG=debug op-mavlink run -c ...`, or for
the service, `sudo systemctl edit op-mavlink` and add
`Environment=OP_MAVLINK_LOG=debug` under `[Service]`.

## The bridge does not start

**`the store key is missing: set OFFLINE_PROTOCOL_STORE_KEY`**
The key is not in the environment. Export it, set `store_key_file`, or check
that the systemd unit's `EnvironmentFile` exists and holds
`OFFLINE_PROTOCOL_STORE_KEY=<64 hex digits>`.

**`the store key must be 64 hex digits`**
The value is not 32 bytes of hex. Create one with `op-mavlink keygen`.

**`opening the identity store in ...` with a wrong-key error**
The data directory was created with a different store key. Use the
original key. If it is lost, move the data directory away (nothing is
deleted automatically) and start again; the bridge gets a new address, so
update the other bridges' allow lists.

**`opening the identity store ...` saying it is in use**
Another process has the same `data_dir` open: usually the service is
running while you run `op-mavlink identity`. Stop the service first.

**`binding mesh.listen ...`**
Another program uses the port, or the address is not on this machine.

**`unknown field` or `unknown MAVLink message name`**
A typo in the configuration. `op-mavlink check -c <file>` names the key.

**`duplicate key` (TOML)**
A table such as `[mesh]` appears twice, usually after pasting a block from
the docs under one that was already there. Merge the two into one.

**`at least one [[endpoint]] is required`**
Only a relay with no MAVLink peers may run without an endpoint. If this
bridge is meant to be a relay, list the end bridges in `mesh.relay_allow`
(or as `[[mesh.peers]]` with `mavlink = false`), not in `mesh.allow`.

## The bridge exits with `the mesh engine stopped unexpectedly`

The engine thread ended while the bridge was running. Check the preceding
log entries for the cause. The packaged systemd service restarts the
bridge. If you run it directly, restart it after resolving the error.
A peer disconnecting or a temporary loss of connectivity does not trigger
this exit.

## Warnings you can ignore

**`Key package private key no longer in provider storage, pruning stale entry`**
(warn, from the SDK), usually on the first run after `op-mavlink identity`
created the identity. The SDK found a key package it had prepared whose
private half was not saved, deletes it and makes a fresh one. Nothing is
lost. If `secure session ready` follows, it is harmless.

**`cannot save the session id`**
The bridge could not write `data_dir/session-<name>`, usually because the
data directory is read-only or full. The bridge runs. After a restart with
the clock set back, other bridges take about 5 s (see `reorder_hold_ms`)
longer than usual to accept its telemetry. Fix the directory permissions or
free some space.

## The bridges do not connect

Look for `peer stream up` on both sides.

- **Nothing in the log about the peer.** The dialing side cannot reach
  `host`. Check with `nc -vz <host> 14600` from the dialing machine. Check
  the firewall on the listening side and that `listen` is not `127.0.0.1`
  when the peer is on another machine.
- **`peer stream refused: the address is not on the allow list`** (warn).
  The other bridge proved an address this one does not allow. Copy the
  address from that bridge's log (`this bridge's address`) into
  `mesh.allow` or `[[mesh.peers]] address`.
- **`stream closed: the preamble proves ... but the stream was opened toward ...`**
  (debug). The `address` under `[[mesh.peers]]` does not match the bridge
  at that host. The address changes if `node.name`, `node.app_label` or
  the data directory changed on that machine.
- **`stream closed: no preamble within the deadline`** (debug). Something
  that is not an op-mavlink bridge or Offline Protocol node answered on that
  port.
- **`peer stream refused: another stream already holds this address`**
  (warn), once, right after start. Normal when both sides dial each other:
  they keep one stream.
- **`peer stream up` but no `secure session ready`.** The MLS session is
  still forming; it normally takes under a second on a clean link and a few
  seconds on a slow one. If it never appears, look for `secure session
  failed` and check both sides run the same `app_label`.

## Connected, but the ground station sees no vehicle

- **No frames from the flight controller.** Check the drone bridge log for
  `serial open` (or `TCP connected`) and that `local_in` in the `stats` line
  rises. If it stays 0: wrong device, wrong baud rate, the port is set to a
  protocol other than MAVLink on the autopilot, or another program owns
  the port.
- **`mesh_in` stays 0 on the ground side.** Check `frames_out` in the drone
  bridge's `peer stats` for that peer. If it is 0 while `local_in` rises,
  the frames are not leaving: the peer address is missing from the
  configuration (a bridge sends only to known peers).
- **UDP server endpoint and nothing arrives.** A UDP server sends only to
  clients that have sent it something in the last 60 s. MAVProxy and
  pymavlink in `udpout:` mode send a heartbeat first; QGroundControl does
  not, so use a `udp-client` endpoint toward QGroundControl's 14550.
- **Telemetry stops after a while but heartbeats continue.** ArduPilot
  stops streams when the ground station that requested them goes quiet.
  Make sure the ground station keeps sending heartbeats.
- **Two vehicles with the same system id.** Routing gets confused. Give
  each vehicle a unique `SYSID_THISMAV` (ArduPilot) or `MAV_SYS_ID` (PX4).
- **The vehicle disappears for a few seconds after its bridge restarts.**
  Normal right after a restart while the stream and session come back
  (about 2 to 5 s). If it takes longer, check the vehicle bridge's log for
  `cannot save the session id`; the ground bridge's `peer stats` line shows
  `restarts` going up by one when it noticed the restart.
- **A TCP ground station cannot connect: `TCP client refused: too many
  clients`.** A `tcp-server` endpoint holds at most 16 clients. Close idle
  ones or give the extra tools their own endpoint.
- **A `udp-server` client stops receiving when many tools are attached.**
  A UDP server sends to at most 32 addresses; the least recently heard one
  is dropped when a new one sends. Use a second endpoint.
- **Frames missing right after the ground bridge restarts, on a
  `udp-server` endpoint.** A restarted UDP server knows no clients until
  they send again (MAVProxy and pymavlink send a heartbeat once a second).
  Commands and status text the SDK held during the restart can arrive in
  that second and go nowhere. A `udp-client` endpoint toward a ground
  station that listens (QGroundControl, Mission Planner, `udpin:`) has no
  such gap.

## Clocks

**`this peer's clock differs from ours`** (warn, with `ahead_ms`). The two
machines' clocks are at least 2 s apart. The bridge allows for it when it
stamps message expiry, so commands and acknowledgements still go, but:

- right after a bridge starts, before it has heard from the peer, a few
  reliable messages can be dropped by a peer whose clock is ahead;
- with a large difference, a sender keeps resending undeliverable messages
  for longer;
- logs on the two machines are hard to line up.

Sync the clocks: see [INTEGRATION.md, "Keeping clocks in sync"](INTEGRATION.md#keeping-clocks-in-sync).
`clock_ahead_ms` in `peer stats` shows the current estimate (`unknown`
until the peer has sent something).

**Commands or acknowledgements vanish in one direction only, and the SDK
logs `message failed reason=Message expired`.** Usually a clock that is far
off on one side and a peer that has not been heard from yet. Check
`clock_ahead_ms`; if it is `unknown`, the peer has sent nothing this bridge
could measure.

## Relays

- **The relay's `stats` line shows `mesh_in` above 0, or the end bridges
  show `peer stats` for the relay's address.** The relay is configured as a
  MAVLink peer. On the ends, add `mavlink = false` to the relay's
  `[[mesh.peers]]` entry; on the relay, move the end addresses from
  `mesh.allow` to `mesh.relay_allow`. Otherwise the first hop carries every
  broadcast frame twice and the relay can send commands to the vehicle.
- **`batch from an address that is not allowed to exchange MAVLink`** on an
  end bridge, naming the relay: the relay still has the end in `mesh.allow`
  and sends MAVLink from its own endpoint. Use `relay_allow` there.
- **Nothing arrives across the relay.** Each end needs the far end as a
  `[[mesh.peers]]` entry with `address` (and no `host`): without it the
  bridge has nobody to send to.

## It works but is slow or choppy

- **Commands take seconds.** On a slow link, a reliable backlog (a
  parameter download, a mission upload) is in front of them. Watch
  `reliable_queued` in `peer stats`. Wait for the download to finish, or
  make the ground station fetch fewer parameters.
- **Telemetry updates rarely.** Raise the rate for the messages you watch in
  `[traffic.rates]` on the vehicle-side bridge, and the budget if the link
  can take it. `coalesced` rising is normal; `expired` rising means the
  budget is too small for the rates you asked for.
- **Telemetry thins out on a slow or lossy link, `backlogged` rising.**
  The link carries less than the budget. While more than about one second
  of the budget (at least 4 KB) is on its way to a peer and not yet
  acknowledged, or (Linux) data in flight waits more than 300 ms in queues
  along the path (the stream's round trip above its minimum), the bridge
  sends only commands, acknowledgements, the mission, parameters and
  STATUSTEXT, and keeps the newest telemetry values until there is room,
  so commands do not wait behind old telemetry. About once a second the
  newest values (up to 320 bytes) go anyway, so the picture stays current
  even if the backlog never clears. This is working as intended; lower
  `max_bytes_per_sec` toward what the link carries if you want steadier
  telemetry.
- **Latency grows over minutes.** On Linux the bridge counts data the peer
  has not acknowledged yet, in flight on the link included, and holds
  telemetry back when there is too much, so this should not happen from
  telemetry. On macOS only the bridge's own queue is counted, and a link
  with a deep queue can still delay commands. If it does happen on Linux,
  a reliable backlog is the cause (see the first item), or the SDK is
  relaying other traffic through this stream.
- **HEARTBEAT drops for seconds on a good link, both directions at once,
  with `the SDK held the engine thread` in the log.** The SDK writes its
  state to `data_dir` durably (each write is flushed to the disk) and does
  so on the thread that also moves every message, so while a flush waits,
  nothing crosses the mesh. The warning sums those waits every 10 s. Put
  `data_dir` on fast local storage (an SSD or eMMC; an industrial or
  high-endurance SD card at least), not a slow SD card, USB stick or
  network file system. In CI, on the runner's disk, single calls took up to
  1 s and HEARTBEAT gaps reached 3 to 6 s; with `data_dir` on tmpfs there
  were none.
- **`endpoint_overflow` rising.** A local endpoint cannot keep up, usually a
  serial link at a low baud rate receiving more than it can carry. Raise the
  baud rate or lower rates on the other side.

## Signing

- **Signed frames rejected by the autopilot or ground station.** The bridge
  does not change signed frames. Check that both ends use the same key and
  that clocks are sane (MAVLink signing timestamps are based on time since
  2015). The receiving bridge restores send order and drops telemetry that
  was overtaken, and coalesced or expired telemetry is never sent, so a
  receiver sees gaps, which signing allows. If the peer stats line shows
  `skipped` rising, reliable batches are being lost or delayed past
  `reorder_hold_ms`; a batch that turns up after its place was skipped is
  still delivered (`late`) and the receiver may reject it if it is signed.
  Raise `reorder_hold_ms` on slow relays.

## Debug counters

The `stats` line (every `stats_interval_s` seconds and at shutdown):

| Counter | Meaning |
|---|---|
| `local_in` | Frames read from local endpoints |
| `mesh_in` | Frames received from the mesh |
| `duplicates` | Frames from the mesh already seen within the dedup window |
| `echoes` | Frames a local endpoint sent back after the bridge delivered them |
| `policy_dropped` | Frames of the `drop` class |
| `endpoint_overflow` | Frames dropped because an endpoint's queue was full |
| `refused` | Batches from senders that are not allowed |
| `malformed` | Batches or frames from the mesh that did not parse |
| `send_failures` | Sends the SDK refused, for example telemetry before the session is ready |
| `refused` (relay case) | Also counts batches from a relay-only peer, which are never accepted |

The `peer stats` line, per peer: `linked` (a direct stream is up),
`clock_ahead_ms` (how far the peer's clock is ahead of this one, negative
if behind), `reliable_queued`, `reliable_overflow`, `latest_waiting`, `coalesced`,
`expired`, `keys_refused` (telemetry from a new sender or message refused
because the table was full), `backlogged` (flushes that held telemetry back
because too much was on its way to the peer, see above), `overtaken`
(signed telemetry dropped because a newer frame from the same
sender went first), `frames_out`, `bytes_out`, and on the receiving side `held`
(reliable batches that arrived early and waited), `skipped` (gaps given up
on after `reorder_hold_ms`), `late` (reliable batches delivered out of
order: after their place was skipped, sent before this bridge started, or
from the sender's previous run), `stale` (telemetry dropped because newer
traffic had already been delivered, an earlier reliable batch was missing,
or it came from the sender's previous run), `repeated` (batches that
arrived a second time and were dropped) and `restarts` (times the sender
was seen to restart).

Peer stats lines appear only for MAVLink peers, not for relay-only ones.
