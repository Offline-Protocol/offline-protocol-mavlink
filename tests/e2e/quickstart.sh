#!/usr/bin/env bash
# The README quickstart, step by step, with the fake vehicle (step 7,
# option A). The configuration text below must stay identical to the
# README's. Runs on Linux and macOS (no namespaces, no sudo).
#   quickstart.sh <op-mavlink> <python>
set -euo pipefail
BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
case "$2" in /*) PY="$2" ;; */*) PY="$(pwd)/$2" ;; *) PY="$2" ;; esac
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="$(mktemp -d)"
cd "$WORK"
export PATH="$(dirname "$BIN"):$PATH"
pids=()
trap 'for p in "${pids[@]:-}"; do kill "$p" 2>/dev/null || true; done' EXIT

# Step 3
export OFFLINE_PROTOCOL_STORE_KEY="$(op-mavlink keygen)"

# Step 4
cat > air.toml <<'EOF'
[node]
name = "air"
data_dir = "./air-data"

[mesh]
listen = "127.0.0.1:14600"

[[endpoint]]
name = "autopilot"
type = "tcp-client"
remote = "127.0.0.1:5760"
EOF
cat > ground.toml <<'EOF'
[node]
name = "ground"
data_dir = "./ground-data"

[[mesh.peers]]
host = "127.0.0.1:14600"

[[endpoint]]
name = "gcs"
type = "udp-server"
listen = "127.0.0.1:14560"
EOF

# Step 5
AIR="$(op-mavlink identity -c air.toml)"
GROUND="$(op-mavlink identity -c ground.toml)"
cat > air.toml <<EOF
[node]
name = "air"
data_dir = "./air-data"

[mesh]
listen = "127.0.0.1:14600"
allow = ["$GROUND"]

[[endpoint]]
name = "autopilot"
type = "tcp-client"
remote = "127.0.0.1:5760"
EOF
cat > ground.toml <<EOF
[node]
name = "ground"
data_dir = "./ground-data"

[[mesh.peers]]
host = "127.0.0.1:14600"
address = "$AIR"

[[endpoint]]
name = "gcs"
type = "udp-server"
listen = "127.0.0.1:14560"
EOF
op-mavlink check -c air.toml >/dev/null
op-mavlink check -c ground.toml >/dev/null

# Step 6
op-mavlink run -c air.toml > air.log 2>&1 & pids+=($!)
op-mavlink run -c ground.toml > ground.log 2>&1 & pids+=($!)

# Step 7, option A
"$PY" "$HERE/fake_pair.py" --role vehicle --vehicle tcpin:127.0.0.1:5760 > vehicle.log 2>&1 & pids+=($!)
rc=0
"$PY" "$HERE/fake_pair.py" --role gcs --gcs udpout:127.0.0.1:14560 --timeout 90 || rc=$?

for f in air ground; do
  for line in "peer stream up" "secure session ready"; do
    if ! grep -q "$line" "$f.log"; then echo "FAIL: $f bridge never logged '$line'"; rc=1; fi
  done
done
grep -q "TCP connected" air.log || { echo "FAIL: the air bridge never connected to the vehicle on 5760"; rc=1; }
if [ $rc -ne 0 ]; then tail -n 40 air.log ground.log vehicle.log; else echo "quickstart: PASS"; fi
exit $rc
