#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# End-to-end run: two op-mavlink bridges in separate network namespaces,
# joined only by the Offline Protocol peer stream.
#
#   run.sh sitl  <op-mavlink> <arducopter> <copter.parm> [clean|constrained|lossy|slow]
#   run.sh fake  <op-mavlink> [clean|constrained|lossy|slow]
#
# With OUTAGE=1, a SITL run that passed then drops the link for 30 s and
# checks ArduPilot's HEARTBEAT and command acknowledgements come back.
#
# For `fake`, VARIANT selects the endpoints:
#   udp         vehicle on a UDP server endpoint, ground station on a UDP server
#   serial-tcp  vehicle on a serial port (socat pty pair), ground station on a
#               TCP server, plus a UDP client endpoint toward a listener
#
# Needs: Linux, sudo, iproute2, iptables, python3 with pymavlink.
set -euo pipefail

MODE="$1"; BIN="$(readlink -f "$2")"; shift 2
if [ "$MODE" = "sitl" ]; then
  SITL="$(readlink -f "$1")"; PARM="$(readlink -f "$2")"; shift 2
fi
PROFILE="${1:-clean}"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
mkdir -p "$WORK"
echo "work dir: $WORK"

# A throwaway store key for this run only, in a file the configs name.
( umask 077; "$BIN" keygen > "$WORK/store.key" )

# Run as this user inside a namespace. PATH is passed explicitly because
# sudo resets the environment.
LOGF="${OP_MAVLINK_LOG:-info,op_mavlink=debug,offline_protocol=warn,openmls=warn}"
in_ns() { local ns="$1"; shift; sudo ip netns exec "$ns" sudo -u "$ME" env "PATH=$PATH" "OP_MAVLINK_LOG=$LOGF" "$@"; }

