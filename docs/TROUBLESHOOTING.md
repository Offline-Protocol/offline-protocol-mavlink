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

## It works but is slow or choppy

- **Commands take seconds.** On a slow link, a reliable backlog (a
  parameter download, a mission upload) is in front of them. Watch
  `reliable_queued` in `peer stats`. Wait for the download to finish, or
  make the ground station fetch fewer parameters.
- **Telemetry updates rarely.** Raise the rate for the messages you watch in
  `[traffic.rates]` on the vehicle-side bridge, and the budget if the link
  can take it. `coalesced` rising is normal; `expired` rising means the
  budget is too small for the rates you asked for.
- **Latency grows over minutes.** The budget is above what the link can
  carry, so frames queue in TCP and in the SDK. Lower
  `max_bytes_per_sec` until latency stays flat.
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

The `peer stats` line, per peer: `linked` (a direct stream is up),
`reliable_queued`, `reliable_overflow`, `latest_waiting`, `coalesced`,
`expired`, `overtaken` (telemetry dropped because a command, ack or other
reliable frame from the same sender went first), `frames_out`, `bytes_out`, and on the receiving side `held`
(reliable batches that arrived early and waited), `skipped` (gaps given up
on after `reorder_hold_ms`), `late` (batches delivered after their place
was skipped) and `stale` (telemetry dropped because newer traffic had
already been delivered) and `repeated` (batches that arrived a second time
and were dropped).
