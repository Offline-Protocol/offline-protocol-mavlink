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

and the README quickstart, which CI also runs:

```bash
tests/e2e/quickstart.sh target/debug/op-mavlink .venv/bin/python
```

If you change the quickstart in the README, change
`tests/e2e/quickstart.sh` to match; it is the test that the quickstart
works as written.

On Linux with sudo you can run the same end-to-end tests CI runs, in
network namespaces:

```bash
PYTHON=.venv/bin/python tests/e2e/run.sh fake target/debug/op-mavlink clean
PYTHON=.venv/bin/python tests/e2e/run.sh sitl target/debug/op-mavlink ./arducopter ./copter.parm constrained
PYTHON=.venv/bin/python tests/e2e/relay.sh target/debug/op-mavlink clean
PYTHON=.venv/bin/python tests/e2e/restart.sh target/debug/op-mavlink   # needs faketime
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

op-mavlink is offered under the AGPL-3.0-only and under a commercial license from
Offline Protocol, Inc., so a contribution has to be available under both.
The maintainers will tell you how to confirm that on your first pull
request.

## Reporting security problems

Please do not open a public issue. Write to the maintainers through
https://offlineprotocol.com and we will reply with a private channel.
