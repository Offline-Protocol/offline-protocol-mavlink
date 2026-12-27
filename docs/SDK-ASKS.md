# Requests for the SDK team

Things op-mavlink needs that the Offline Protocol SDK (0.36.0) does not offer
today, how the bridge works around each one on top of the public API, and
what would let it drop the workaround. None of these are implemented in the
SDK by this repository.

## 1. A peer-stream manager for Rust hosts

**Need.** Two Linux processes exchanging messages over a LAN or IP radio.

**Today.** The Rust engine has no sockets; the host owns them. The Python
binding ships `PeerStreamManager` (listener, dialer, preamble, the
one-stream-per-address rule, caps), and the FFI crate has the
`wifi_direct_*` methods, but neither is usable from a Rust program: the FFI
crate builds no Rust library, as the SDK's own listener example notes. So
this bridge reimplements the peer-stream slot glue (the same calls the
SDK's `examples/listener/engine.rs` makes) and a TCP manager in
`src/mesh/streams.rs`, using the SDK's `PeerStreamReader`, `frame` and
`verify_identity_assertion`.

**Ask.** A supported Rust API for the peer-stream slot (announce, body,
loss, next outbound) on `OfflineProtocol`, and ideally a reusable TCP
peer-stream manager with DNS-SD, so every Rust host does not copy it.

## 2. Bluetooth LE for headless Linux hosts in Rust

**Need.** Companion computers often have Bluetooth and no shared IP network
with the ground.

**Today.** Bluetooth LE is implemented in the mobile bindings and in the
Python service (through bless and bleak), not in the Rust engine. This
bridge therefore carries peer streams over IP only.

**Ask.** A Rust BLE central and peripheral for Linux (BlueZ), or a
documented way for a Rust host to attach to the Python service's BLE
transport.

## 3. Binary message content

**Need.** MAVLink frames are bytes.

**Today.** `send_message` and `MessageReceived` carry `String` content, so
the bridge base64-encodes every batch, which adds a third to every byte on
the air. `send_media` takes bytes but is a chunked file transfer, which
does not fit small, frequent messages.

**Ask.** A `send_bytes` (or a binary `content_type`) for direct and group
messages, with the same ephemeral, priority and expiry options, and a
binary field on the received event.

## 4. Ephemeral delivery over more than one hop

**Need.** Telemetry from a vehicle two hops away.

**Today.** `ephemeral: true` requires a live direct link and fails with
`PeerNotReachable` otherwise (by design, ADR 0032). Without a direct link
the bridge falls back to acknowledged delivery with a short
`expires_at_ms`, which costs acknowledgements and retries for data that is
about to be replaced.

**Ask.** A best-effort mode that may be relayed but is never acknowledged,
retried or stored, with a hop limit and an expiry.

## 5. Latest-value replacement inside the SDK

**Need.** A newer telemetry value should replace an older one that has not
left yet, including inside the SDK's own queues.

**Today.** The bridge coalesces in its own queue before handing anything to
the SDK. Once handed over, a message cannot be replaced, only cancelled
(`cancel_outgoing_message`), and only by id.

**Ask.** A replace key on a send (for example `replace_key: "1/1/30"`): a
queued or retrying message with the same key toward the same recipient is
superseded by the new one.

## 6. Priority across the transport queue

**Need.** Commands ahead of telemetry when the link is the bottleneck.

**Today.** The bridge applies priority before the SDK (reliable first,
telemetry within a byte budget). It is not clear from the public API
whether `MessagePriority` reorders frames already queued in a transport's
send queue; the peer-stream queue appears to be first in, first out per
peer.

**Ask.** Document how `MessagePriority` affects transport queues, and
consider strict priority classes per recipient.

## 7. Link capacity and queue depth

**Need.** A bridge should send no faster than the path can carry.

**Today.** The bridge uses a fixed byte budget per peer, set by the
operator, and an estimated 160 bytes of SDK overhead per message.
`TransportMetrics` exist internally, but there is no per-peer view of queue
depth, round-trip time or estimated capacity on the public API.

**Ask.** Per-peer queue depth and an estimate of throughput and round-trip
time, so the budget can adapt.

## 8. An event for "session with this peer is ready", including after restart

**Need.** Knowing when ephemeral sends will succeed.

**Today.** `SecureSessionEstablished` fires when a session is formed. After
a restart with a persisted session, no event says the existing session is
usable again, so the bridge cannot tell "not ready yet" from "ready".
Ephemeral sends before then fail with `SessionNotReady`, which the bridge
counts and ignores.

**Ask.** A `SessionReady { peer }` event (or a query) that also covers
restored sessions.

## 9. Message overhead figures

**Need.** Budgeting.

**Ask.** Document the typical bytes the envelope, MLS sealing and peer-stream
framing add to a message of a given size, and the size of an
acknowledgement.

## 10. Ordered delivery per peer, as an option

**Need.** MAVLink 2 signing rejects any frame whose timestamp is not newer
than the last one accepted from the same sender, so frames from one vehicle
must reach the ground station in the order they were sent, and exactly
once.

**Today.** Each message is delivered on its own. Messages of different
priorities overtake each other, a resend can arrive after newer messages,
and across a relay the same message can arrive twice. In CI, a three-bridge
chain without the bridge's own ordering layer had one or two signed
HEARTBEAT frames rejected per run. The bridge now stamps its own counters on
every batch and reorders and deduplicates on the receiving side
(`src/reorder.rs`), holding early batches for up to 2 s.

**Ask.** An opt-in ordered, exactly-once delivery mode per peer (or per
conversation), with a bounded hold time, so hosts do not each build their
own sequencing.

## 11. An expiry that does not depend on the two clocks agreeing

**Need.** Commands must not be acted on late, and must still arrive when the
vehicle's companion computer has the wrong time. A Raspberry Pi has no
real-time clock; offline it gets no network time, and after a power cycle
its clock can be minutes or days behind.

**Today.** `SendMessageOptions::expires_at_ms` is a wall-clock time from the
sender's clock, and the recipient drops a frame that arrives after it by its
own clock, with no allowance for skew. The sender also stops resending at
that time by its own clock. In CI, a vehicle bridge with its clock two
minutes behind had every acknowledgement and STATUSTEXT dropped on arrival
at the ground bridge. The bridge now carries its wall clock on every batch,
estimates how far ahead each peer's clock is, and adds that to the expiry it
stamps (`src/clock.rs`). That works, but the sender then keeps resending for
the extra time, and before the first batch from a peer has arrived there is
no estimate.

**Ask.** A relative lifetime (for example `ttl_ms`, counted from when each
holder received the message, as IP's TTL or the custody hold are), or an
SDK-level clock offset estimate per neighbour used when checking
`expires_at_ms`.

## 12. Knowing a restarted peer from a delayed one

**Need.** Telling a peer's new run from its old messages still in flight.

**Today.** Nothing in `MessageReceived` says which run of the sender a
message comes from. The bridge stamps its own session id, persisted in
`data_dir` so it goes up even when the clock goes back, and recovers if
that file is lost (`src/reorder.rs`).

**Ask.** A sender run id (or a persisted, monotonic per-sender counter) on
received messages.

## 13. The first reliable message after connecting is sometimes a second late

**Need.** Predictable command latency.

**Today.** In CI, on a clean virtual link, a command normally crosses two
bridges and is acknowledged in 50 to 100 ms. In about one run in five, the
first reliable message in each direction after the bridges connect takes
about 1.1 s to arrive, well after both sides logged
`SecureSessionEstablished`, and the messages after it are fast again. The
bridge's debug log (`reliable batch out` / `reliable batch in`) shows the
time is spent between `send_message_with` on one side and
`MessageReceived` on the other. It looks like a first attempt that is lost
and resent after the SDK's retry delay, but nothing in the public API says
why.

**Ask.** A way to see why a message was resent (an event or a debug log
line with the reason), and if the first message after a session is
established is expected to be lost, a fix or a documented warm-up step.

## 14. Durable store writes off the thread that moves messages

**Need.** Commands and telemetry that keep moving while the disk is slow.

**Today.** The file stores (`FileStorePair`) flush every write (file and
directory) before returning, which is the right durability rule, and the
engine calls them inside `send_message_with`, `on_data_received_from`,
`receive_message` and `process`. The bridge has to make those calls on one
thread, so a slow flush stops all traffic in both directions. In CI, with
the bridges' `data_dir` on the runner's disk, single calls took up to
961 ms and up to 4.1 s per 10 s in total, and a 1 Hz HEARTBEAT on a clean
link had gaps of 3 to 6 s. The same runs with `data_dir` on tmpfs had no
slow calls and no gap over 1.05 s. A Raspberry Pi's SD card is slower than
a CI disk. Item 13 may be the same thing.

**Ask.** Durable writes that do not hold the message path: group commit
(several records per flush), or a writer thread with the same guarantee
(acknowledge a send only once its record is durable, but keep moving
other traffic meanwhile). Failing that, a documented storage requirement
and an event that reports slow store writes.

