# Changelog

All notable changes to op-mavlink are recorded here. Versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.6] - 2026-12-31

Documentation. Nothing on the wire or in the bridge's behaviour changed;
0.1.6 and 0.1.5 bridges work together.

### Changed

- README and docs describe what the bridge does and how CI exercises it,
  without internal notes. The Debian package no longer ships internal
  documents.

## [0.1.5] - 2026-12-29

Fixes for relay-only peers, command expiry and engine failure. Nothing on
the wire changed; 0.1.5 and 0.1.4 bridges work together.

### Fixed

- Respect explicit relay-only addresses even with `allow_any_peer` enabled.
  Before, such a peer could also be treated as a full MAVLink peer.
- Count the time reliable frames spend in the outbound scheduler toward
  `command_ttl_ms`. Drop expired frames before sending them to the SDK, so
  a command that waited too long locally is not delivered late.
- Exit with an error if the mesh engine stops unexpectedly so that the
  service manager can restart the bridge.
- Expire component routes independently. Other traffic from the same
  system could keep a component's previous endpoint in use after it moved.
- Disable shell tracing when verifying ARM packages so installer-generated
  store keys stay out of CI logs.
- Correct the message names in the comments for logging message IDs 266
  (LOGGING_DATA) and 267 (LOGGING_DATA_ACKED). The default drop list is
  unchanged.

### Changed

- Published to crates.io as `offline-protocol-mavlink`
  (`cargo install offline-protocol-mavlink --locked`), from this release's
  tag by the `publish-crates` workflow. 0.1.4 is also on crates.io.
- README: with signed MAVLink on a lossy relay path, size
  `reorder_hold_ms` for the expected delay, since an endpoint can reject a
  late acknowledgment once newer telemetry has arrived. The constrained
  relay CI scenario uses a 5 s ordering window to match the acknowledgment
  deadline across two lossy hops.
- Identify first-party source files with the AGPL-3.0-only SPDX header.
- Clarify the scope of support and trade restrictions in the README and
  issue templates.

## [0.1.4] - 2026-12-28

Documentation and test only; the bridge is the same as 0.1.3.

### Changed

- README: 0.1.3 said the 20 % loss, 300 ms chaos scenario acknowledged at
  least 95 % of commands. It does not always: in 12 runs, 87 to 100 %, and
  in one a stream stalled until it was dropped, so 12 of 94 commands and
  26 STATUSTEXT expired. The scenario now promises no harm during the
  impairment and full delivery after it, like the 50 % loss one, and
  README Limits says how lossy links behave.

## [0.1.3] - 2026-12-28

One fix for lossy links. Nothing on the wire changed; 0.1.3 and 0.1.2
bridges speak the same batches and handshake.

### Fixed

- On a lossy link a peer stream could stop carrying one direction for up
  to 15 s, until it was dropped with the commands still in it. A peer
  stream is thin (few segments in flight), so TCP recovers a lost segment
  with its retransmission timer, which doubles on each loss in a row.
  Peer streams now use Linux's linear timeouts for thin streams
  (`TCP_THIN_LINEAR_TIMEOUTS`). On a link with 20 % loss and 300 ms delay,
  8 CI runs each: 64 of 840 commands lost before, 4 after; longest
  HEARTBEAT gap 29.1 s before, 10.2 s after. Commands over such a link are
  still slow (a quarter took over 5 s to be acknowledged).

### Added

- Chaos scenario `lossy300`: 20 % loss with 300 ms delay and 50 ms jitter
  for 3 minutes, the link of the ArduPilot SITL job.
- The ArduPilot SITL check uploads the mission again when the vehicle
  cancels the transfer, after letting the cancelled one drain.

## [0.1.2] - 2026-12-27

Fixes found by new hostile-input tests and a new chaos suite (impaired
links, outages, restarts, clock skew and jumps, floods, fuzzing, four
bridges, a soak, ArduPilot SITL over lossy and slow links). The batch
format is unchanged, and a 0.1.1 bridge sends its stream handshake first in
both directions, which 0.1.2 accepts; no mixed pair has run in CI, so
upgrade every bridge of a deployment together.

### Fixed

- On a serial link with noise between frames, a start byte in the noise
  followed by an unknown message id swallowed up to 280 bytes, real frames
  included (6.9 % of valid frames lost in the test). The scanner now
  resumes at a frame that verifies inside such a candidate.
- Line noise or a random datagram could take a vehicle's commands away
  from it: routes were learned from frames with no CRC check, and noise
  claiming the vehicle's system id kept its commands local. Routes are now
  learned only from CRC-checked frames.
- Anyone who could reach a bridge's peer-stream port could break a working
  link by replaying a copied identity assertion (a 16 s HEARTBEAT gap and a
  third of commands lost in the test). A live stream is no longer replaced,
  and a listener sends its assertion only after the dialer's has verified.
  A captured assertion can still be presented while the link is idle or
  down.
