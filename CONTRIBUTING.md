# Contributing

Thank you for helping. This repository is a bridge between MAVLink and the
Offline Protocol SDK; changes to the SDK itself belong in the SDK
repository, and requests for it go in [docs/SDK-ASKS.md](docs/SDK-ASKS.md).

## Before you open a pull request

```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

and, if you changed anything on the forwarding path, the loopback test
(needs Python 3 and pymavlink):

```bash
python3 -m venv .venv && .venv/bin/pip install pymavlink
cargo build && tests/e2e/loopback.sh target/debug/op-mavlink .venv/bin/python
```

On Linux with sudo you can run the same end-to-end tests CI runs, in
network namespaces:

```bash
PYTHON=.venv/bin/python tests/e2e/run.sh fake target/debug/op-mavlink clean
PYTHON=.venv/bin/python tests/e2e/run.sh sitl target/debug/op-mavlink ./arducopter ./copter.parm constrained
```

## Rules for changes

- Frames are forwarded as received. Do not decode and re-encode on the
  forwarding path.
- Never strip, add or change a MAVLink 2 signature.
- Every capability the README claims must be exercised by a CI test, or be
  listed under "Not yet tested". If you add a feature, add its test and
  update "What is tested".
- New configuration options need a default, validation, a line in
  [docs/CONFIGURATION.md](docs/CONFIGURATION.md) and a parse test.
- Keep the binary free of outbound internet connections.

## Pull requests

- One topic per pull request, with a short description of the problem it
  solves and how you tested it.
- CI must be green on a branch that is up to date with `main` before merge.

## License of contributions

op-mavlink is offered under the AGPL-3.0 and under a commercial license from
Offline Protocol, Inc. To make that possible, contributors are asked to
agree that Offline Protocol may distribute their contribution under both.
You will be asked to confirm this on your first pull request.

## Reporting security problems

Please do not open a public issue. Write to the maintainers through
https://offlineprotocol.com and we will reply with a private channel.
