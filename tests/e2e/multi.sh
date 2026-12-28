#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Four bridges at once: two vehicles and two ground stations, each in its
# own network namespace on one virtual switch. Only TCP 14600 (the peer
# streams) is let in anywhere, so MAVLink crosses only through the SDK.
#
#   air1 (10.43.0.11)  vehicle sysid 1      gnd1 (10.43.0.21)  ground station 255
#   air2 (10.43.0.12)  vehicle sysid 2      gnd2 (10.43.0.22)  ground station 254
#
# Each vehicle bridge allows both ground bridges; each ground bridge dials
# both vehicles. Both ground stations command both vehicles every 2 s (after
# they have heard from both), with MAVLink 2 signing.
#
# Checks, for each ground station: HEARTBEAT, ATTITUDE and every numbered
# STATUSTEXT from both vehicles, once each and in order; every command it
# sent acknowledged once. For each vehicle: every command it received was
# addressed to it (routing by system id), none came twice, and no signed
# frame was rejected. Memory and open files bounded for every bridge.
#
#   multi.sh <op-mavlink> [seconds]
set -euo pipefail
BIN="$(readlink -f "$1")"; SECONDS_RUN="${2:-90}"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
TOOL="$HERE/chaos_tool.py"
mkdir -p "$WORK"
echo "work dir: $WORK"
( umask 077; "$BIN" keygen > "$WORK/store.key" )
LOGF="${OP_MAVLINK_LOG:-info,offline_protocol=warn,openmls=warn}"
in_ns() { local ns="$1"; shift; sudo ip netns exec "$ns" sudo -u "$ME" env "PATH=$PATH" "OP_MAVLINK_LOG=$LOGF" "$@"; }
NODES=(air1 air2 gnd1 gnd2)
declare -A IP=([air1]=10.43.0.11 [air2]=10.43.0.12 [gnd1]=10.43.0.21 [gnd2]=10.43.0.22)
down() {
  for n in "${NODES[@]}"; do sudo ip netns del "$n" 2>/dev/null || true; done
  sudo ip link del br-op 2>/dev/null || true
}
cleanup() {
  set +e
  sudo pkill -TERM -f "$WORK/" 2>/dev/null
  sleep 1
  sudo pkill -KILL -f "$WORK/" 2>/dev/null
  down
}
trap cleanup EXIT
down
sudo ip link add br-op type bridge
sudo ip link set br-op up
for n in "${NODES[@]}"; do
  sudo ip netns add "$n"
  sudo ip -n "$n" link set lo up
  sudo ip link add "v-$n" type veth peer name "p-$n"
  sudo ip link set "v-$n" netns "$n"
  sudo ip link set "p-$n" master br-op
  sudo ip link set "p-$n" up
  sudo ip -n "$n" addr add "${IP[$n]}/24" dev "v-$n"
  sudo ip -n "$n" link set "v-$n" up
  sudo ip netns exec "$n" iptables -A INPUT -i "v-$n" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  sudo ip netns exec "$n" iptables -A INPUT -i "v-$n" -p tcp --dport 14600 -j ACCEPT
  sudo ip netns exec "$n" iptables -A INPUT -i "v-$n" -j DROP
done
# The bridge in the root namespace must not filter bridged traffic.
sudo sysctl -qw net.bridge.bridge-nf-call-iptables=0 2>/dev/null || true

cfg() { # name mesh-block
  cat > "$WORK/$1.toml" <<CFG
[node]
name = "$1"
data_dir = "$WORK/$1-data"
store_key_file = "$WORK/store.key"

$2

[[endpoint]]
type = "udp-server"
listen = "127.0.0.1:14551"

[traffic]
stats_interval_s = 5
CFG
}
declare -A ADDR
for n in "${NODES[@]}"; do cfg "$n" "[mesh]"; ADDR[$n]="$("$BIN" identity -c "$WORK/$n.toml")"; done
for a in air1 air2; do
  cfg "$a" "[mesh]
