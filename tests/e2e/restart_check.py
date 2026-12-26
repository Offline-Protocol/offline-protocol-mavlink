#!/usr/bin/env python3
"""Ground-side recorder and checker for the bridge restart test.

record: connects to a ground bridge endpoint, sends a GCS HEARTBEAT ten
times a second (so a restarted UDP server learns this address at once), and
appends one JSON line per HEARTBEAT and per "tick N" STATUSTEXT from sysid 1
to an events file, until SIGTERM. Survives the bridge going away.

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
    while not stop:
        now = time.time()
        if now - last_hb >= 0.1:
            try:
                m.mav.heartbeat_send(mavutil.mavlink.MAV_TYPE_GCS,
                                     mavutil.mavlink.MAV_AUTOPILOT_INVALID, 0, 0, 0)
            except OSError:
                pass
            last_hb = now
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
    ticks = [(e["t"], e["tick"]) for e in ev if "tick" in e]
    report = {}

    def first_hb_after(t):
        later = [x for x in hb if x > t]
        return later[0] - t if later else None

    # Telemetry comes back after each restart, within the limit given.
    names = ("sender_restart_kept", "sender_restart_lost", "sender_restart_normal",
             "receiver_restart")
    limits = {"sender_restart_lost": 45.0, "receiver_restart": 30.0}
    for i, name in enumerate(names):
        if name + "_up" not in phases:
            continue
        # For information: ticks (reliable class) received in this phase.
        end = phases.get(names[i + 1] + "_down", float("inf")) if i + 1 < len(names) else float("inf")
        report[name + "_ticks"] = len([n for t, n in ticks if phases[name + "_up"] < t < end])
    for name in names:
        limit = limits.get(name, 20.0)
        if name + "_up" not in phases:
            continue
        gap = first_hb_after(phases[name + "_up"])
        report[name + "_heartbeat_s"] = None if gap is None else round(gap, 1)
        if gap is None or gap > limit:
            log("FAIL: %s: HEARTBEAT came back after %s s (limit %.0f s)" % (name, gap, limit))
            ok = False
        else:
            log("%s: HEARTBEAT back %.1f s after the bridge restarted" % (name, gap))
        # And keeps flowing: at least one every 3 s over the next 10 s.
        if gap is not None:
            start = phases[name + "_up"] + gap
            window = [x for x in hb if start <= x <= start + 10]
            if len(window) < 3:
                log("FAIL: %s: only %d HEARTBEAT in the 10 s after it came back" % (name, len(window)))
                ok = False

    # No tick is delivered twice.
    seen = {}
    for _, n in ticks:
        seen[n] = seen.get(n, 0) + 1
    twice = sorted(n for n, c in seen.items() if c > 1)
    report["ticks_received"] = len(seen)
    report["ticks_twice"] = twice
    if twice:
        log("FAIL: ticks delivered more than once: %s" % twice)
        ok = False

    # Ticks the vehicle sent while the ground bridge was down: the SDK
    # stores them and they must arrive after the restart (within the
    # 15 s command expiry; the outage is shorter).
    if "receiver_restart_down" in phases and args.vehicle_stats:
        down, up = phases["receiver_restart_down"], phases["receiver_restart_up"]
        # Ticks received before the outage, and the first after it, bound
        # which numbers were sent during it.
        before = [n for t, n in ticks if t < down]
        after = [n for t, n in ticks if t > up]
        if before and after:
            last_before = max(before)
            later = sorted(set(after))
            # Every number from the last one before the outage up to the
            # highest received after it must be there.
            missing = [n for n in range(last_before + 1, max(later) + 1) if n not in seen]
            report["outage_ticks_missing"] = missing
            report["outage_ticks_delivered"] = len([n for n in later if n <= last_before + 12])
            if missing:
                log("FAIL: ticks missing after the ground bridge restarted: %s" % missing)
                ok = False
            else:
                log("receiver_restart: every tick sent while the ground bridge was down arrived "
                    "(%d after the last one seen before the outage)" % (max(later) - last_before))
        else:
            log("FAIL: no ticks around the receiver restart (before=%d after=%d)" % (len(before), len(after)))
            ok = False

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
