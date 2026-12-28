#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Bridge restarts. Two bridges in separate network namespaces (as run.sh), a
# pymavlink vehicle that sends HEARTBEAT, ATTITUDE and a numbered STATUSTEXT
# every second, and a ground-side recorder. Then, in order:
#
#   sender_restart_kept    the vehicle bridge restarts with its clock set two
#                          minutes back (libfaketime), session file kept.
#   sender_restart_lost    the same, with the session file deleted first, so
#                          the new run's session id is lower than the last.
#   sender_restart_normal  the vehicle bridge restarts with the real clock.
#   receiver_restart       the ground bridge is stopped for 8 s and started
#                          again; every numbered STATUSTEXT the vehicle sent
#                          meanwhile must arrive.
#
# After each: HEARTBEAT back within 20 s (45 s when the session file was
# lost) and steady; a COMMAND_LONG from the ground station acknowledged,
# and the vehicle's numbered STATUSTEXT flowing again, within 25 s; no
# STATUSTEXT delivered twice. With the clock two minutes back, both bridges
# must log that the peer's clock differs.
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

cfg() { # name mesh-block endpoint-block
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
store_key_file = "$WORK/store.key"

$2

$3

[traffic]
stats_interval_s = 5
CFG
}
# The vehicle sends to a UDP server; the ground bridge sends to the recorder
# with a udp-client endpoint (as toward QGroundControl), so frames that
# arrive right after a ground restart have somewhere to go at once.
AIR_EP='[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:14551"'
GROUND_EP='[[endpoint]]
type = "udp-client"
remote = "127.0.0.1:14570"'
cfg air "[mesh]" "$AIR_EP"; cfg ground "[mesh]" "$GROUND_EP"
AIR="$("$BIN" identity -c "$WORK/air.toml")"
GROUND="$("$BIN" identity -c "$WORK/ground.toml")"
cfg air "[mesh]
listen = \"10.42.0.2:14600\"
allow = [\"$GROUND\"]" "$AIR_EP"
cfg ground "[mesh]
listen = \"10.42.0.1:14600\"
[[mesh.peers]]
host = \"10.42.0.2:14600\"
address = \"$AIR\"" "$GROUND_EP"

start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" >> "$WORK/$name.log" 2>&1 & echo $! > "$WORK/$name.pid"; }
stop() { # name config: SIGTERM, then wait until the bridge and every wrapper
  # (sudo, faketime) are gone. faketime can exit before the bridge does, so
  # waiting on the wrapper's pid is not enough: the next run would find the
  # identity store still open.
  local pat="run -c $WORK/$2.toml"
  sudo pkill -TERM -f "$pat" || true
  for _ in $(seq 1 50); do pgrep -f "$pat" >/dev/null || break; sleep 0.2; done
  if pgrep -f "$pat" >/dev/null; then
    echo "bridge $2 did not stop within 10 s; killing it"
    sudo pkill -KILL -f "$pat" || true
    for _ in $(seq 1 25); do pgrep -f "$pat" >/dev/null || break; sleep 0.2; done
  fi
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
start ground recorder "$PY" "$HERE/restart_check.py" record --gcs udpin:127.0.0.1:14570 --events "$EV"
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

# The air bridge (two minutes behind) must see the ground ahead by about
# 120 s, the ground bridge the air behind by as much, and neither may warn
# about anything else (the clocks agree within a second otherwise).
check_clock() { # bridge min max
  local vals; vals="$(grep "peer's clock differs" "$WORK/bridge-$1.log" | grep -o 'ahead_ms=[-0-9]*' | cut -d= -f2 | tr '\n' ' ')"
  echo "$1 bridge clock warnings (ahead_ms): ${vals:-none}"
  [ -n "$vals" ] || { echo "FAIL: the $1 bridge never warned about the two-minute clock difference"; clockfail=1; return; }
  for v in $vals; do
    if [ "$v" -lt "$2" ] || [ "$v" -gt "$3" ]; then echo "FAIL: $1 bridge warned ahead_ms=$v, expected $2 to $3"; clockfail=1; fi
  done
}
check_clock air 110000 130000
check_clock ground -130000 -110000
sudo pkill -TERM -f "restart_check.py record" || true
sudo pkill -TERM -f "fake_pair.py --role vehicle" || true
sleep 2
cat "$WORK/phases.txt"
rc=0
"$PY" "$HERE/restart_check.py" check --events "$EV" --phases "$WORK/phases.txt" \
    --vehicle-stats "$WORK/vehicle-stats.json" --report "$WORK/report-restart.json" || rc=$?
[ -n "${clockfail:-}" ] && rc=1
echo "---- ground bridge peer stats"; grep "peer stats" "$WORK/bridge-ground.log" | tail -n 8 || true
echo "---- air bridge log (tail)"; tail -n 20 "$WORK/bridge-air.log" || true
echo "---- ground bridge log (tail)"; tail -n 30 "$WORK/bridge-ground.log" || true
exit $rc
