#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Two Linux network namespaces joined by one veth pair, "air" (10.42.0.2) and
# "ground" (10.42.0.1). Only TCP port 14600 (the bridges' peer streams) may
# cross; everything else between them is dropped, so MAVLink can only get
# from one side to the other through the Offline Protocol SDK.
#
#   netns.sh up [clean|constrained]
#   netns.sh up3 [clean|constrained]
#   netns.sh shape [clean|constrained|lossy]   (re-shape the air/ground pair)
#   netns.sh outage                            (drop every packet on it)
#   netns.sh down
#
# "up3" builds a chain instead: air (10.42.1.2) -- relay (10.42.1.1 and
# 10.42.2.1) -- ground (10.42.2.2). The relay namespace does not forward IP,
# so air and ground cannot reach each other at all except through a bridge
# running in the relay namespace.
#
# "constrained" shapes both directions to 64 kbit/s with 50 ms delay and 1%
# loss, roughly a long-range telemetry radio. "lossy" gives both directions
# 300 ms delay (50 ms jitter) and 20% loss, a link at the edge of its range.
set -euo pipefail

up() {
  local profile="${1:-clean}"
  sudo ip netns add air
  sudo ip netns add ground
  sudo ip link add veth-air type veth peer name veth-ground
  sudo ip link set veth-air netns air
  sudo ip link set veth-ground netns ground
  sudo ip -n air addr add 10.42.0.2/24 dev veth-air
  sudo ip -n ground addr add 10.42.0.1/24 dev veth-ground
  for ns in air ground; do
    sudo ip -n "$ns" link set lo up
  done
  sudo ip -n air link set veth-air up
  sudo ip -n ground link set veth-ground up
  for pair in air:veth-air ground:veth-ground; do
    ns="${pair%%:*}"; dev="${pair##*:}"
    sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
    sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -p tcp --dport 14600 -j ACCEPT
    sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -j DROP
    shape "$ns" "$dev" "$profile"
  done
  echo "netns up ($profile)"
}

shape() { # ns dev profile
  case "$3" in
    constrained) sudo ip netns exec "$1" tc qdisc replace dev "$2" root netem delay 50ms rate 64kbit loss 1% ;;
    lossy) sudo ip netns exec "$1" tc qdisc replace dev "$2" root netem delay 300ms 50ms loss 20% ;;
    lossy10) sudo ip netns exec "$1" tc qdisc replace dev "$2" root netem delay 300ms 50ms loss 10% ;;
    # Slower than what ArduPilot's telemetry takes at the 4000 bytes/s budget.
    slow) sudo ip netns exec "$1" tc qdisc replace dev "$2" root netem delay 100ms rate 16kbit ;;
    clean) ;;
    *) echo "unknown link profile $3" >&2; exit 2 ;;
  esac
}

shape_and_filter() { # ns dev profile
  local ns="$1" dev="$2" profile="$3"
  sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -p tcp --dport 14600 -j ACCEPT
  sudo ip netns exec "$ns" iptables -A INPUT -i "$dev" -j DROP
  shape "$ns" "$dev" "$profile"
}

up3() {
  local profile="${1:-clean}"
  for ns in air relay ground; do
    sudo ip netns add "$ns"
    sudo ip -n "$ns" link set lo up
  done
  sudo ip link add veth-air type veth peer name veth-ra
  sudo ip link add veth-ground type veth peer name veth-rg
  sudo ip link set veth-air netns air
  sudo ip link set veth-ra netns relay
  sudo ip link set veth-rg netns relay
  sudo ip link set veth-ground netns ground
  sudo ip -n air addr add 10.42.1.2/24 dev veth-air
  sudo ip -n relay addr add 10.42.1.1/24 dev veth-ra
  sudo ip -n relay addr add 10.42.2.1/24 dev veth-rg
  sudo ip -n ground addr add 10.42.2.2/24 dev veth-ground
  sudo ip -n air link set veth-air up
  sudo ip -n relay link set veth-ra up
  sudo ip -n relay link set veth-rg up
  sudo ip -n ground link set veth-ground up
  sudo ip netns exec relay sysctl -qw net.ipv4.ip_forward=0
  shape_and_filter air veth-air "$profile"
  shape_and_filter relay veth-ra "$profile"
  shape_and_filter relay veth-rg "$profile"
  shape_and_filter ground veth-ground "$profile"
  echo "netns chain up ($profile)"
}

down() {
  for ns in air relay ground; do
    sudo ip netns del "$ns" 2>/dev/null || true
  done
}

case "${1:-}" in
  up) up "${2:-clean}" ;;
  shape) shape air veth-air "${2:-clean}"; shape ground veth-ground "${2:-clean}"
         if [ "${2:-clean}" = clean ]; then
           sudo ip netns exec air tc qdisc del dev veth-air root 2>/dev/null || true
           sudo ip netns exec ground tc qdisc del dev veth-ground root 2>/dev/null || true
         fi ;;
  outage) for p in air:veth-air ground:veth-ground; do
            sudo ip netns exec "${p%%:*}" tc qdisc replace dev "${p##*:}" root netem loss 100%
          done ;;
  up3) up3 "${2:-clean}" ;;
  down) down ;;
  *) echo "usage: $0 up|up3|shape [clean|constrained|lossy] | outage | down" >&2; exit 2 ;;
esac
