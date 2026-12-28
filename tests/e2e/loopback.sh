#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Two bridges on one machine over loopback, a fake vehicle and ground station
# in one process. Runs on Linux and macOS (no namespaces, no sudo).
#   loopback.sh <op-mavlink> <python>
set -euo pipefail
BIN="$1"; PY="$2"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(mktemp -d)"
export OFFLINE_PROTOCOL_STORE_KEY="$("$BIN" keygen)"
cfg() { # name extra-mesh endpoint-port
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
[mesh]
$2
[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:$3"
CFG
}
cfg a "" 14551; cfg b "" 14561
A="$("$BIN" identity -c "$WORK/a.toml")"; B="$("$BIN" identity -c "$WORK/b.toml")"
cfg a "listen = \"127.0.0.1:14600\"
allow = [\"$B\"]" 14551
cfg b "[[mesh.peers]]
host = \"127.0.0.1:14600\"
address = \"$A\"" 14561
"$BIN" run -c "$WORK/a.toml" > "$WORK/a.log" 2>&1 & PA=$!
"$BIN" run -c "$WORK/b.toml" > "$WORK/b.log" 2>&1 & PB=$!
trap 'kill $PA $PB 2>/dev/null || true' EXIT
sleep 2
rc=0
"$PY" "$HERE/fake_pair.py" --vehicle udpout:127.0.0.1:14551 --gcs udpout:127.0.0.1:14561 --signing --timeout 90 || rc=$?
if [ $rc -ne 0 ]; then tail -n 50 "$WORK/a.log" "$WORK/b.log"; fi
exit $rc
