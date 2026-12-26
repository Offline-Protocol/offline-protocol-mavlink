# Changelog

All notable changes to op-mavlink are recorded here. Versions follow
[Semantic Versioning](https://semver.org/).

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
