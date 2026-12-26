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
   this endpoint.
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

Each batch becomes one SDK message, `opmav1:` plus base64 of a kind byte,
three ordering counters and length-prefixed frames (the layout is in
`src/wire.rs`). The counters are the sender's start time, a per-peer batch
counter and a per-peer reliable index; the receiver uses them to restore
send order (below).

- **Reliable batch**: `send_message_with` at critical priority when it
  holds a command-family frame, high priority otherwise, with
  `expires_at_ms = now + command_ttl_ms`. The SDK acknowledges and retries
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
2. The sender must be allowed (`mesh.allow`, `mesh.peers[].address`, or
   `allow_any_peer`). Otherwise the batch is dropped and counted.
3. **Restore send order.** The SDK delivers each message on its own, and
   messages of different priorities, or a reliable message that had to be
   resent, can overtake each other, most of all across a relay. MAVLink 2
   signing would reject the older frame that arrives second. So, per peer:
   - reliable batches are delivered in index order; one that arrives early
     waits for the ones before it for up to `reorder_hold_ms` (2 s), then
     the missing ones are skipped. A skipped batch that turns up later is
     still delivered.
   - a latest batch is delivered only if every reliable batch sent before
     it has been delivered and nothing newer has been. Otherwise it is
     dropped as stale; the next value replaces it anyway.
   - a batch that was already delivered (a resend that crossed its
     acknowledgement, or a copy over a second path) is dropped; signing
     receivers reject a repeated frame.
   - a new sender start time (the other bridge restarted) starts the
     counters over.
4. Each frame is parsed again (it must be exactly one well-formed frame).
5. **Dedup.** A frame seen in the last `dedup_window_ms` (sent or received)
   is dropped. This catches the same frame arriving twice, for example over
   two paths.
6. **Learn** the frame's system as living behind this peer.
7. **Route** to local endpoints by target, as above. A frame from the mesh
   is never sent to the mesh again. Relaying across more than one hop is the
   SDK's job, which keeps routing loops out of the bridge entirely.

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
  (`expired`), or its rate is 0;
- the peer's reliable queue holds `reliable_queue_frames` already: the
  oldest reliable frame is dropped (`reliable_overflow`);
- a reliable frame is not delivered before `command_ttl_ms` (the SDK drops
  it and reports `MessageFailed`);
- it is a duplicate or an echo (`duplicates`, `echoes`);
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
- The proved address must be allowed and must not be the bridge's own,
  before the engine hears of it.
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
| Peer stream drops | Engine marks the peer lost. Reliable batches stay queued in the SDK and go when a stream is back, unless they expire. Telemetry toward that peer is sent through short-lived reliable delivery or dropped (per `telemetry_without_direct_link`). The dialer reconnects with backoff. |
| Serial device missing or unplugged | The endpoint retries every 2 s; nothing else stops. |
| TCP client endpoint down (SITL restarting) | Retries every 2 s. |
| Ground station silent | UDP server stops sending to a client after 60 s without traffic from it. |
| Slow link | The byte budget holds telemetry back; commands still go. If the budget is set above what the link carries, frames queue in the SDK and TCP and latency grows; lower the budget. |
| Malformed or foreign batch | Dropped and counted (`malformed`). |
| Bridge restart | Identity and SDK delivery state persist in `data_dir`; sessions resume. Routes are relearned from traffic within a second or two. |
| Wrong store key | The bridge refuses to start and says so. Nothing is deleted. |

## Threads

- One SDK engine thread. It owns `OfflineProtocol` and wakes on every
  command or every 10 ms to run the SDK's timers.
- A two-thread tokio runtime for endpoints, streams and the bridge loop.
- The bridge loop owns all routing and queue state, so none of it needs
  locks. The stream table is the only shared structure, behind a mutex.