- Reliable frames sent to a new peer before its clock was known, or just
  after this bridge's own clock jumped, went out with no allowance for the
  peer's clock, and a peer ahead by more than the command TTL dropped them.
  Sends to a new peer now wait up to 3 s for its clock (both sides send a
  clock beacon meanwhile), and a jump of the local clock moves every peer
  estimate at once.
- After an outage on a lossy link, a peer stream could stay open and carry
  nothing for a minute or more. On Linux a stream whose data stays
  unacknowledged for 15 s is dropped and redialled (`TCP_USER_TIMEOUT`),
  and the dial backoff is capped at 5 s instead of 30 s.
- On a link slower than the telemetry offered, commands, acknowledgements
  and mission items waited behind seconds of old telemetry queued in the
  kernel and on the link, until they expired (ArduPilot SITL at 20 % loss:
  mission readback failed; at 16 kbit/s ArduPilot cancelled a mission
  upload). Each stream's backlog is now counted: the bridge's own queue
  and, on Linux, bytes sent but not yet acknowledged (`TCP_INFO`). While it
  is above about one second of the byte budget (at least 4 KB), or data in
  flight waits more than 300 ms in queues along the path, only reliable
  frames leave, and the newest telemetry (up to 320 bytes) still goes about
  once a second. Telemetry thins out instead of arriving late
  (`backlogged` in `peer stats`). On macOS only the bridge's own queue is
  counted.
- A clock step between the bridge's flush and its SDK call could give a
  reliable message an expiry far in the past at the peer, which dropped it
  (clock jump test: one STATUSTEXT of 69 and one COMMAND_ACK of 34). The
  expiry is now fixed from the same clock reading as the allowance for the
  peer's clock.
- The latest-value telemetry table had no bound; a sender cycling message
  or component ids grew it without limit. It is now bounded.
- The duplicate filter's cost grew with its window (200,000 frames at
  50,000/s took 51 s of CPU); it is now constant time per frame.
- Hostile ordering counters could overflow or make the receiver walk
  billions of indices; they are refused.
- Configuration values that parse but break the bridge
  (`reliable_queue_frames = 0`, `dedup_window_ms = 0`, expiries past the
  clock's range, NaN or negative rates, `baud = 0`, two endpoints on one
  address, and others) are refused by `check` and at start.

### Added

- Workflow `chaos` on every push and pull request; `soak.yml` (25 minutes,
  on demand and weekly); `release-check.yml` checks a published release's
  artifacts and checksums; the release workflow runs the README quickstart
  from the x86_64 tarball.
- `tests/hostile_input.rs`: generated and mutated input for every parser
  that reads bytes the bridge did not produce.
- A warning when SDK calls hold the engine thread (`the SDK held the
  engine thread`, summed every 10 s). The SDK writes its state to
  `data_dir` durably on the thread that moves every message; on a CI
  runner's disk single calls took up to about 1 s and HEARTBEAT paused for
  3 to 6 s, with `data_dir` on tmpfs there were none. README (Limits,
  Storage speed), docs/INTEGRATION.md (Storage for `data_dir`) and
  docs/TROUBLESHOOTING.md say where to put it.
- README, Limits: a UDP endpoint flooded by other local senders loses
  datagrams in the kernel, the vehicle's included.

### Changed

- `lib.rs` uses `deny(unsafe_code)` instead of `forbid`: one audited
  `getsockopt` call reads `TCP_INFO` (Linux), which no safe crate offers.
  Where the call is not available (QEMU user mode) the bridge counts only
  its own queue, as on macOS.

## [0.1.1] - 2026-12-26

Fixes found in review of 0.1.0 and in new restart tests. Upgrade every
bridge of a deployment together: 0.1.1 reads 0.1.0's batches, but 0.1.0
ignores 0.1.1's (the batch layout gained the sender's clock).

### Fixed

- A bridge that restarted with its clock at or before the previous run's
  start (a Raspberry Pi with no real-time clock after a battery swap) had
  its telemetry dropped by the other bridge until that one restarted. Each
  run now gets a session id that always goes up, kept in
  `data_dir/session-<name>`, with random low bits; if the file is lost, the
  receiver accepts the new run after `max(5 s, 2 * reorder_hold_ms)`.
- A bridge that restarted while the other side's SDK held commands,
  acknowledgements or STATUSTEXT for it dropped them as repeats when
  telemetry arrived first. Reliable batches sent before the first batch a
  receiver sees are now delivered once when they arrive. Reliable batches
  held for an earlier one are delivered, not discarded, when the sender
  restarts.
