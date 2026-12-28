#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Three bridges in a chain: air -- relay -- ground. Air and ground share no
# network and hold no stream to each other; the only way between them is the
# SDK's mesh forwarding through the relay bridge. The relay has no MAVLink
# endpoint and is not a MAVLink peer of either end (relay_allow on the relay,
# mavlink = false on the ends), and the run checks it received no MAVLink and
# that the ends sent it none. A pymavlink vehicle in air and ground station
# in ground run the same checks as the two-bridge test.
#   relay.sh <op-mavlink> [clean|constrained]
set -euo pipefail
BIN="$(readlink -f "$1")"; PROFILE="${2:-clean}"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
mkdir -p "$WORK"
( umask 077; "$BIN" keygen > "$WORK/store.key" )
LOGF="${OP_MAVLINK_LOG:-info,op_mavlink=debug,offline_protocol=warn,openmls=warn}"
in_ns() { local ns="$1"; shift; sudo ip netns exec "$ns" sudo -u "$ME" env "PATH=$PATH" "OP_MAVLINK_LOG=$LOGF" "$@"; }
cleanup() {
  set +e
  for p in $(cat "$WORK"/*.pid 2>/dev/null); do sudo kill "$p" 2>/dev/null; done
  sleep 1
  "$HERE/netns.sh" down
}
trap cleanup EXIT
"$HERE/netns.sh" down
"$HERE/netns.sh" up3 "$PROFILE"

BUDGET=16000
ORDERING=""
if [ "$PROFILE" = "constrained" ]; then
  BUDGET=4000
  # Across two lossy hops an ACK can trail newer telemetry by over 2 s.
  # Keep it in order for the full 5 s that fake_pair.py waits for it.
  ORDERING="reorder_hold_ms = 5000"
fi
cfg() { # name mesh-block [endpoint-port]
  local ep=""
  if [ -n "${3:-}" ]; then ep="[[endpoint]]
type = \"udp-server\"
listen = \"127.0.0.1:$3\""; fi
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
store_key_file = "$WORK/store.key"

$2

$ep

[traffic]
max_bytes_per_sec = $BUDGET
stats_interval_s = 10
$ORDERING
CFG
}
for n in air relay ground; do cfg "$n" "[mesh]" 1; done
AIR="$("$BIN" identity -c "$WORK/air.toml")"
RELAY="$("$BIN" identity -c "$WORK/relay.toml")"
GROUND="$("$BIN" identity -c "$WORK/ground.toml")"
echo "air=$AIR relay=$RELAY ground=$GROUND"

# Air and ground name each other as peers by address only (no host: they
# cannot dial each other) and dial the relay.
cfg air "[mesh]
listen = \"10.42.1.2:14600\"

[[mesh.peers]]
address = \"$GROUND\"
[[mesh.peers]]
host = \"10.42.1.1:14600\"
address = \"$RELAY\"
mavlink = false" 14551
cfg relay "[mesh]
listen = \"0.0.0.0:14600\"
relay_allow = [\"$AIR\", \"$GROUND\"]"
"$BIN" check -c "$WORK/relay.toml"
cfg ground "[mesh]
listen = \"10.42.2.2:14600\"

[[mesh.peers]]
address = \"$AIR\"
[[mesh.peers]]
host = \"10.42.2.1:14600\"
address = \"$RELAY\"
mavlink = false" 14561

start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" > "$WORK/$name.log" 2>&1 & echo $! > "$WORK/$name.pid"; }
start relay bridge-relay "$BIN" run -c "$WORK/relay.toml"
start air bridge-air "$BIN" run -c "$WORK/air.toml"
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
sleep 3
if sudo ip netns exec ground timeout 3 bash -c 'echo > /dev/tcp/10.42.1.2/14600' 2>/dev/null; then
  echo "FAIL: air is reachable from ground at the IP level"; exit 1
fi
echo "isolation: air and ground have no IP path to each other"

rc=0
start air vehicle "$PY" "$HERE/fake_pair.py" --role vehicle --vehicle udpout:127.0.0.1:14551 --signing --stats "$WORK/vehicle-stats.json"
in_ns ground "$PY" "$HERE/fake_pair.py" --role gcs --gcs udpout:127.0.0.1:14561 --timeout 180 --signing || rc=$?
sudo pkill -TERM -f "fake_pair.py --role vehicle" || true
sleep 2
if pgrep -f "fake_pair.py --role vehicle" >/dev/null; then
  echo "note: the vehicle script had not exited 2 s after SIGTERM; using its last saved counters"
fi
if [ -f "$WORK/vehicle-stats.json" ]; then
  cat "$WORK/vehicle-stats.json"; echo
  "$PY" - "$WORK/vehicle-stats.json" <<'PYCHK' || rc=1
import json, sys
s = json.load(open(sys.argv[1]))
assert s.get("commands", 0) >= 1, "vehicle saw no command"
assert s.get("vehicle_badsig", 1) == 0, "vehicle rejected signed frames: %s" % s
assert s.get("vehicle_goodsig", 0) > 0, "vehicle verified no signed frames"
print("vehicle side: signed frames from the ground verified across the relay, none rejected")
PYCHK
else
  echo "FAIL: no vehicle stats"; rc=1
fi
# The relay is not a MAVLink peer: let every bridge log its counters once
# more, then check the relay took in no MAVLink, and neither end kept a
# MAVLink queue for it.
for n in relay air ground; do sudo pkill -TERM -f "run -c $WORK/$n.toml" || true; done
sleep 3
if grep -E " stats local_in=" "$WORK/bridge-relay.log" | grep -qv "mesh_in=0 "; then
  echo "FAIL: the relay bridge received MAVLink:"; grep -E " stats local_in=" "$WORK/bridge-relay.log" | tail -n 3; rc=1
elif ! grep -q "mesh_in=0" "$WORK/bridge-relay.log"; then
  echo "FAIL: the relay bridge logged no counters"; rc=1
else
  echo "relay: mesh_in=0 in every stats line; it carried the SDK's ciphertext and saw no MAVLink"
fi
if grep -q "peer stats" "$WORK/bridge-relay.log"; then
  echo "FAIL: the relay bridge holds MAVLink peers:"; grep "peer stats" "$WORK/bridge-relay.log" | tail -n 3; rc=1
fi
for n in air ground; do
  if grep "peer stats" "$WORK/bridge-$n.log" | grep -q "peer=$RELAY"; then
    echo "FAIL: the $n bridge treats the relay as a MAVLink peer"; rc=1
  fi
done
[ $rc -eq 0 ] && echo "ends: neither air nor ground sent MAVLink to the relay"
echo "---- end bridges, last peer stats"
for n in air ground; do grep "peer stats" "$WORK/bridge-$n.log" | tail -n 1; done
for f in air relay ground; do echo "---- $f bridge log (tail)"; tail -n 25 "$WORK/bridge-$f.log"; done
exit $rc
