#!/usr/bin/env bash
# Bridge restarts. Two bridges in separate network namespaces (as run.sh), a
# pymavlink vehicle that sends HEARTBEAT, ATTITUDE and a numbered STATUSTEXT
# every second, and a ground-side recorder. Then, in order:
#
#   sender_restart_kept  the vehicle bridge restarts with its clock set two
#                        minutes back (libfaketime), session file kept.
#                        HEARTBEAT must be back within 20 s.
#   sender_restart_lost  the same, with the session file deleted first, so
#                        the new run's session id is lower than the last
#                        one. HEARTBEAT must be back within 45 s.
#   sender_restart_normal  the vehicle bridge restarts with the real clock.
#                        HEARTBEAT must be back within 20 s.
#   receiver_restart     the ground bridge is stopped for 8 s and started
#                        again. HEARTBEAT must be back within 30 s, and every
#                        numbered STATUSTEXT the vehicle sent while it was
#                        down must arrive, none twice.
#
#   restart.sh <op-mavlink>
# Needs: Linux, sudo, iproute2, iptables, faketime, python3 with pymavlink.
set -euo pipefail
BIN="$(readlink -f "$1")"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
mkdir -p "$WORK"
echo "work dir: $WORK"
( umask 077; "$BIN" keygen > "$WORK/store.key" )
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
"$HERE/netns.sh" up clean

cfg() { # name mesh-block endpoint-port
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
store_key_file = "$WORK/store.key"

$2

[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:$3"

[traffic]
stats_interval_s = 5
CFG
}
cfg air "[mesh]" 14551; cfg ground "[mesh]" 14561
AIR="$("$BIN" identity -c "$WORK/air.toml")"
GROUND="$("$BIN" identity -c "$WORK/ground.toml")"
cfg air "[mesh]
listen = \"10.42.0.2:14600\"
allow = [\"$GROUND\"]" 14551
cfg ground "[mesh]
listen = \"10.42.0.1:14600\"
[[mesh.peers]]
host = \"10.42.0.2:14600\"
address = \"$AIR\"" 14561

start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" >> "$WORK/$name.log" 2>&1 & echo $! > "$WORK/$name.pid"; }
stop() { # name: SIGTERM, then wait for the process to go
  local pid; pid="$(cat "$WORK/$1.pid")"
  sudo pkill -TERM -f "run -c $WORK/$2.toml" || true
  for _ in $(seq 1 50); do sudo kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
  sudo pkill -KILL -f "run -c $WORK/$2.toml" 2>/dev/null || true
  rm -f "$WORK/$1.pid"
}
mark() { echo "$1 $(date +%s.%N)" >> "$WORK/phases.txt"; }
EV="$WORK/events.jsonl"
: > "$EV"; : > "$WORK/phases.txt"
# Two minutes back: well inside the SDK's tolerance for credential times.
FAKE=(env FAKETIME_DONT_FAKE_MONOTONIC=1 faketime -f "-2m")

start air bridge-air "$BIN" run -c "$WORK/air.toml"
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
sleep 2
start air vehicle "$PY" "$HERE/fake_pair.py" --role vehicle --vehicle udpout:127.0.0.1:14551 --ticks --stats "$WORK/vehicle-stats.json"
start ground recorder "$PY" "$HERE/restart_check.py" record --gcs udpout:127.0.0.1:14561 --events "$EV"
"$PY" "$HERE/restart_check.py" wait-hb --events "$EV" --after 0 --timeout 60
sleep 10

echo "== sender restart, clock two minutes back, session file kept"
cat "$WORK"/air-data/session-air; echo
mark sender_restart_kept_down
stop bridge-air air
mark sender_restart_kept_up
start air bridge-air "${FAKE[@]}" "$BIN" run -c "$WORK/air.toml"
"$PY" "$HERE/restart_check.py" wait-hb --events "$EV" --after "$(tail -1 "$WORK/phases.txt" | cut -d' ' -f2)" --timeout 30 || true
cat "$WORK"/air-data/session-air; echo
sleep 10

echo "== sender restart, clock two minutes back, session file deleted"
mark sender_restart_lost_down
stop bridge-air air
rm -f "$WORK"/air-data/session-air
mark sender_restart_lost_up
start air bridge-air "${FAKE[@]}" "$BIN" run -c "$WORK/air.toml"
"$PY" "$HERE/restart_check.py" wait-hb --events "$EV" --after "$(tail -1 "$WORK/phases.txt" | cut -d' ' -f2)" --timeout 60 || true
cat "$WORK"/air-data/session-air; echo
sleep 10

echo "== sender restart, real clock again"
mark sender_restart_normal_down
stop bridge-air air
mark sender_restart_normal_up
start air bridge-air "$BIN" run -c "$WORK/air.toml"
"$PY" "$HERE/restart_check.py" wait-hb --events "$EV" --after "$(tail -1 "$WORK/phases.txt" | cut -d' ' -f2)" --timeout 30 || true
sleep 10

echo "== ground bridge stopped for 8 s"
mark receiver_restart_down
stop bridge-ground ground
sleep 8
mark receiver_restart_up
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
"$PY" "$HERE/restart_check.py" wait-hb --events "$EV" --after "$(tail -1 "$WORK/phases.txt" | cut -d' ' -f2)" --timeout 40 || true
sleep 15

sudo pkill -TERM -f "restart_check.py record" || true
sudo pkill -TERM -f "fake_pair.py --role vehicle" || true
sleep 2
cat "$WORK/phases.txt"
rc=0
"$PY" "$HERE/restart_check.py" check --events "$EV" --phases "$WORK/phases.txt" \
    --vehicle-stats "$WORK/vehicle-stats.json" --report "$WORK/report-restart.json" || rc=$?
echo "---- ground bridge peer stats"; grep "peer stats" "$WORK/bridge-ground.log" | tail -n 8 || true
echo "---- air bridge log (tail)"; tail -n 20 "$WORK/bridge-air.log" || true
echo "---- ground bridge log (tail)"; tail -n 30 "$WORK/bridge-ground.log" || true
exit $rc
