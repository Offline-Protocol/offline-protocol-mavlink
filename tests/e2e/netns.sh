#!/usr/bin/env bash
# Two Linux network namespaces joined by one veth pair, "air" (10.42.0.2) and
# "ground" (10.42.0.1). Only TCP port 14600 (the bridges' peer streams) may
# cross; everything else between them is dropped, so MAVLink can only get
# from one side to the other through the Offline Protocol SDK.
#
#   netns.sh up [clean|constrained]
#   netns.sh down
#
# "constrained" shapes both directions to 64 kbit/s with 50 ms delay and 1%
# loss, roughly a long-range telemetry radio.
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
    if [ "$profile" = "constrained" ]; then
      sudo ip netns exec "$ns" tc qdisc add dev "$dev" root netem delay 50ms rate 64kbit loss 1%
    fi
  done
  echo "netns up ($profile)"
}

down() {
  sudo ip netns del air 2>/dev/null || true
  sudo ip netns del ground 2>/dev/null || true
}

case "${1:-}" in
  up) up "${2:-clean}" ;;
  down) down ;;
  *) echo "usage: $0 up [clean|constrained] | down" >&2; exit 2 ;;
esac