- If the receiving bridge's clock was ahead of the sender's by more than
  the expiry, the SDK dropped every reliable message on arrival (it judges
  expiry by the receiver's clock). Bridges now carry their clock on every
  batch, estimate each peer's clock offset, add a peer's lead to the expiry
  they stamp, and warn when clocks differ by 2 s or more (`clock_ahead_ms`
  in `peer stats`).
- After a restart with a lower session id was recognised, a command from
  the new run that had already been delivered during the wait could be
  delivered again if the SDK handed it over twice. Found by a new
  randomised test of the ordering code.
- A reliable batch the SDK dropped, with no later one after it, held back
  all telemetry for good. Such a gap is now given up on after
  `reorder_hold_ms`.
- In the relay setup, the relay was a full MAVLink peer of both ends: all
  traffic crossed the first hop twice, and the relay could send commands to
  the vehicle. New relay-only peers: `[[mesh.peers]] mavlink = false` and
  `[mesh] relay_allow`. A pure relay needs no endpoint.
  `examples/relay.toml` and Recipe 6b use them.
- After a peer restarted, the dialling bridge could wait up to 30 s to
  reconnect, because failed dials during earlier restarts had built up the
  backoff. A stream that worked now resets it: the next dial is 1 s after
  it goes down.
- UDP server endpoints now send to at most 32 clients and TCP server
  endpoints hold at most 16.
- Logs no longer contain colour codes when written to a file or journald.
- Packages no longer ship the internal release checklist. Tarballs now
  include `tests/e2e/fake_pair.py` and `tests/e2e/sitl_check.py`, which the
  quickstart uses.

### Docs

- README: wording of what "reliable" guarantees and of telemetry without a
  direct link, quickstart fixed (whole files to replace, Python tools,
  fake vehicle on TCP 5760, SITL link), latency figures from several CI
  runs, Debian package names, relay security note.
- INTEGRATION: Recipe 5 takes SITL and its parameters from the same
  commit and uses `--serial0 tcp:0`; the fake vehicle is documented; new
  Recipe 6b (relay) and "Keeping clocks in sync".
- ARCHITECTURE: restarts, clocks, relays. TROUBLESHOOTING: clock, relay,
  restart and first-run warnings.

### Tests

- New CI job `e2e bridge restarts`: the vehicle bridge restarts with its
  clock two minutes back, with and without its session file, and with the
  real clock; the ground bridge is stopped for 8 s. Telemetry, commands,
  acknowledgements and numbered STATUSTEXT are checked after each.
- Randomised unit test of the ordering code (`tests/reorder_sim.rs`): 600
  simulated links with delay, reordering, duplicates, loss and sender
  restarts.
- Unit test that a TCP server endpoint refuses clients beyond 16 and
  accepts a new one when a client leaves.
- The relay job asserts the relay receives no MAVLink.
- The README quickstart runs in CI as written (Linux and macOS).
- ATTITUDE rate measured after a settle period, limit 3 Hz (was 4 Hz).
- The SITL mission check states what it compares (items 1 to 4; item 0 is
  home).
- The arm64 and armhf packages are installed in emulated Debian containers.

## [0.1.0] - 2026-12-26

First release.

- Bridge binary `op-mavlink` with `run`, `identity`, `keygen` and `check`
  commands.
- MAVLink endpoints: serial, UDP server, UDP client, TCP server (one
  endpoint per client), TCP client. Reconnects on its own.
- MAVLink 1 and MAVLink 2 forwarded as the exact bytes received; signed
  frames pass through unchanged, in their original order per sender.
- Routing by target system and component, learned from traffic, with
  route expiry; frames from the mesh are never sent back to the mesh.
- Duplicate and echo suppression within a configurable window.
- Send order restored on the receiving side (per-peer batch counters, a
  hold of `reorder_hold_ms` for missing reliable batches, stale and
  repeated batches dropped), and signed telemetry never sent after a newer
  frame from the same sender, so MAVLink 2 signing holds across relays.
- Traffic classes: reliable (commands, acknowledgements, mission, parameter,
  fence, rally, status text) through the SDK's acknowledged delivery with
  expiry; latest value only for telemetry, rate limited per message and
  instance, sent once over the direct stream; drop for manual control and
  bulk transfer. Classes and rates are configurable per message.
- Per-peer byte budget that holds telemetry back while commands still go.
- Offline Protocol SDK 0.36.0 engine: persistent identity sealed with an
  operator-supplied store key, MLS end-to-end encryption, store-and-forward
  for reliable traffic.
- Peer streams over TCP using the SDK's peer-stream framing and identity
  preamble, with an allow list of peer addresses, one stream per address,
  stream caps and TCP keepalive.
- systemd unit, Debian packages and tarballs for Linux x86_64, arm64 and
  armv7.
- CI: unit tests on Linux and macOS, unit tests under QEMU for arm64 and
  armv7, end-to-end tests across two network namespaces with a pymavlink
  vehicle and with ArduPilot Copter SITL, and across three namespaces with a
  relay bridge in the middle, each on a clean and a constrained (64 kbit/s,
  50 ms, 1% loss) link.