listen = \"${IP[$a]}:14600\"
allow = [\"${ADDR[gnd1]}\", \"${ADDR[gnd2]}\"]"
done
for g in gnd1 gnd2; do
  cfg "$g" "[mesh]
[[mesh.peers]]
host = \"${IP[air1]}:14600\"
address = \"${ADDR[air1]}\"

[[mesh.peers]]
host = \"${IP[air2]}:14600\"
address = \"${ADDR[air2]}\""
done
for n in "${NODES[@]}"; do "$BIN" check -c "$WORK/$n.toml" >/dev/null; done

start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" >> "$WORK/$name.log" 2>&1 & }
MON=()
for n in "${NODES[@]}"; do
  start "$n" "bridge-$n" "$BIN" run -c "$WORK/$n.toml"
  MON+=(--match "$n=$BIN run -c $WORK/$n.toml")
done
"$PY" "$TOOL" monitor "${MON[@]}" --out "$WORK/monitor.jsonl" > "$WORK/monitor.log" 2>&1 &
MONPID=$!
sleep 2
start air1 vehicle-1 "$PY" "$TOOL" vehicle --url udpout:127.0.0.1:14551 --sysid 1 --ticks --signing --stats "$WORK/vehicle-1.json"
start air2 vehicle-2 "$PY" "$TOOL" vehicle --url udpout:127.0.0.1:14551 --sysid 2 --ticks --signing --stats "$WORK/vehicle-2.json"
start gnd1 gcs-1 "$PY" "$TOOL" gcs --url udpout:127.0.0.1:14551 --sysid 255 --targets 1,2 --wait-targets \
    --events "$WORK/events-gnd1.jsonl" --signing --cmd-interval 2 --first-command 0
start gnd2 gcs-2 "$PY" "$TOOL" gcs --url udpout:127.0.0.1:14551 --sysid 254 --targets 1,2 --wait-targets \
    --events "$WORK/events-gnd2.jsonl" --signing --cmd-interval 2 --first-command 10000
sleep "$SECONDS_RUN"
sleep 20
rc=0
for n in "${NODES[@]}"; do
  pgrep -f "^$BIN run -c $WORK/$n.toml" >/dev/null || { echo "FAIL: bridge $n is not running"; rc=1; }
done
sudo pkill -TERM -f "chaos_tool.py gcs" || true
sudo pkill -TERM -f "chaos_tool.py vehicle" || true
kill "$MONPID" 2>/dev/null || true
sleep 3
LOGS="$(printf "$WORK/bridge-%s.log," "${NODES[@]}")"
for g in gnd1 gnd2; do
  first=0; [ "$g" = gnd2 ] && first=10000
  late="$(grep "peer stats" "$WORK/bridge-$g.log" | grep -o ' late=[0-9]*' | cut -d= -f2 | sort -n | tail -1)"
  echo "== checks for the ground station behind $g"
  "$PY" "$TOOL" check --events "$WORK/events-$g.jsonl" --vehicles 1,2 \
      --vehicle-stats "$WORK/vehicle-1.json,$WORK/vehicle-2.json" --first-command "$first" \
      --monitor "$WORK/monitor.jsonl" --bridge-logs "${LOGS%,}" --report "$WORK/report-multi-$g.json" \
      --ticks --signing --no-foreign --max-out-of-order "${late:-0}" --max-hb-gap 5 --max-ack-median-ms 1500 || rc=1
done
for n in "${NODES[@]}"; do
  if grep -n "panicked" "$WORK/bridge-$n.log"; then echo "FAIL: bridge $n panicked"; rc=1; fi
  echo "---- $n: peer stats (last 2 per peer)"; grep "peer stats" "$WORK/bridge-$n.log" | tail -n 4 || true
done
[ $rc -eq 0 ] && echo "multi: PASS" || echo "multi: FAIL"
exit $rc
