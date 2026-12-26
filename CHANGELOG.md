# Changelog

All notable changes to op-mavlink are recorded here. Versions follow
[Semantic Versioning](https://semver.org/).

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
  restart and first-run warnings. SDK-ASKS: relative expiry, sender run id.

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