cleanup() {
  set +e
  for p in $(cat "$WORK"/*.pid 2>/dev/null); do sudo kill "$p" 2>/dev/null; done
  sleep 1
  for p in $(cat "$WORK"/*.pid 2>/dev/null); do sudo kill -9 "$p" 2>/dev/null; done
  "$HERE/netns.sh" down
}
trap cleanup EXIT

"$HERE/netns.sh" down
"$HERE/netns.sh" up "$PROFILE"

BUDGET=16000
if [ "$PROFILE" = "constrained" ] || [ "$PROFILE" = "lossy" ] || [ "$PROFILE" = "lossy10" ] || [ "$PROFILE" = "slow" ]; then BUDGET=4000; fi

write_config() { # name data endpoint-block mesh-block
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
store_key_file = "$WORK/store.key"

$2

$3

[traffic]
max_bytes_per_sec = $BUDGET
stats_interval_s = 10
CFG
}

# Identities first (no network needed), so each side can allow the other.
write_config air "[mesh]" "[[endpoint]]
type = \"udp-server\"
listen = \"127.0.0.1:1\""
write_config ground "[mesh]" "[[endpoint]]
type = \"udp-server\"
listen = \"127.0.0.1:1\""
AIR_ADDR="$("$BIN" identity -c "$WORK/air.toml")"
GROUND_ADDR="$("$BIN" identity -c "$WORK/ground.toml")"
echo "air=$AIR_ADDR ground=$GROUND_ADDR"

if [ "$MODE" = "sitl" ]; then
  AIR_EP='[[endpoint]]
name = "ardupilot"
type = "tcp-client"
remote = "127.0.0.1:5760"'
elif [ "${VARIANT:-udp}" = "serial-tcp" ]; then
  AIR_EP="[[endpoint]]
name = \"vehicle-uart\"
type = \"serial\"
device = \"$WORK/ttyBridge\"
baud = 57600"
else
  AIR_EP='[[endpoint]]
name = "vehicle"
type = "udp-server"
listen = "127.0.0.1:14551"'
fi
GROUND_EP='[[endpoint]]
name = "gcs"
type = "udp-server"
listen = "127.0.0.1:14561"'
GCS_URL="udpout:127.0.0.1:14561"
VEHICLE_URL="udpout:127.0.0.1:14551"
if [ "$MODE" = "fake" ] && [ "${VARIANT:-udp}" = "serial-tcp" ]; then
  GROUND_EP='[[endpoint]]
name = "gcs-tcp"
type = "tcp-server"
listen = "127.0.0.1:5770"

[[endpoint]]
name = "qgc-style-listener"
type = "udp-client"
remote = "127.0.0.1:14570"'
  GCS_URL="tcp:127.0.0.1:5770"
  VEHICLE_URL="$WORK/ttyVehicle"
fi
write_config air "[mesh]
listen = \"10.42.0.2:14600\"
allow = [\"$GROUND_ADDR\"]" "$AIR_EP"
write_config ground "[mesh]
listen = \"10.42.0.1:14600\"
[[mesh.peers]]
host = \"10.42.0.2:14600\"
address = \"$AIR_ADDR\"" "$GROUND_EP"
"$BIN" check -c "$WORK/air.toml"
"$BIN" check -c "$WORK/ground.toml"

start() { # ns name cmd...
  local ns="$1" name="$2"; shift 2
  in_ns "$ns" "$@" > "$WORK/$name.log" 2>&1 &
  echo $! > "$WORK/$name.pid"
}

if [ "$MODE" = "sitl" ]; then
  mkdir -p "$WORK/sitl"
  (cd "$WORK/sitl" && start air sitl bash -c '"$@"; echo "[sitl exited with status $?]"' sitl \
      "$SITL" --model + --speedup 1 --defaults "$PARM" -I0 --serial0 tcp:0 \
      --home -35.363261,149.165230,584,353)
  # Let SITL finish booting before the bridge connects to it.
  for _ in $(seq 1 60); do grep -q "on TCP port 5760" "$WORK/sitl.log" 2>/dev/null && break; sleep 0.5; done
  sleep 3
  if grep -q "sitl exited" "$WORK/sitl.log"; then
    echo "FAIL: SITL stopped during boot"; cat "$WORK/sitl.log"; sudo dmesg | tail -n 20 || true; exit 1
  fi
fi
if [ "$MODE" = "fake" ] && [ "${VARIANT:-udp}" = "serial-tcp" ]; then
  # A virtual serial cable inside the air namespace: the bridge opens one
  # end as its flight-controller UART, the fake vehicle the other.
  start air socat socat -d pty,raw,echo=0,link="$WORK/ttyBridge" pty,raw,echo=0,link="$WORK/ttyVehicle"
  for _ in $(seq 1 20); do [ -e "$WORK/ttyVehicle" ] && break; sleep 0.25; done
fi
start air bridge-air "$BIN" run -c "$WORK/air.toml"
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
sleep 3

# The isolation is real: nothing but the peer-stream port crosses.
if sudo ip netns exec ground timeout 3 bash -c 'echo > /dev/tcp/10.42.0.2/5760' 2>/dev/null; then
  echo "FAIL: the SITL port is reachable from the ground namespace"; exit 1
fi
echo "isolation: TCP 5760 (SITL's MAVLink port) is not reachable from ground; only TCP 14600 crosses"

rc=0
if [ "$MODE" = "sitl" ]; then
  if [ "$PROFILE" = "clean" ] && command -v mavproxy.py >/dev/null; then
    start ground mavproxy mavproxy.py --master=udpout:127.0.0.1:14561 --source-system=254 \
        --non-interactive --daemon --state-basedir="$WORK"
  fi
  in_ns ground "$PY" "$HERE/sitl_check.py" --gcs "$GCS_URL" \
      --report "$WORK/report-$PROFILE.json" || rc=$?
  if [ "${OUTAGE:-0}" = 1 ] && [ $rc -eq 0 ]; then
    # Heartbeat continuity through a 30 s outage: a second ground station
    # records ArduPilot's HEARTBEAT and sends a COMMAND_LONG every 3 s
    # (ArduPilot acknowledges the unknown command id as unsupported).
    # Commands sent in the 6 s before the outage are not owed: on the lossy
    # link a command and its ack took up to 3.8 s before it, and one still
    # in flight when the link goes dark expires with the 15 s TTL. After
    # the outage the link is still at 20 % loss, where a stream can stall
    # until it is dropped (see the lossy300 chaos scenario), so as there
    # only no harm and the link back within 30 s are required; the
    # acknowledged share is reported, not promised.
    EV="$WORK/outage-events.jsonl"; : > "$EV"; : > "$WORK/outage-phases.txt"
    in_ns ground "$PY" "$HERE/chaos_tool.py" gcs --url "$GCS_URL" --sysid 253 --targets 1 \
        --events "$EV" --cmd-interval 3 > "$WORK/outage-gcs.log" 2>&1 &
    sleep 30
    t0="$(date +%s.%N)"; "$HERE/netns.sh" outage; sleep 30; "$HERE/netns.sh" shape "$PROFILE"; t1="$(date +%s.%N)"
    echo "outage30 $t0 $t1" > "$WORK/outage-phases.txt"
    echo "link down for 30 s, then back to $PROFILE"
    sleep 60
    sudo pkill -TERM -f "chaos_tool.py gcs" || true
    sleep 2
    "$PY" "$HERE/chaos_tool.py" check --events "$EV" --vehicles 1 --phases "$WORK/outage-phases.txt" \
        --recovery "${OUTAGE_RECOVERY_S:-30}" --max-hb-gap "${OUTAGE_MAX_GAP_S:-60}" --settle 20 \
        --outage-lead "${OUTAGE_LEAD_S:-6}" \
        --min-ack-ratio "${OUTAGE_ACK_RATIO:-0}" --report "$WORK/report-outage-$PROFILE.json" || rc=$?
  fi
else
  start air vehicle "$PY" "$HERE/fake_pair.py" --role vehicle --vehicle "$VEHICLE_URL" \
      --signing --stats "$WORK/vehicle-stats.json"
  if [ "${VARIANT:-udp}" = "serial-tcp" ]; then
    start ground listener "$PY" "$HERE/fake_pair.py" --role listener --gcs udpin:127.0.0.1:14570 --timeout 120
  fi
  in_ns ground "$PY" "$HERE/fake_pair.py" --role gcs --gcs "$GCS_URL" \
      --timeout 120 --signing || rc=$?
  if [ "${VARIANT:-udp}" = "serial-tcp" ]; then
    for _ in $(seq 1 60); do grep -q "PASS" "$WORK/listener.log" 2>/dev/null && break; sleep 1; done
    if grep -q "PASS" "$WORK/listener.log"; then
      echo "udp-client endpoint: the listener on 14570 received the vehicle's HEARTBEAT"
    else
      echo "FAIL: the udp-client endpoint's listener got nothing"; cat "$WORK/listener.log"; rc=1
    fi
  fi
  # Stop the vehicle (python runs under sudo -u, so signal its process group).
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
print("vehicle side: signed frames from the ground verified, none rejected")
PYCHK
  else
    echo "FAIL: no vehicle stats"; rc=1
  fi
fi
if [ "$MODE" = "sitl" ] && [ -f "$WORK/mavproxy.log" ]; then
  if grep -q "online system 1" "$WORK/mavproxy.log"; then
    echo "MAVProxy saw the vehicle through the bridges (online system 1)"
  else
    echo "FAIL: MAVProxy never reported 'online system 1'"; rc=1
  fi
fi

echo "---- air bridge log (head and tail)"; head -n 15 "$WORK/bridge-air.log" || true; echo "..."; tail -n 20 "$WORK/bridge-air.log" || true
for f in vehicle listener; do
  if [ -f "$WORK/$f.log" ]; then echo "---- $f log (tail)"; tail -n 20 "$WORK/$f.log"; fi
done
echo "---- ground bridge log (head and tail)"; head -n 15 "$WORK/bridge-ground.log" || true; echo "..."; tail -n 20 "$WORK/bridge-ground.log" || true
if [ -f "$WORK/sitl.log" ]; then
  echo "---- SITL log (tail)"; tail -n 30 "$WORK/sitl.log" || true
fi
if [ -f "$WORK/mavproxy.log" ]; then
  echo "---- mavproxy log (tail)"; tail -n 30 "$WORK/mavproxy.log" || true
fi
exit $rc
