# Architecture

This document explains how a MAVLink frame gets from a flight controller on
one side to a ground station on the other, and why the bridge is built the
way it is.

## Components

```mermaid
flowchart TB
  subgraph bridge["op-mavlink process"]
    EP["Endpoints<br/>serial, UDP, TCP<br/>(tokio tasks)"]
    SC["Frame scanner<br/>v1/v2, CRC"]
    RT["Router<br/>sysid/compid tables,<br/>dedup, echo guard"]
    PQ["Per-peer queues<br/>reliable FIFO +<br/>latest-value table,<br/>byte budget"]
    EN["SDK engine thread<br/>OfflineProtocol:<br/>MLS, acks, retry,<br/>store-and-forward"]
    ST["Peer streams<br/>TCP, preamble,<br/>one per address"]
  end
  FC[Flight controller / GCS] <--> EP
  EP --> SC --> RT
  RT --> PQ --> EN
  EN --> RT
  EN <--> ST
  ST <--> NET[(IP network)]
```

- **Endpoints** read bytes and write frames. Each runs as its own task and
  reconnects on its own. A TCP server gives each client its own endpoint id.
- **Frame scanner** cuts a byte stream or datagram into whole MAVLink
  frames. It checks the CRC for every message id in the bundled ArduPilot
  dialect (which includes `common`) and resynchronises after garbage.
- **Router** decides where a frame goes and keeps loops out.
- **Per-peer queues** decide when a frame leaves for each mesh peer.
- **SDK engine** is the Offline Protocol SDK's `OfflineProtocol` from the
  `offline-protocol` crate (0.36.0), on its own thread.
- **Peer streams** are TCP connections that carry the SDK's peer-stream
  framing.

## Why these choices

**Rust on the `offline-protocol` crate.** The SDK engine is a Rust crate
with the host supplying transport I/O. Using it directly gives a single
static binary with no Python runtime, which matters on a companion computer,
and the same engine code the SDK's own bindings use. The engine is driven
the way the SDK's own Rust host example
(`crates/offline-protocol-webrtc-direct/examples/listener`) drives it.

**TCP peer streams.** The SDK's Rust engine has no sockets of its own: the
host owns them and feeds the engine's peer-stream slot. On Linux and macOS
the bridge implements that slot over TCP, following the SDK's peer-stream
framing chapter (`docs/spec/stream-framing.md` in the SDK): a big-endian
`u32` length before every body, the signed identity assertion as the first
frame in each direction, verified with the SDK's own `PeerStreamReader`
and `verify_identity_assertion`. TCP runs over anything that carries IP:
Wi-Fi, Ethernet, IP mesh radios, private LTE, a VPN. Bluetooth LE is not
available to a Rust host on Linux today (see [SDK-ASKS.md](SDK-ASKS.md)).

**Raw bytes, never re-encoded.** Frames cross the mesh exactly as they were
read. That keeps MAVLink 2 signatures valid, keeps extension fields and
messages from other dialects, and means the bridge cannot introduce an
encoding bug. Decoding happens only on a copy, to find the target system and
component and, for a few messages, the instance.

**The `mavlink` crate (0.21) for definitions only.** It supplies CRC_EXTRA,
message names, and target fields. The bridge does not use its connection
types, because those decode and re-encode.

## Message flow

### Local endpoint to the mesh

1. An endpoint reads bytes; the scanner returns frames.
2. **Echo guard.** If the identical frame was delivered from the mesh in the
   last `dedup_window_ms`, it is an echo (for example a router that sends
   everything back) and is dropped.
3. **Learn.** The frame's system and component are recorded as living on
   this endpoint. Each component's route ages independently of other
   traffic on the endpoint.
