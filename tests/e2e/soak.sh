#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Soak: two bridges in namespaces (see netns.sh) on a link with 20 ms delay
# and 1% loss, carrying a vehicle's HEARTBEAT, 50 Hz ATTITUDE, 100 Hz of
# NAMED_VALUE_FLOAT over 300 names, and a numbered STATUSTEXT every second,
# and a ground station's numbered COMMAND_LONG every 2 s, all with MAVLink 2
# signing, for the given number of minutes.
#
# Records every second each bridge's resident memory, threads, open files
# and CPU time (monitor.jsonl), and every 10 s its queues (peer stats in the
# bridge logs). Fails on: memory that keeps growing (the median of the last
# fifth of the run more than 8 MB above the median of the middle), more than
# 150 MB at any time, queues over their bounds, any STATUSTEXT, command or
# acknowledgement lost or repeated, or a heartbeat gap over 5 s.
#
#   soak.sh <op-mavlink> <minutes>
set -euo pipefail
BIN="$(readlink -f "$1")"; MINUTES="${2:-3}"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
TOOL="$HERE/chaos_tool.py"
mkdir -p "$WORK"
echo "work dir: $WORK  minutes: $MINUTES"
( umask 077; "$BIN" keygen > "$WORK/store.key" )
LOGF="${OP_MAVLINK_LOG:-info,offline_protocol=warn,openmls=warn}"
in_ns() { local ns="$1"; shift; sudo ip netns exec "$ns" sudo -u "$ME" env "PATH=$PATH" "OP_MAVLINK_LOG=$LOGF" "$@"; }
cleanup() {
  set +e
  sudo pkill -TERM -f "$WORK/" 2>/dev/null
  sleep 1
  sudo pkill -KILL -f "$WORK/" 2>/dev/null
  "$HERE/netns.sh" down
}
trap cleanup EXIT
"$HERE/netns.sh" down
"$HERE/netns.sh" up clean
for pair in air:veth-air ground:veth-ground; do
  sudo ip netns exec "${pair%%:*}" tc qdisc replace dev "${pair##*:}" root netem delay 20ms loss 1%
done
cfg() {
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
stats_interval_s = 10
CFG
}
cfg air "[mesh]" 14551; cfg ground "[mesh]" 14561
AIR="$("$BIN" identity -c "$WORK/air.toml")"
GROUND="$("$BIN" identity -c "$WORK/ground.toml")"
cfg air "[mesh]
listen = \"10.42.0.2:14600\"
allow = [\"$GROUND\"]" 14551
cfg ground "[mesh]
[[mesh.peers]]
host = \"10.42.0.2:14600\"
address = \"$AIR\"" 14561
start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" >> "$WORK/$name.log" 2>&1 & }
start air bridge-air "$BIN" run -c "$WORK/air.toml"
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
"$PY" "$TOOL" monitor --match "air=$BIN run -c $WORK/air.toml" --match "ground=$BIN run -c $WORK/ground.toml" \
    --out "$WORK/monitor.jsonl" > "$WORK/monitor.log" 2>&1 &
MONPID=$!
sleep 2
start air vehicle "$PY" "$TOOL" vehicle --url udpout:127.0.0.1:14551 --sysid 1 --ticks --signing \
    --flood-hz 100 --flood-keys 300 --stats "$WORK/vehicle-1.json"
start ground gcs "$PY" "$TOOL" gcs --url udpout:127.0.0.1:14561 --targets 1 --events "$WORK/events.jsonl" \
    --signing --cmd-interval 2
end=$(( $(date +%s) + MINUTES * 60 ))
while [ "$(date +%s)" -lt "$end" ]; do
  sleep 60
  "$PY" - "$WORK/monitor.jsonl" <<'PY' || true
import json, sys
last = {}
for line in open(sys.argv[1]):
    s = json.loads(line)
    last[s["name"]] = s
print("  ".join("%s rss=%.1fMB cpu=%.0fs fds=%d" % (n, s["rss_kb"] / 1024, s["cpu_s"], s["fds"]) for n, s in sorted(last.items())), flush=True)
PY
done
sleep 20
rc=0
for b in air ground; do
  pgrep -f "^$BIN run -c $WORK/$b.toml" >/dev/null || { echo "FAIL: the $b bridge is not running"; rc=1; }
done
sudo pkill -TERM -f "chaos_tool.py gcs" || true
sudo pkill -TERM -f "chaos_tool.py vehicle" || true
kill "$MONPID" 2>/dev/null || true
sleep 3
late="$(grep "peer stats" "$WORK/bridge-ground.log" | grep -o ' late=[0-9]*' | tail -1 | cut -d= -f2)"
"$PY" "$TOOL" check --events "$WORK/events.jsonl" --vehicles 1 --vehicle-stats "$WORK/vehicle-1.json" \
    --monitor "$WORK/monitor.jsonl" --bridge-logs "$WORK/bridge-air.log,$WORK/bridge-ground.log" \
    --report "$WORK/report-soak.json" --ticks --signing --max-out-of-order "${late:-0}" \
    --max-hb-gap 5 --max-ack-median-ms 1500 --growth --growth-mb 8 --max-latest-waiting 2048 || rc=1
for b in air ground; do
  if grep -n "panicked" "$WORK/bridge-$b.log"; then echo "FAIL: the $b bridge panicked"; rc=1; fi
  echo "---- $b: peer stats over time"; grep "peer stats" "$WORK/bridge-$b.log" | awk 'NR % 6 == 1' | cut -c1-400 || true
done
[ $rc -eq 0 ] && echo "soak ($MINUTES min): PASS" || echo "soak ($MINUTES min): FAIL"
exit $rc
