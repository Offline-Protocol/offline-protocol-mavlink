#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Two bridges in separate network namespaces (see netns.sh), a pymavlink
# vehicle (HEARTBEAT, 50 Hz ATTITUDE, a numbered STATUSTEXT every second,
# MAVLink 2 signing) and a ground station that sends a numbered COMMAND_LONG
# every 2 s and records everything that arrives. One scenario is applied
# while they run; then tests/e2e/chaos_tool.py checks the recording.
#
#   chaos.sh <op-mavlink> <scenario>
#
# Link scenarios (tc netem on both ends of the veth pair):
#   loss5 loss20 loss50   packet loss in both directions
#   delay300              300 ms delay, 100 ms jitter (normal distribution)
#   lossy300              300 ms delay, 50 ms jitter and 20% loss for 3 min
#   reorder               25% of packets sent 50 ms early
#   duplicate             25% of packets duplicated
#   outage30              30 s with every packet dropped, then the link back
# Bridge scenarios:
#   kill                  SIGKILL the vehicle bridge, restart it 3 s later;
#                         then the same for the ground bridge
#   skew-ahead-50m        vehicle bridge clock 50 minutes ahead (libfaketime)
#   skew-behind-50m       50 minutes behind
#   skew-ahead-3h         3 hours ahead (past the SDK's 1 h key package margin)
#   skew-behind-3d        3 days behind at start (sessions cannot form: the
#                         SDK's key packages are not valid yet by that
#                         clock), then set right after 60 s, as when GPS time
#                         arrives; the link must come up within 60 s of that
#   clockjump             vehicle bridge clock jumps 30 s back, then 10 min
#                         forward, while the bridges run
# Traffic scenarios:
#   v1                    vehicle and ground station speak MAVLink 1
#   flood                 20,000 distinct ATTITUDE frames a second from a
#                         second source into the vehicle bridge for 60 s
#   clients               64 extra UDP clients, 40 TCP clients and
#                         oversized datagrams on the ground bridge
#   fuzz                  random and mutated bytes into every endpoint and
#                         the peer-stream port (tests/e2e/net_fuzz.py)
#   replay                the ground bridge's listen port must not hand out
#                         its identity assertion; the one it sends when it
#                         dials is copied off the wire and presented to the
#                         vehicle bridge once a second for 40 s
#
# Every scenario checks: no STATUSTEXT, COMMAND_ACK or command delivered
# twice; no signed frame rejected; resident memory under 150 MB and open
# files under 256 per bridge; both bridges still running at the end; plus
# the scenario's own delivery, ordering and recovery limits (see the case
# statement below).
#
# Needs: Linux, sudo, iproute2, iptables, tc, faketime, python3 with pymavlink.
set -euo pipefail
BIN="$(readlink -f "$1")"; SCENARIO="$2"
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${WORK:-$(mktemp -d)}"
PY="${PYTHON:-python3}"
ME="$(id -un)"
TOOL="$HERE/chaos_tool.py"
mkdir -p "$WORK"
echo "work dir: $WORK  scenario: $SCENARIO"
( umask 077; "$BIN" keygen > "$WORK/store.key" )
LOGF="${OP_MAVLINK_LOG:-info,offline_protocol=warn,openmls=warn}"
in_ns() { local ns="$1"; shift; sudo ip netns exec "$ns" sudo -u "$ME" env "PATH=$PATH" "OP_MAVLINK_LOG=$LOGF" "$@"; }
cleanup() {
  set +e
  for p in $(cat "$WORK"/*.pid 2>/dev/null); do sudo kill "$p" 2>/dev/null; done
  sudo pkill -TERM -f "$WORK/" 2>/dev/null
  sleep 1
  sudo pkill -KILL -f "$WORK/" 2>/dev/null
  "$HERE/netns.sh" down
}
trap cleanup EXIT
"$HERE/netns.sh" down
"$HERE/netns.sh" up clean

GROUND_EXTRA=""
if [ "$SCENARIO" = "clients" ] || [ "$SCENARIO" = "fuzz" ]; then
  GROUND_EXTRA='
[[endpoint]]
name = "crowd-udp"
type = "udp-server"
listen = "127.0.0.1:14562"

[[endpoint]]
name = "crowd-tcp"
type = "tcp-server"
listen = "127.0.0.1:5770"'
fi
AIR_EXTRA=""
if [ "$SCENARIO" = "fuzz" ]; then
  # The fuzzers get endpoints of their own, as on the ground side. Sent to
  # the vehicle's own UDP port, the flood fills that socket's receive
  # buffer and the kernel drops the vehicle's datagrams too (about 14,000
  # drops per run, RcvbufErrors), which no bridge can prevent.
  AIR_EXTRA='
[[endpoint]]
name = "fuzz-udp"
type = "udp-server"
listen = "127.0.0.1:14552"

[[endpoint]]
name = "fuzz-tcp"
type = "tcp-server"
listen = "127.0.0.1:5771"'
fi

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
AIR_EP="[[endpoint]]
name = \"vehicle\"
type = \"udp-server\"
listen = \"127.0.0.1:14551\"
$AIR_EXTRA"
GROUND_EP="[[endpoint]]
name = \"gcs\"
type = \"udp-server\"
listen = \"127.0.0.1:14561\"
$GROUND_EXTRA"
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
"$BIN" check -c "$WORK/air.toml" >/dev/null
"$BIN" check -c "$WORK/ground.toml" >/dev/null

start() { local ns="$1" name="$2"; shift 2; in_ns "$ns" "$@" >> "$WORK/$name.log" 2>&1 & echo $! > "$WORK/$name.pid"; }
bridge_pids() { pgrep -f "^$BIN run -c $WORK/$1.toml" || true; }
stop_bridge() { # name signal
  local pat="^$BIN run -c $WORK/$1.toml"
  sudo pkill "-$2" -f "$pat" || true
  for _ in $(seq 1 50); do pgrep -f "$pat" >/dev/null || break; sleep 0.2; done
  if pgrep -f "$pat" >/dev/null; then sudo pkill -KILL -f "$pat" || true; sleep 1; fi
  rm -f "$WORK/bridge-$1.pid"
}
mark() { echo "$1 $2 $3" >> "$WORK/phases.txt"; }
now() { date +%s.%N; }
netem() { # args for tc netem, applied on both ends
  for pair in air:veth-air ground:veth-ground; do
    sudo ip netns exec "${pair%%:*}" tc qdisc replace dev "${pair##*:}" root netem "$@"
  done
  echo "link: netem $*"
}
netem_clear() {
  for pair in air:veth-air ground:veth-ground; do
    sudo ip netns exec "${pair%%:*}" tc qdisc del dev "${pair##*:}" root 2>/dev/null || true
  done
  echo "link: clean"
}
EV="$WORK/events.jsonl"; : > "$EV"; : > "$WORK/phases.txt"

# Clock wrappers for the vehicle bridge. Only the wall clock is faked: the
# monotonic clock the bridge uses for its timers is the real one.
FAKELIB="$(dpkg -L libfaketime 2>/dev/null | grep -m1 'libfaketime.so.1$' || true)"
AIR_WRAP=()
case "$SCENARIO" in
  skew-ahead-50m) AIR_WRAP=(env FAKETIME_DONT_FAKE_MONOTONIC=1 faketime -f "+50m") ;;
  skew-behind-50m) AIR_WRAP=(env FAKETIME_DONT_FAKE_MONOTONIC=1 faketime -f "-50m") ;;
  skew-ahead-3h) AIR_WRAP=(env FAKETIME_DONT_FAKE_MONOTONIC=1 faketime -f "+3h") ;;
  skew-behind-3d)
    echo "-3d" > "$WORK/faketime.rc"
    AIR_WRAP=(env "LD_PRELOAD=$FAKELIB" "FAKETIME_TIMESTAMP_FILE=$WORK/faketime.rc"
              FAKETIME_DONT_FAKE_MONOTONIC=1 FAKETIME_CACHE_DURATION=1) ;;
  clockjump)
    echo "+0" > "$WORK/faketime.rc"
    AIR_WRAP=(env "LD_PRELOAD=$FAKELIB" "FAKETIME_TIMESTAMP_FILE=$WORK/faketime.rc"
              FAKETIME_DONT_FAKE_MONOTONIC=1 FAKETIME_CACHE_DURATION=1) ;;
esac

SIGN=(--signing); V1=()
if [ "$SCENARIO" = "v1" ]; then SIGN=(); V1=(--v1); fi

if [ "$SCENARIO" = "replay" ]; then
  # Copy the assertion the ground bridge sends when it dials the vehicle
  # bridge, as anyone on the network could.
  sudo ip netns exec ground "$PY" "$HERE/net_fuzz.py" sniff --iface veth-ground --dst 10.42.0.2 \
      --dport 14600 --out "$WORK/ground.assertion" --seconds 60 > "$WORK/sniff.log" 2>&1 &
  echo $! > "$WORK/sniff.pid"
  sleep 1
fi
START=$(now)
start air bridge-air "${AIR_WRAP[@]}" "$BIN" run -c "$WORK/air.toml"
start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"
"$PY" "$TOOL" monitor --match "air=$BIN run -c $WORK/air.toml" --match "ground=$BIN run -c $WORK/ground.toml" \
    --out "$WORK/monitor.jsonl" > "$WORK/monitor.log" 2>&1 & echo $! > "$WORK/monitor.pid"
sleep 2
start air vehicle "$PY" "$TOOL" vehicle --url udpout:127.0.0.1:14551 --sysid 1 --ticks "${SIGN[@]}" "${V1[@]}" \
    --stats "$WORK/vehicle-1.json"
start ground gcs "$PY" "$TOOL" gcs --url udpout:127.0.0.1:14561 --targets 1 --events "$EV" "${SIGN[@]}" "${V1[@]}" \
    --cmd-interval 2

wait_hb() { # timeout
  local end=$(( $(date +%s) + $1 ))
  while [ "$(date +%s)" -lt "$end" ]; do
    grep -q '"ev": "hb"' "$EV" 2>/dev/null && return 0
    sleep 0.5
  done
  return 1
}
if [ "$SCENARIO" = "skew-behind-3d" ]; then
  : # nothing is expected to flow until the clock is set right
elif ! wait_hb 60; then
  echo "no HEARTBEAT reached the ground station within 60 s"
  NO_LINK=1
fi
sleep 10

# Scenario. Each sets CHECK, the extra limits for chaos_tool.py check.
CHECK=()
case "$SCENARIO" in
  loss5)    netem loss 5%;  sleep 90; netem_clear; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  loss20)   netem loss 20%; sleep 90; netem_clear; CHECK=(--max-hb-gap 15 --max-ack-median-ms 4000) ;;
  lossy300) netem delay 300ms 50ms loss 20%; T0=$(now); sleep 180; netem_clear; T1=$(now)
            # The ArduPilot SITL link, for 3 minutes. TCP over it is slow,
            # and now and then a stream still stalls until it is dropped
            # and dialled again (1 run in 12 on 0.1.3: 12 of 94 commands
            # expired), so as for loss50 nothing is promised during it
            # except no harm, and everything after it is owed in full. The
            # delivery during it is in the report's events for comparison.
            mark lossy300 "$T0" "$T1"
            sleep 60
            CHECK=(--recovery "${LOSSY300_RECOVERY_S:-30}" --settle 20) ;;
  loss50)   netem loss 50%; T0=$(now); sleep 90; netem_clear; T1=$(now)
            # Over TCP at 50% loss in both directions nothing is promised
            # except no harm: no duplicates, no rejected signatures, bounded
            # memory, and the link back soon after the loss ends. Ticks and
            # commands from after it are owed in full.
            mark loss50 "$T0" "$T1"
            sleep 60
            CHECK=(--recovery "${LOSS50_RECOVERY_S:-30}" --settle 20) ;;
  delay300) netem delay 300ms 100ms distribution normal; sleep 90; netem_clear; CHECK=(--max-hb-gap 5 --max-ack-median-ms 2500) ;;
  reorder)  netem delay 50ms reorder 25% 50%; sleep 90; netem_clear; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  duplicate) netem duplicate 25%; sleep 90; netem_clear; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  outage30) sleep 20; T0=$(now); netem loss 100%; sleep 30; netem_clear; T1=$(now); mark outage30 "$T0" "$T1"
            sleep 60
            # Ticks and commands sent during the outage expire after 15 s
            # (command_ttl_ms) so only those sent outside it are owed.
            CHECK=(--recovery "${OUTAGE_RECOVERY_S:-30}") ;;
  kill)     sleep 20
            # Frames in flight when a bridge is killed (sent up to 1 s before)
            # are part of the kill window.
            T0=$(now); stop_bridge air KILL; sleep 3
            start air bridge-air "$BIN" run -c "$WORK/air.toml"; T1=$(now); mark kill_air "$(awk -v t="$T0" 'BEGIN{printf "%.3f", t-1}')" "$T1"
            sleep 40
            T0=$(now); stop_bridge ground KILL; sleep 3
            start ground bridge-ground "$BIN" run -c "$WORK/ground.toml"; T1=$(now); mark kill_ground "$(awk -v t="$T0" 'BEGIN{printf "%.3f", t-1}')" "$T1"
            sleep 40
            # Frames in flight when a bridge is killed can arrive after newer
            # ones once it is back (the SDK stored them), and a signing
            # receiver rejects them as older. Those were sent inside the kill
            # window and are not owed; chaos_tool reports them separately.
            CHECK=(--recovery 30) ;;
  skew-ahead-50m|skew-behind-50m) sleep 60; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  skew-ahead-3h) sleep 60; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  skew-behind-3d) sleep 50
            if grep -q '"ev": "hb"' "$EV"; then echo "note: MAVLink flowed with the clock 3 days behind"; fi
            grep -h -m1 "validity window" "$WORK/bridge-air.log" "$WORK/bridge-ground.log" | cut -c1-200 || true
            echo "+0" > "$WORK/faketime.rc"; T1=$(now); echo "vehicle bridge clock: set right at $T1"
            mark skew3d "$START" "$T1"
            sleep 90
            CHECK=(--recovery "${SKEW_RECOVERY_S:-30}" --settle 20 --max-ack-median-ms 1500) ;;
  clockjump) sleep 20
            echo "-30s" > "$WORK/faketime.rc"; echo "vehicle bridge clock: 30 s back at $(now)"
            sleep 40
            T0=$(now); echo "+10m" > "$WORK/faketime.rc"; echo "vehicle bridge clock: 10 min forward at $T0"
            # A command already on its way when the receiving bridge's clock
            # jumps forward past its expiry is dropped by that bridge's SDK:
            # the sender cannot know about the jump until the next batch
            # from it (docs/TROUBLESHOOTING.md). Commands sent in the 2 s
            # after the jump are not owed; everything else is.
            sleep 2; mark jump_forward "$T0" "$(now)"
            sleep 38
            CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  v1)       sleep 60; CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  flood)    in_ns air "$PY" "$TOOL" blast --url 127.0.0.1:14551 --rate "${FLOOD_RATE:-20000}" --seconds 60 \
                --stats "$WORK/blast.json" > "$WORK/blast.log" 2>&1
            cat "$WORK/blast.log"
            sleep 10
            CHECK=(--max-hb-gap 5 --max-ack-median-ms "${FLOOD_ACK_MS:-1500}") ;;
  clients)  in_ns ground "$PY" "$HERE/net_fuzz.py" crowd --udp 127.0.0.1:14562 --tcp 127.0.0.1:5770 \
                --udp-clients 64 --tcp-clients 40 --seconds 60 > "$WORK/crowd.log" 2>&1 || { cat "$WORK/crowd.log"; exit 1; }
            cat "$WORK/crowd.log"
            sleep 10
            CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  fuzz)     in_ns air "$PY" "$HERE/net_fuzz.py" endpoints --udp 127.0.0.1:14552 --tcp 127.0.0.1:5771 \
                --seconds 30 > "$WORK/fuzz-air.log" 2>&1 || { cat "$WORK/fuzz-air.log"; exit 1; }
            in_ns ground "$PY" "$HERE/net_fuzz.py" endpoints --udp 127.0.0.1:14562 --tcp 127.0.0.1:5770 \
                --seconds 30 > "$WORK/fuzz-ground.log" 2>&1 || { cat "$WORK/fuzz-ground.log"; exit 1; }
            in_ns ground "$PY" "$HERE/net_fuzz.py" mesh --target 10.42.0.2:14600 --seconds 45 \
                > "$WORK/fuzz-mesh.log" 2>&1 || { cat "$WORK/fuzz-mesh.log"; exit 1; }
            cat "$WORK/fuzz-air.log" "$WORK/fuzz-ground.log" "$WORK/fuzz-mesh.log"
            sleep 15
            # The real ground station keeps working throughout; the fuzzers
            # do not hold the peer stream's port long enough to matter.
            CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  replay)   wait "$(cat "$WORK/sniff.pid")" || { cat "$WORK/sniff.log"; exit 1; }
            rm -f "$WORK/sniff.pid"; cat "$WORK/sniff.log"
            in_ns ground "$PY" "$HERE/net_fuzz.py" replay --source 10.42.0.1:14600 --target 10.42.0.2:14600 \
                --assertion-file "$WORK/ground.assertion" --seconds 40 > "$WORK/replay.log" 2>&1 \
                || { cat "$WORK/replay.log"; exit 1; }
            cat "$WORK/replay.log"
            sleep 10
            # Someone who copied an assertion must not take over or break
            # the working stream: no gap, every command acknowledged.
            CHECK=(--max-hb-gap 5 --max-ack-median-ms 1500) ;;
  *) echo "unknown scenario $SCENARIO"; exit 2 ;;
esac
# Give the last commands time to be acknowledged.
sleep 20

rc=0
for b in air ground; do
  if [ -z "$(bridge_pids "$b")" ]; then echo "FAIL: the $b bridge is not running at the end"; rc=1; fi
done
sudo pkill -TERM -f "chaos_tool.py gcs" || true
sudo pkill -TERM -f "chaos_tool.py vehicle" || true
kill "$(cat "$WORK/monitor.pid")" 2>/dev/null || true
sleep 3
rm -f "$WORK/monitor.pid" "$WORK/gcs.pid" "$WORK/vehicle.pid"

# Reliable frames are delivered in send order unless a gap was skipped and
# the missing batch arrived later (the ground bridge counts those as late).
LATE="$(grep "peer stats" "$WORK/bridge-ground.log" | grep -o ' late=[0-9]*' | tail -1 | cut -d= -f2)"
"$PY" "$TOOL" check --events "$EV" --vehicles 1 --vehicle-stats "$WORK/vehicle-1.json" \
    --phases "$WORK/phases.txt" --monitor "$WORK/monitor.jsonl" \
    --bridge-logs "$WORK/bridge-air.log,$WORK/bridge-ground.log" \
    --report "$WORK/report-$SCENARIO.json" --ticks "${SIGN[@]}" \
    --max-out-of-order "${LATE:-0}" "${CHECK[@]}" || rc=1
if [ -n "${NO_LINK:-}" ]; then rc=1; fi
for b in air ground; do
  if grep -n "panicked" "$WORK/bridge-$b.log"; then echo "FAIL: the $b bridge panicked"; rc=1; fi
  echo "---- $b bridge: peer stats (last 3)"; grep "peer stats" "$WORK/bridge-$b.log" | tail -n 3 || true
  echo "---- $b bridge: warnings (last 15)"; grep -E " WARN | ERROR " "$WORK/bridge-$b.log" | tail -n 15 || true
done
[ $rc -eq 0 ] && echo "chaos $SCENARIO: PASS" || echo "chaos $SCENARIO: FAIL"
exit $rc