4. **Route.** The target is read from the frame (`target_system`,
   `target_component`; 0 when the message has none).
   - Target 0 (broadcast): to every other local endpoint, and to every peer.
   - Target lives on a local endpoint: only there; it never crosses the mesh.
   - Target lives behind a peer (learned from that peer's frames): only to
     that peer.
   - Target not seen yet: to every other local endpoint and every peer.
5. **Classify** (reliable, latest or drop, see below). Dropped frames stop
   here.
6. **Queue** per peer: reliable frames in a FIFO, latest frames in a table
   keyed by (system, component, message id, instance), replacing any unsent
   value. The frame is remembered as sent to the mesh, so it is recognised
   if it comes back.

### Queues to the SDK

Every `flush_interval_ms` (50 ms), each peer's queue is polled:

1. Refill the byte budget (`max_bytes_per_sec`, at most one second's worth).
2. Take every reliable frame. Reliable frames are never held by the budget,
   but they spend it.
3. Drop latest values older than `telemetry_max_age_ms`.
4. If budget remains, take latest values whose rate interval has passed,
   the one that has waited longest first, until the budget runs out.
5. A signed latest value that a newer frame from the same sender has
   overtaken (the newer frame goes now, this value is still waiting for its
   rate interval or for budget) is never sent after it, because a signing
   receiver would reject it as older. A HEARTBEAT goes just ahead of the
   newer frame once half its interval has passed, budget or not, so ground
   stations keep seeing the vehicle during long parameter or mission
   transfers. Any other overtaken value is dropped (`overtaken`) and the
   next value replaces it. Unsigned values have no such constraint and keep
   waiting.
6. Put what was taken back in arrival order and cut it into batches at
   every change of class (and at `max_batch_bytes`). Frames from one sender
   therefore leave in the order they arrived, which MAVLink 2 signing needs:
   a receiver rejects a signed frame whose timestamp is not newer than the
   last one it accepted from that sender.

Each batch becomes one SDK message, `opmav2:` plus base64 of a kind byte,
three ordering counters and length-prefixed frames (the layout is in
`src/wire.rs`). The counters are the sender's session id (one per run of
the bridge, see "Restarts" below), a per-peer batch counter and a per-peer
reliable index; the receiver uses them to restore send order (below). The
header also carries the sender's wall clock, used to allow for clock
differences in message expiry (see "Clocks" below). This is version 2 of
the layout (`opmav2:`); 0.1.1 still reads 0.1.0's `opmav1:`, but 0.1.0
ignores version 2, so upgrade every bridge of a deployment together.

- **Reliable batch**: `send_message_with` at critical priority when it
  holds a command-family frame, high priority otherwise, with
  `expires_at_ms = now + command_ttl_ms - queue_age_ms` plus the peer's
  clock lead (see "Clocks"). The oldest frame sets the batch age. Frames
  queued more than 50 ms apart go in separate batches. The SDK acknowledges and retries
  it, keeps it across a broken stream (store-and-forward), and drops it when
  it expires.
- **Latest batch**: `send_message_with` with `ephemeral: true`, which the
  SDK sends once over the live direct stream, never acknowledged or
  retried. If the peer has no direct stream and
  `telemetry_without_direct_link = "reliable"`, the bridge sends it through
  acknowledged delivery instead, at low priority with
  `expires_at_ms = now + telemetry_ttl_ms`, so the SDK can relay it.

### Mesh to local endpoints

1. The SDK delivers a `MessageReceived` event with the sender's address,
   taken from the MLS session.
2. The sender must be allowed to exchange MAVLink (`mesh.allow`,
   `mesh.peers[].address` with `mavlink = true`, or `allow_any_peer`).
   Otherwise the batch is dropped and counted (`refused`). Relay-only
   addresses (`relay_allow`, `mavlink = false`) never pass this check.
3. **Restore send order.** The SDK delivers each message on its own, and
   messages of different priorities, or a reliable message that had to be
   resent, can overtake each other, most of all across a relay. MAVLink 2
   signing would reject the older frame that arrives second. So, per peer:
   - reliable batches are delivered in index order; one that arrives early
     waits for the ones before it for up to `reorder_hold_ms` (2 s), then
     the missing ones are skipped. A skipped batch that turns up later is
     still delivered, once, out of order (counted as `late`). A signing
     receiver may reject it if newer frames from the same sender were
     delivered meanwhile; a late command is still better than a lost one.
   - a latest batch is delivered only if every reliable batch sent before
     it has been delivered and nothing newer has been. Otherwise it is
     dropped as stale; the next value replaces it anyway.
   - a batch that was already delivered (a resend that crossed its
     acknowledgement, or a copy over a second path) is dropped; signing
     receivers reject a repeated frame.
   - the first batch seen from a peer sets the starting point, and the
     reliable batches sent before it (up to 1024) are treated as possibly
     still on their way: each is delivered once if it arrives. That is what
     happens when this bridge restarts while the SDK on the other side holds
     commands for it: telemetry usually arrives first, and the stored
     commands, acknowledgements and STATUSTEXT follow and are delivered.
   - a change of session id means the sender restarted (next section).
4. Each frame is parsed again (it must be exactly one well-formed frame).
5. **Dedup.** A frame seen in the last `dedup_window_ms` (sent or received)
   is dropped. This catches the same frame arriving twice, for example over
   two paths.
6. **Learn** the frame's system as living behind this peer.
7. **Route** to local endpoints by target, as above. A frame from the mesh
   is never sent to the mesh again. Relaying across more than one hop is the
   SDK's job, which keeps routing loops out of the bridge entirely.

### Restarts

Each run of a bridge has a session id: the time in milliseconds shifted up
16 bits, with 16 random bits below, but always at least one more than the id
of the previous run, which is kept in `data_dir/session-<name>`. So the id
goes up across restarts even when the clock went back, which happens on a
Raspberry Pi with no real-time clock and no network time: after a battery
swap `fake-hwclock` can restore a time at or before the previous boot.

On the receiving side, per peer:

- A higher session id than the current one: the sender restarted. Reliable
  batches still held from the old run are delivered now, in order, and
  ordering starts again from the new run's batch.
- A session id the receiver has moved away from (it remembers the last 4):
  reliable batches from it are delivered once (`late`), for example
  commands the restarted sender's SDK still had stored; latest batches are
  dropped (`stale`).
- A lower session id it has not seen: the same as an old one, at first. If
  the session file was lost and the clock went back, the restarted sender
  really does have a lower id. So when one such session keeps sending
  telemetry (3 batches or more) for `max(5 s, 2 * reorder_hold_ms)` and
  nothing from the current session was delivered meanwhile, the receiver
  takes it as the sender's new run and starts from it. Commands from it are
  delivered during the wait; telemetry resumes after it. Commands delivered
  during the wait are remembered, so a copy the SDK hands over again after
  the switch is not delivered a second time. A single straggler
  from an old run never takes over, and a run that was taken over cannot
  take back control with its own late batches.

The `restarts` counter in `peer stats` counts both cases. CI tests a
restart with the clock set back two minutes with and without the session
file, a normal restart, and a receiver restart while the vehicle keeps
sending (`tests/e2e/restart.sh`). A randomised unit test
(`tests/reorder_sim.rs`) runs 600 simulated links that delay, reorder,
duplicate and drop batches, with restarts whose id goes up or down, and
checks that no reliable batch is delivered twice, that every one that
arrives is delivered, and that telemetry is back within that time.

### Clocks

The SDK writes a message's expiry on the frame as a time from the sender's
clock, and the receiving SDK drops a frame that arrives after that time by
its own clock, with no allowance for skew. If the receiver's clock is ahead
of the sender's by more than the expiry, every reliable message from that
sender is dropped on arrival, commands and acknowledgements included. A
companion computer without a real-time clock or network time is exactly
that case after a power cycle.

A receiver whose clock is behind does no harm: it keeps the message a bit
longer, and the sender stops resending at the expiry by its own clock. So
each bridge estimates how far ahead each peer's clock is and adds that to
the expiry it stamps:

- Every batch carries the sender's wall clock. For each batch from a peer's
  current run, `sent - now` is the peer's lead minus the time the batch
  took, so the largest value over the last 60 s is the estimate (a delayed
  or stored batch only gives a smaller one). A peer restart starts the
  estimate over.
- When sending to that peer, a positive lead (capped at 24 h) is added to
  `command_ttl_ms` and `telemetry_ttl_ms` before stamping. The receiver then
  drops the message once it is older than the expiry by its own clock, as
  intended. The cost is that the sender's SDK may keep resending it for the
  extra time, toward a peer that will drop it.
- Until the first batch from a peer arrives there is no estimate, so the
  first few reliable messages after a start can still be dropped if the
  peer's clock is ahead.
- When the clocks differ by 2 s or more, both bridges log a warning with
  the measured offset (`ahead_ms`), and `peer stats` shows `clock_ahead_ms`.

CI runs the vehicle bridge with its clock two minutes behind and checks
that commands, acknowledgements and STATUSTEXT flow both ways and that both
bridges warn (`tests/e2e/restart.sh`). MAVLink 2 signing timestamps come
from the autopilot and ground station, not from the bridge, and are not
affected.

## Relays

A bridge in the middle (`examples/relay.toml`) lets two bridges that share
no network reach each other. The end bridges each hold a stream to the
relay and name the far end by address only. When an end sends to the far
end, the SDK finds no direct stream and passes the MLS-sealed message to
the relay's SDK, which forwards it. The message is sealed in the MLS session
between the two ends, so the relay passes on ciphertext (a property of the
SDK's design; this repository's tests check that the relay bridge receives
no MAVLink, not the SDK's cryptography). The relay bridge itself takes no
part in MAVLink, provided it is configured that way:

- On the relay, the end addresses are in `relay_allow`, which admits their
  streams and nothing else. It needs no endpoint.
- On each end, the relay's `[[mesh.peers]]` entry has `mavlink = false`.
  Without it the end treats the relay as a MAVLink peer: broadcast and
  untargeted frames are queued for it too, so the first hop carries
  everything twice and the per-peer budget no longer bounds what that hop
  carries, and the relay could send MAVLink, commands included, to the
  vehicle.

CI checks both: the relay's `mesh_in` stays 0 and neither end logs peer
stats for the relay.

## Traffic classes

| Class | What | Delivery | Rate |
|---|---|---|---|
| reliable | commands, acks, mission, parameter, fence, rally, status text | SDK acknowledged, with expiry; put back in send order by the receiver | not limited; spends the budget first |
| latest | all other telemetry | once over the direct stream (or short-lived reliable without one) | per message, 2 Hz default, HEARTBEAT 1 Hz |
| drop | manual control, log and image transfer, RTCM | never sent over the mesh | |

The full default lists are in [CONFIGURATION.md](CONFIGURATION.md). Why
these defaults:

- Commands and protocols that are request/response (mission, parameters,
  FTP) break if a single frame is lost or replaced, so they are reliable.
  The mission protocol also depends on order, which the receiving bridge
  restores (step 3 above).
- Telemetry is a stream of states. Only the newest state matters, so
  coalescing it is both correct and the only way to fit a 50 Hz attitude
  stream into a link of a few kilobytes per second.
- Manual control at 50 Hz over a path with seconds of possible delay is
  unsafe. The bridge drops it so nobody flies a vehicle on stale sticks by
  accident.

### Drop policy, in one place

A frame is dropped, and counted, when:

- its class is `drop` (counter `policy_dropped`);
- it is latest-class and a newer value for the same key arrives before it
  is sent (`coalesced`), or it waits longer than `telemetry_max_age_ms`
  (`expired`), or its rate is 0. Telemetry also waits (`backlogged`)
  while more than about one second of the budget (at least 4 KB) is on its
  way to the peer and not yet acknowledged, or, on Linux, while data in
  flight waits more than 300 ms in queues along the path (the stream's
  smoothed round trip above its minimum, from `TCP_INFO`). So on a link
  slower than the budget the queue builds in the bridge, where newer values
  still replace older ones, instead of in a radio's queue in front of the
  next command. The newest values still go about once a second (at most
  320 bytes);
- the peer's reliable queue holds `reliable_queue_frames` already: the
  oldest reliable frame is dropped (`reliable_overflow`);
- a reliable frame reaches `command_ttl_ms` while waiting in the bridge
  (`reliable_expired`) or expires in the SDK (`MessageFailed`);
- it is a duplicate or an echo (`duplicates`, `echoes`);
- it is latest-class and arrived out of order or from a sender's previous
  run (`stale`);
- an endpoint's write queue (512 frames) is full (`endpoint_overflow`);
- it fails its CRC, uses an unknown incompatibility flag, or is an unknown
  message id with `forward_unknown = false`.

Counters are logged every `stats_interval_s` and at shutdown.

## Identity and streams

- On first start the engine creates an Ed25519 identity and MLS state in
  `data_dir`, sealed with the store key (`FileStorePair` from the SDK). The
  address is derived from the key and never changes.
- A peer stream starts with each side's identity assertion. Until it
  verifies, nothing on the stream is read as a message, and after 10 s
  without one the stream is closed.
- The proved address must be allowed (as a MAVLink peer or relay-only) and
  must not be the bridge's own, before the engine hears of it.
- One stream per address. When a second stream proves an address already
  held, the one opened by the lower address wins (compared as bytes), and of
  two opened by the same side, the newer. The loser is closed without
  telling the engine the peer was lost. Both sides compute the same rule, so
  a pair that dials each other settles on one stream.
- A dialer whose peer address is known waits while another stream holds it,
  instead of dialling into a refusal.
- TCP keepalive (10 s idle, 5 s interval, 3 probes) ends a dead stream; the
  engine is then told the peer is lost and reliable messages wait in the
  SDK until a stream is back or they expire.
- MLS sessions form automatically when a stream comes up: the engine pushes
  its key package and the two sides agree a 1:1 session.

## Failure handling

| Failure | What happens |
|---|---|
| Peer stream drops | Engine marks the peer lost. Reliable batches stay queued in the SDK and go when a stream is back, unless they expire. Telemetry toward that peer is sent through short-lived reliable delivery or dropped (per `telemetry_without_direct_link`). The dialer tries again after 1 s, then backs off up to 30 s while dials fail. |
| Serial device missing or unplugged | The endpoint retries every 2 s; nothing else stops. |
| TCP client endpoint down (SITL restarting) | Retries every 2 s. |
| Ground station silent | UDP server stops sending to a client after 60 s without traffic from it. |
| Many local clients | A UDP server sends to at most 32 addresses (the least recently heard is dropped when a new one sends); a TCP server holds at most 16 clients and refuses more. |
| Slow link | The byte budget holds telemetry back; commands still go. If the budget is set above what the link carries, frames queue in the SDK and TCP and latency grows; lower the budget. |
| Malformed or foreign batch | Dropped and counted (`malformed`). |
| Bridge restart (either side) | Identity and SDK delivery state persist in `data_dir`, so the address and MLS session survive. The other bridge sees the new session id and starts ordering again (see "Restarts"); telemetry is back within a few seconds in CI. Commands the SDK stored for a restarting receiver are delivered after it comes back, if they have not expired. Routes are relearned from traffic within a second or two. |
| Clock set back on restart | The session file keeps restarts recognised. If that file is lost too, telemetry from the restarted bridge is accepted after `max(5 s, 2 * reorder_hold_ms)`; commands go through meanwhile. The clock difference itself is allowed for in message expiry (see "Clocks"). |
| A reliable batch is lost for good (the SDK dropped it) | Telemetry sent after it is held back for `reorder_hold_ms` at most, then the gap is skipped, even if no later reliable batch arrives. |
| Wrong store key | The bridge refuses to start and says so. Nothing is deleted. |

## Threads

- One SDK engine thread. It owns `OfflineProtocol` and wakes on every
  command or every 10 ms to run the SDK's timers.
- A two-thread tokio runtime for endpoints, streams and the bridge loop.
- The bridge loop owns all routing and queue state, so none of it needs
  locks. The stream table is the only shared structure, behind a mutex.
