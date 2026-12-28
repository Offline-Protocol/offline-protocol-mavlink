#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Ground-side recorder and checker for the bridge restart test.

record: listens for a ground bridge's udp-client endpoint, sends a GCS
HEARTBEAT every second and a COMMAND_LONG every 3 s, and appends one JSON
line per HEARTBEAT, COMMAND_ACK and "tick N" STATUSTEXT from sysid 1 to an
events file, until SIGTERM. Survives the bridge going away.

check: reads the events file and a phases file written by restart.sh, and
checks each phase (see restart.sh).

Usage:
  restart_check.py record --gcs udpout:127.0.0.1:14561 --events ev.jsonl
  restart_check.py wait-hb --events ev.jsonl --after T --timeout S
  restart_check.py check --events ev.jsonl --phases phases.txt --vehicle-stats v.json
"""
import argparse
import json
import os
import signal
import sys
import time

os.environ.setdefault("MAVLINK20", "1")


def log(*a):
    print("[restart_check]", *a, flush=True)


def record(args):
    from pymavlink import mavutil
    stop = []
    signal.signal(signal.SIGTERM, lambda *a: stop.append(1))
    m = mavutil.mavlink_connection(args.gcs, source_system=255, source_component=190)
    out = open(args.events, "a", buffering=1)
    last_hb = 0.0
    last_cmd = 0.0
    while not stop:
        now = time.time()
        try:
            if now - last_hb >= 1.0:
                m.mav.heartbeat_send(mavutil.mavlink.MAV_TYPE_GCS,
                                     mavutil.mavlink.MAV_AUTOPILOT_INVALID, 0, 0, 0)
                last_hb = now
            if now - last_cmd >= 3.0:
                m.mav.command_long_send(1, 1, mavutil.mavlink.MAV_CMD_REQUEST_MESSAGE, 0,
                                        148, 0, 0, 0, 0, 0, 0)
                out.write(json.dumps({"t": now, "cmd": 1}) + "\n")
                last_cmd = now
        except (OSError, AttributeError):
            # udpin has nobody to send to until the bridge has sent once.
            pass
        try:
            msg = m.recv_match(blocking=True, timeout=0.05)
        except OSError:
            time.sleep(0.05)
            continue
        if msg is None or msg.get_srcSystem() != 1:
            continue
        t = msg.get_type()
        if t == "HEARTBEAT":
            out.write(json.dumps({"t": time.time(), "hb": 1}) + "\n")
        elif t == "COMMAND_ACK":
            out.write(json.dumps({"t": time.time(), "ack": 1}) + "\n")
        elif t == "STATUSTEXT" and msg.text.startswith("tick "):
            out.write(json.dumps({"t": time.time(), "tick": int(msg.text.split()[1])}) + "\n")


def load(path):
    ev = []
    if os.path.exists(path):
        with open(path) as f:
            for line in f:
                try:
                    ev.append(json.loads(line))
                except ValueError:
                    pass
    return ev


def wait_hb(args):
    end = time.time() + args.timeout
    while time.time() < end:
        hb = [e["t"] for e in load(args.events) if "hb" in e and e["t"] > args.after]
        if len(hb) >= 2:
            log("HEARTBEAT %.1f s after the mark" % (hb[0] - args.after))
            return
        time.sleep(0.5)
    log("FAIL: no HEARTBEAT within %.0f s of the mark" % args.timeout)
    sys.exit(1)


def check(args):
    ev = load(args.events)
    phases = {}
    with open(args.phases) as f:
        for line in f:
            k, v = line.split()
            phases[k] = float(v)
    ok = True
    hb = [e["t"] for e in ev if "hb" in e]
    acks = [e["t"] for e in ev if "ack" in e]
    ticks = [(e["t"], e["tick"]) for e in ev if "tick" in e]
    report = {}

    def fail(msg):
        nonlocal ok
        log("FAIL: " + msg)
        ok = False

    def first_after(times, t):
        later = [x for x in times if x > t]
        return later[0] - t if later else None

    names = ["sender_restart_kept", "sender_restart_lost", "sender_restart_normal",
             "receiver_restart"]
    hb_limit = {"sender_restart_lost": 45.0}
    for i, name in enumerate(names):
        if name + "_up" not in phases:
            continue
        up = phases[name + "_up"]
        end = phases.get(names[i + 1] + "_down", float("inf")) if i + 1 < len(names) else float("inf")
        r = {}
        # Telemetry: HEARTBEAT back within the limit, then steady.
        gap = first_after(hb, up)
        r["heartbeat_s"] = None if gap is None else round(gap, 1)
        limit = hb_limit.get(name, 20.0)
        if gap is None or gap > limit:
            fail("%s: HEARTBEAT came back after %s s (limit %.0f s)" % (name, gap, limit))
        else:
            window = [x for x in hb if up + gap <= x <= up + gap + 10]
            if len(window) < 7:
                fail("%s: only %d HEARTBEAT in the 10 s after it came back" % (name, len(window)))
        # Reliable class both ways: a COMMAND_ACK (ground station command
        # to the vehicle, acknowledgement back) and the vehicle's ticks.
        gap = first_after(acks, up)
        r["command_ack_s"] = None if gap is None or up + gap > end else round(gap, 1)
        if r["command_ack_s"] is None or r["command_ack_s"] > 25:
            fail("%s: no COMMAND_ACK within 25 s of the restart" % name)
        tick_times = [t for t, _ in ticks if up < t < end]
        r["ticks"] = len(tick_times)
        if not tick_times or tick_times[0] - up > 25:
            fail("%s: no tick STATUSTEXT within 25 s of the restart" % name)
        else:
            steady = [t for t in tick_times if tick_times[0] <= t <= tick_times[0] + 8]
            if len(steady) < 6:
                fail("%s: ticks did not keep flowing (%d in 8 s)" % (name, len(steady)))
        log("%s: %s" % (name, json.dumps(r)))
        report[name] = r

    # No tick is delivered twice.
    seen = {}
    for _, n in ticks:
        seen[n] = seen.get(n, 0) + 1
    twice = sorted(n for n, c in seen.items() if c > 1)
    report["ticks_received"] = len(seen)
    report["ticks_twice"] = twice
    if twice:
        fail("ticks delivered more than once: %s" % twice)

    # Ticks the vehicle sent while the ground bridge was down: the SDK
    # stores them and they must all arrive after the restart (the outage is
    # shorter than the 15 s command expiry).
    if "receiver_restart_down" in phases:
        down, up = phases["receiver_restart_down"], phases["receiver_restart_up"]
        before = [n for t, n in ticks if t < down]
        after = [n for t, n in ticks if t > up]
        if before and after:
            last_before = max(before)
            missing = [n for n in range(last_before + 1, max(after) + 1) if n not in seen]
            report["outage_ticks_missing"] = missing
            if missing:
                fail("ticks missing after the ground bridge restarted: %s" % missing)
            else:
                log("receiver_restart: every tick sent while the ground bridge was down arrived")
        else:
            fail("no ticks around the receiver restart (before=%d after=%d)" % (len(before), len(after)))

    print(json.dumps(report))
    if args.report:
        with open(args.report, "w") as f:
            json.dump(report, f)
    if not ok:
        sys.exit(1)
    log("PASS")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", choices=["record", "wait-hb", "check"])
    ap.add_argument("--gcs")
    ap.add_argument("--events", required=True)
    ap.add_argument("--after", type=float, default=0)
    ap.add_argument("--timeout", type=float, default=60)
    ap.add_argument("--phases")
    ap.add_argument("--vehicle-stats")
    ap.add_argument("--report")
    args = ap.parse_args()
    {"record": record, "wait-hb": wait_hb, "check": check}[args.mode](args)


if __name__ == "__main__":
    main()
