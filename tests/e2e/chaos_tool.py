#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Traffic, recording and checks for the impairment, restart, flood and
multi-bridge tests (tests/e2e/chaos.sh, multi.sh, soak.sh).

vehicle   a pymavlink vehicle: HEARTBEAT at 1 Hz, ATTITUDE at --attitude-hz,
          a numbered STATUSTEXT "tick N" every second, and a COMMAND_ACK for
          every COMMAND_LONG addressed to it. The command number travels in
          the command id (40000 + n), so it survives MAVLink 1. It counts
          every command number it receives and how many came twice, and
          writes its counters to --stats every second.
gcs       a ground station that records what arrives (one JSON line per
          HEARTBEAT, "tick" STATUSTEXT and COMMAND_ACK; ATTITUDE counted per
          second) and sends a numbered COMMAND_LONG to each target every
          --cmd-interval seconds, until SIGTERM.
blast     sends pre-encoded, all-distinct ATTITUDE frames to a UDP port as
          fast as asked (tens of thousands a second), raw, without pymavlink.
monitor   samples the resident memory, CPU time, threads and open files of
          processes whose command line starts with a pattern, once a second.
check     reads the recordings and fails the run if a promise was broken.

Every option is in --help.
"""
import argparse
import hashlib
import json
import os
import re
import signal
import socket
import struct
import sys
import time

KEY = bytes(range(32))
CMD_BASE = 40000
# Frames sent within this long of the receiving program's start are not
# owed: it may not have been listening yet.
JOIN_S = 1.0
# Frames sent this soon before a declared outage are not owed (see excused).
OUTAGE_LEAD_S = 1.0


def log(*a):
    print("[chaos_tool]", *a, flush=True)


def save_json(path, obj):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(obj, f)
    os.replace(tmp, path)


def mavutil_for(v1):
    if v1:
        os.environ.pop("MAVLINK20", None)
    else:
        os.environ["MAVLINK20"] = "1"
    from pymavlink import mavutil
    return mavutil


def connect(mavutil, url, sysid, compid):
    if url.startswith("/"):
        return mavutil.mavlink_connection(url, baud=57600, source_system=sysid, source_component=compid)
    return mavutil.mavlink_connection(url, source_system=sysid, source_component=compid)


def watch_signing(m, sink):
    """Sort the signed frames pymavlink rejects into the two reasons that
    matter: a signature that does not verify (the frame was changed on the
    way: signing is broken) and a timestamp not newer than one already
    accepted from that sender (the frame came after a newer one, or twice).
    `sink(reason, msgid, n, src)` gets each rejection; `n` is the tick or
    command number when the frame is one of ours."""
    mav = m.mav
    orig = mav.check_signature

    def check(msgbuf, src_system, src_component):
        ok = orig(msgbuf, src_system, src_component)
        if not ok:
            h = hashlib.sha256()
            h.update(mav.signing.secret_key)
            h.update(bytes(msgbuf[:-6]))
            reason = "bad_signature" if h.digest()[:6] != bytes(msgbuf[-6:]) else "old_timestamp"
            msgid = msgbuf[7] | (msgbuf[8] << 8) | (msgbuf[9] << 16)
            payload = bytes(msgbuf[10:10 + msgbuf[1]])
            n = None
            if msgid == 253:  # STATUSTEXT
                mt = re.search(rb"tick (\d+)", payload)
                n = int(mt.group(1)) if mt else None
            elif msgid in (76, 77):  # COMMAND_LONG, COMMAND_ACK
                at = 28 if msgid == 76 else 0
                body = payload + bytes(32)
                n = struct.unpack("<H", body[at:at + 2])[0] - CMD_BASE
            sink(reason, msgid, n, src_system)
        return ok

    mav.check_signature = check


def stopper():
    stop = []
    signal.signal(signal.SIGTERM, lambda *a: stop.append(1))
    signal.signal(signal.SIGINT, lambda *a: stop.append(1))
    return stop


def vehicle(args):
    mavutil = mavutil_for(args.v1)
    M = mavutil.mavlink
    stop = stopper()
    m = connect(mavutil, args.url, args.sysid, 1)
    seen = {}
    stats = {"sysid": args.sysid, "commands": 0, "duplicate_commands": 0, "ticks_sent": 0,
             "attitude_sent": 0, "foreign_commands": 0, "sig_rejects": [],
             "started": round(time.time(), 3)}
    if args.signing:
        m.setup_signing(KEY, sign_outgoing=True, allow_unsigned_callback=lambda *a: False)
        watch_signing(m, lambda reason, msgid, n, src: stats["sig_rejects"].append(
            {"t": round(time.time(), 3), "reason": reason, "msgid": msgid, "n": n, "src": src}))
    last_hb = last_tick = last_save = 0.0
    next_att = time.time()
    att_dt = 1.0 / args.attitude_hz if args.attitude_hz > 0 else None
    flood_dt = 1.0 / args.flood_hz if args.flood_hz > 0 else None
    next_flood = time.time()
    flood_i = 0
    tick = 0
    boot = time.time()
    while not stop:
        now = time.time()
        try:
            if now - last_hb >= 1.0:
                m.mav.heartbeat_send(M.MAV_TYPE_QUADROTOR, M.MAV_AUTOPILOT_ARDUPILOTMEGA, 0, 0, 0)
                last_hb = now
            if args.ticks and now - last_tick >= 1.0:
                m.mav.statustext_send(M.MAV_SEVERITY_INFO, ("tick %06d" % tick).encode())
                tick += 1
                stats["ticks_sent"] = tick
                stats.setdefault("tick_times", []).append(round(now, 3))
                last_tick = now
            while att_dt and next_att <= now:
                m.mav.attitude_send(int((now - boot) * 1000) & 0xFFFFFFFF, 0.1, 0.2, 0.3, 0, 0, 0)
                stats["attitude_sent"] += 1
                next_att += att_dt
                if now - next_att > 1:
                    next_att = now
            while flood_dt and next_flood <= now:
                # Many distinct telemetry keys: NAMED_VALUE_FLOAT per name.
                name = ("v%05d" % (flood_i % args.flood_keys)).encode()
                m.mav.named_value_float_send(int((now - boot) * 1000) & 0xFFFFFFFF, name, float(flood_i))
                flood_i += 1
                next_flood += flood_dt
                if now - next_flood > 1:
                    next_flood = now
        except OSError:
            pass
        while True:
            try:
                msg = m.recv_match(blocking=False)
            except OSError:
                msg = None
            if msg is None:
                break
            if msg.get_type() != "COMMAND_LONG":
                continue
            if msg.target_system != args.sysid:
                stats["foreign_commands"] += 1
                continue
            n = msg.command - CMD_BASE
            if n in seen:
                stats["duplicate_commands"] += 1
            else:
                stats["commands"] += 1
            seen[n] = seen.get(n, 0) + 1
            try:
                m.mav.command_ack_send(msg.command, M.MAV_RESULT_ACCEPTED)
            except OSError:
                pass
        if args.stats and now - last_save >= 1.0:
            if args.signing:
                stats["goodsig"] = m.mav.signing.goodsig_count
                stats["badsig"] = m.mav.signing.badsig_count
            stats["command_numbers"] = sorted(seen)
            save_json(args.stats, stats)
            last_save = now
        time.sleep(0.002 if (att_dt and att_dt < 0.01) or flood_dt else 0.005)
    if args.stats:
        if args.signing:
            stats["goodsig"] = m.mav.signing.goodsig_count
            stats["badsig"] = m.mav.signing.badsig_count
        stats["command_numbers"] = sorted(seen)
        save_json(args.stats, stats)
    log("vehicle %d: %s" % (args.sysid, {k: v for k, v in stats.items() if not isinstance(v, list)}))


def gcs(args):
    mavutil = mavutil_for(args.v1)
    M = mavutil.mavlink
    stop = stopper()
    m = connect(mavutil, args.url, args.sysid, 190)
    targets = [int(t) for t in args.targets.split(",")]
    out = open(args.events, "a", buffering=1)

    def ev(**kw):
        kw["t"] = round(time.time(), 3)
        out.write(json.dumps(kw) + "\n")

    if args.signing:
        m.setup_signing(KEY, sign_outgoing=True, allow_unsigned_callback=lambda *a: False)
        watch_signing(m, lambda reason, msgid, n, src: ev(ev="sigreject", reason=reason, msgid=msgid, n=n, src=src))

    last_hb = last_cmd = last_sig = 0.0
    seq = args.first_command
    heard = set()
    att = {}
    att_second = int(time.time())
    while not stop:
        now = time.time()
        try:
            if now - last_hb >= 1.0:
                m.mav.heartbeat_send(M.MAV_TYPE_GCS, M.MAV_AUTOPILOT_INVALID, 0, 0, 0)
                last_hb = now
            ready = not args.wait_targets or heard.issuperset(targets)
            if ready and args.cmd_interval > 0 and now - last_cmd >= args.cmd_interval:
                for tgt in targets:
                    m.mav.command_long_send(tgt, 1, CMD_BASE + seq, 0, 0, 0, 0, 0, 0, 0, float(seq))
                    ev(ev="cmd", dst=tgt, n=seq)
                    seq += 1
                last_cmd = now
        except (OSError, AttributeError):
            # udpin has nobody to send to before the bridge has sent once.
            pass
        if args.signing and now - last_sig >= 1.0:
            ev(ev="sig", good=m.mav.signing.goodsig_count, bad=m.mav.signing.badsig_count)
            last_sig = now
        if int(now) != att_second:
            for src, n in att.items():
                out.write(json.dumps({"t": att_second, "ev": "att", "src": src, "n": n}) + "\n")
            att = {}
            att_second = int(now)
        try:
            msg = m.recv_match(blocking=True, timeout=0.05)
        except OSError:
            time.sleep(0.05)
            continue
        if msg is None:
            continue
        t = msg.get_type()
        src = msg.get_srcSystem()
        if t == "BAD_DATA":
            continue
        if src == args.sysid:
            continue
        if t == "HEARTBEAT":
            heard.add(src)
            ev(ev="hb", src=src)
        elif t == "ATTITUDE":
            att[src] = att.get(src, 0) + 1
        elif t == "STATUSTEXT":
            text = msg.text if isinstance(msg.text, str) else msg.text.decode(errors="replace")
            mt = re.match(r"tick (\d+)", text)
            if mt:
                ev(ev="tick", src=src, n=int(mt.group(1)))
        elif t == "COMMAND_ACK":
            ev(ev="ack", src=src, n=msg.command - CMD_BASE, result=msg.result)
    if args.signing:
        ev(ev="sig", good=m.mav.signing.goodsig_count, bad=m.mav.signing.badsig_count)


def blast(args):
    """Raw ATTITUDE frames, each one different, to a UDP port."""
    os.environ["MAVLINK20"] = "1"
    from pymavlink.dialects.v20 import ardupilotmega as apm
    mav = apm.MAVLink(None, srcSystem=args.sysid, srcComponent=args.compid)
    frames = []
    for i in range(args.distinct):
        mav.seq = i & 0xFF
        msg = apm.MAVLink_attitude_message(i, 0.1, 0.2, 0.3, 0, 0, 0)
        frames.append(msg.pack(mav))
    host, port = args.url.rsplit(":", 1)
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4 << 20)
    dest = (host, int(port))
    end = time.time() + args.seconds
    sent = 0
    start = time.time()
    batch = max(1, args.rate // 100)
    while time.time() < end:
        for _ in range(batch):
            try:
                s.sendto(frames[sent % len(frames)], dest)
            except OSError:
                pass
            sent += 1
        behind = sent / args.rate - (time.time() - start)
        if behind > 0:
            time.sleep(behind)
    log("blast: sent %d frames in %.1f s (%.0f/s) to %s" % (sent, time.time() - start, sent / (time.time() - start), args.url))
    if args.stats:
        save_json(args.stats, {"sent": sent, "seconds": time.time() - start})


def monitor(args):
    stop = stopper()
    pats = []
    for p in args.match:
        name, pat = p.split("=", 1)
        pats.append((name, pat))
    out = open(args.out, "a", buffering=1)
    hz = os.sysconf("SC_CLK_TCK")
    while not stop:
        now = time.time()
        for pid in os.listdir("/proc"):
            if not pid.isdigit():
                continue
            try:
                with open("/proc/%s/cmdline" % pid, "rb") as f:
                    cmd = f.read().replace(b"\0", b" ").decode(errors="replace")
            except OSError:
                continue
            for name, pat in pats:
                if not cmd.startswith(pat):
                    continue
                try:
                    status = open("/proc/%s/status" % pid).read()
                    rss = int(re.search(r"VmRSS:\s+(\d+)", status).group(1))
                    threads = int(re.search(r"Threads:\s+(\d+)", status).group(1))
                    stat = open("/proc/%s/stat" % pid).read().rsplit(")", 1)[1].split()
                    cpu = (int(stat[11]) + int(stat[12])) / hz
                    fds = len(os.listdir("/proc/%s/fd" % pid))
                except (OSError, AttributeError, ValueError):
                    continue
                out.write(json.dumps({"t": round(now, 1), "name": name, "pid": int(pid), "rss_kb": rss,
                                      "threads": threads, "cpu_s": cpu, "fds": fds}) + "\n")
        time.sleep(args.interval)


def load_events(path):
    evs = []
    with open(path) as f:
        for line in f:
            line = line.strip()
            if line:
                try:
                    evs.append(json.loads(line))
                except ValueError:
                    pass
    return evs


def load_windows(path):
    """Phases file: lines 'name start end' (unix seconds) of declared outages."""
    w = []
    if path and os.path.exists(path):
        for line in open(path):
            parts = line.split()
            if len(parts) == 3:
                w.append((parts[0], float(parts[1]), float(parts[2])))
    return w


def parse_peer_stats(log_path):
    """The bridge's 'peer stats' and 'stats' lines, as dicts, in order."""
    rows = []
    if not log_path or not os.path.exists(log_path):
        return rows
    for line in open(log_path, errors="replace"):
        if " stats" not in line:
            continue
        kv = dict(re.findall(r"(\w+)=([^\s]+)", line))
        kv["_peer"] = "peer stats" in line
        rows.append(kv)
    return rows


def check(args):
    evs = load_events(args.events)
    windows = load_windows(args.phases)
    failures = []
    report = {}

    def fail(msg):
        log("FAIL:", msg)
        failures.append(msg)

    def excused(t):
        # Inside a declared outage, within the recovery allowance after it,
        # or less than --outage-lead before it: a command sent 40 ms before
        # the link went dark was lost with it in one CI run (its ack needed
        # 100 ms, and a 30 s outage outlasts the 15 s command TTL). On a
        # lossy link a round trip takes seconds, so the lead is longer there.
        return any(s - args.outage_lead <= t <= e + args.recovery for _, s, e in windows)

    owed_ticks, owed_cmds, vehicle_rejects = {}, {}, {}

    def judge_rejects(who, key, rej):
        """A signature that does not verify always fails. A frame rejected as
        older than one already accepted arrived after a newer one from the
        same sender: for a tick or command that was owed (sent outside every
        declared outage) that is a loss and fails; for one sent during an
        outage it is reported only; any other frame (telemetry, which the
        bridge must drop once overtaken) counts against --max-old-sig."""
        bad = [x for x in rej if x["reason"] == "bad_signature"]
        old = [x for x in rej if x["reason"] == "old_timestamp"]
        owed, excused_old, other = [], [], []
        for x in old:
            src, n = x.get("src"), x.get("n")
            if n is not None and x["msgid"] == 253:
                (owed if n in owed_ticks.get(src, set()) else excused_old).append(x)
            elif n is not None and x["msgid"] in (76, 77):
                tgt = src if x["msgid"] == 77 else int(key[1:]) if key.startswith("v") else src
                (owed if n in owed_cmds.get(tgt, set()) else excused_old).append(x)
            else:
                other.append(x)
        report[key + "_sig_bad"] = len(bad)
        report[key + "_sig_old_owed"] = len(owed)
        report[key + "_sig_old_in_outage"] = len(excused_old)
        report[key + "_sig_old_other"] = len(other)
        if bad:
            fail("%s: %d signed frames arrived with a signature that does not verify" % (who, len(bad)))
        if owed:
            fail("%s rejected %d owed frames as older than one already accepted: %s" % (
                who, len(owed), [(x["msgid"], x["n"]) for x in owed[:10]]))
        if len(other) > args.max_old_sig:
            fail("%s rejected %d other signed frames as older than one already accepted (limit %d): %s" % (
                who, len(other), args.max_old_sig, [x["msgid"] for x in other[:10]]))

    if not evs:
        fail("no events recorded")
    t_start = min(e["t"] for e in evs) if evs else 0
    t_end = max(e["t"] for e in evs) if evs else 0
    vehicles = [int(v) for v in args.vehicles.split(",")]
    stats = {}
    for path in (args.vehicle_stats or "").split(","):
        if path and os.path.exists(path):
            s = json.load(open(path))
            stats[s["sysid"]] = s

    for v in vehicles:
        hbs = sorted(e["t"] for e in evs if e["ev"] == "hb" and e["src"] == v)
        r = {}
        report["vehicle_%d" % v] = r
        if not hbs:
            fail("no HEARTBEAT from vehicle %d" % v)
            continue
        r["first_hb_after_s"] = round(hbs[0] - t_start, 1)
        # Heartbeat gaps outside declared outages.
        gaps = []
        for a, b in zip(hbs, hbs[1:]):
            if not excused(a) and not excused(b):
                gaps.append(b - a)
        r["max_hb_gap_s"] = round(max(gaps), 2) if gaps else None
        if gaps and max(gaps) > args.max_hb_gap:
            fail("vehicle %d: HEARTBEAT gap of %.1f s outside any declared outage (limit %.1f s)" % (v, max(gaps), args.max_hb_gap))
        # Recovery after each outage: the first heartbeat after it ends.
        for name, s, e in windows:
            after = [t for t in hbs if t > e]
            rec = round(after[0] - e, 1) if after else None
            r["recovery_s_" + name] = rec
            if rec is None or rec > args.recovery:
                fail("vehicle %d: no HEARTBEAT within %.0f s after %s ended (got %s)" % (v, args.recovery, name, rec))
        span = (hbs[-1] - hbs[0]) or 1
        r["hb_rate_hz"] = round((len(hbs) - 1) / span, 2)
        # Telemetry.
        att = sum(e["n"] for e in evs if e["ev"] == "att" and e["src"] == v)
        r["attitude_received"] = att
        if args.min_attitude and att < args.min_attitude:
            fail("vehicle %d: %d ATTITUDE received, expected at least %d" % (v, att, args.min_attitude))
        # Numbered STATUSTEXT (reliable class).
        ticks = [e["n"] for e in evs if e["ev"] == "tick" and e["src"] == v]
        if args.ticks:
            dup = len(ticks) - len(set(ticks))
            inv = sum(1 for a, b in zip(ticks, ticks[1:]) if b < a)
            r["ticks_received"] = len(set(ticks))
            r["ticks_duplicated"] = dup
            r["ticks_out_of_order"] = inv
            if dup:
                fail("vehicle %d: %d STATUSTEXT ticks arrived twice" % (v, dup))
            if inv > args.max_out_of_order:
                fail("vehicle %d: %d STATUSTEXT ticks arrived out of order (allowed %d)" % (v, inv, args.max_out_of_order))
            s = stats.get(v)
            if s:
                sent_times = s.get("tick_times", [])
                # Ticks sent outside outages, at least a command TTL before
                # the end, must have arrived.
                # A tick sent before this ground station was listening went
                # to nobody (a UDP server only sends to clients it has heard
                # from), so only ticks from JOIN_S after its start are owed.
                due = [i for i, t in enumerate(sent_times)
                       if not excused(t) and t_start + JOIN_S <= t < t_end - args.settle]
                owed_ticks[v] = {i for i, t in enumerate(sent_times) if not excused(t) and t >= t_start + JOIN_S}
                missing = [i for i in due if i not in set(ticks)]
                r["ticks_due"] = len(due)
                r["ticks_missing"] = len(missing)
                ratio = 1 - len(missing) / len(due) if due else 1
                r["tick_ratio"] = round(ratio, 4)
                if due and ratio < args.min_tick_ratio:
                    fail("vehicle %d: %d of %d STATUSTEXT ticks missing (ratio %.3f < %.3f); first missing %s" % (
                        v, len(missing), len(due), ratio, args.min_tick_ratio, missing[:10]))
        # Commands and acknowledgements.
        cmds = [e for e in evs if e["ev"] == "cmd" and e["dst"] == v]
        # Likewise a command sent before the vehicle was there to hear it.
        v_start = (stats.get(v) or {}).get("started", 0) + JOIN_S
        owed_cmds[v] = {c["n"] for c in cmds if not excused(c["t"]) and c["t"] >= v_start}
        acks = [e for e in evs if e["ev"] == "ack" and e["src"] == v]
        ack_n = [a["n"] for a in acks]
        dup_acks = len(ack_n) - len(set(ack_n))
        r["commands_sent"] = len(cmds)
        r["acks_received"] = len(set(ack_n))
        r["acks_duplicated"] = dup_acks
        if dup_acks:
            fail("vehicle %d: %d COMMAND_ACK arrived twice" % (v, dup_acks))
        sent_at = {c["n"]: c["t"] for c in cmds}
        foreign = [n for n in ack_n if n not in sent_at and n >= args.first_command]
        # Acks for commands another ground station sent are fine (broadcast
        # of acks to every ground station is MAVLink's normal behaviour).
        lat = sorted(a["t"] - sent_at[a["n"]] for a in acks if a["n"] in sent_at)
        if lat:
            r["ack_latency_ms_median"] = round(lat[len(lat) // 2] * 1000)
            r["ack_latency_ms_p90"] = round(lat[int(len(lat) * 0.9)] * 1000)
            r["ack_latency_ms_max"] = round(lat[-1] * 1000)
            if args.max_ack_median_ms and lat[len(lat) // 2] * 1000 > args.max_ack_median_ms:
                fail("vehicle %d: median command latency %.0f ms above %d ms" % (v, lat[len(lat) // 2] * 1000, args.max_ack_median_ms))
        due = [c for c in cmds if not excused(c["t"]) and v_start <= c["t"] < t_end - args.settle]
        acked = set(ack_n)
        missing = [c["n"] for c in due if c["n"] not in acked]
        ratio = 1 - len(missing) / len(due) if due else 1
        r["commands_due"] = len(due)
        r["ack_ratio"] = round(ratio, 4)
        if due and ratio < args.min_ack_ratio:
            fail("vehicle %d: %d of %d commands not acknowledged (ratio %.3f < %.3f); first missing %s" % (
                v, len(missing), len(due), ratio, args.min_ack_ratio, missing[:10]))
        if args.min_ack_ratio > 0 and not due:
            fail("vehicle %d: no commands were due for acknowledgement" % v)
        s = stats.get(v)
        if s:
            r["vehicle_commands"] = s.get("commands")
            r["vehicle_duplicate_commands"] = s.get("duplicate_commands")
            r["vehicle_foreign_commands"] = s.get("foreign_commands")
            if s.get("duplicate_commands"):
                fail("vehicle %d executed %d commands twice" % (v, s["duplicate_commands"]))
            if args.no_foreign and s.get("foreign_commands"):
                fail("vehicle %d received %d commands addressed to another vehicle" % (v, s["foreign_commands"]))
            rej = s.get("sig_rejects", [])
            vehicle_rejects[v] = rej
            if s.get("badsig", 0) > len(rej):
                fail("vehicle %d rejected %d signed frames for other reasons" % (v, s["badsig"] - len(rej)))
            if args.signing and not s.get("goodsig"):
                fail("vehicle %d verified no signed frames" % v)
            r["vehicle_goodsig"] = s.get("goodsig")
            r["vehicle_badsig"] = s.get("badsig")
        del foreign
    for v, rej in vehicle_rejects.items():
        judge_rejects("vehicle %d" % v, "v%d" % v, rej)
    sig = [e for e in evs if e["ev"] == "sig"]
    if args.signing:
        if not sig:
            fail("no signing counters from the ground station")
        else:
            report["gcs_goodsig"] = sig[-1]["good"]
            report["gcs_badsig"] = sig[-1]["bad"]
            rej = [e for e in evs if e["ev"] == "sigreject"]
            judge_rejects("the ground station", "gcs", rej)
            if sig[-1]["bad"] > len(rej):
                fail("the ground station rejected %d signed frames for other reasons" % (sig[-1]["bad"] - len(rej)))
            if not sig[-1]["good"]:
                fail("the ground station verified no signed frames")
    # Resources.
    if args.monitor and os.path.exists(args.monitor):
        samples = load_events(args.monitor)
        by = {}
        for s in samples:
            by.setdefault(s["name"], []).append(s)
        for name, ss in by.items():
            rss = [s["rss_kb"] for s in ss]
            r = report.setdefault("process_" + name, {})
            r["rss_mb_max"] = round(max(rss) / 1024, 1)
            r["rss_mb_last"] = round(rss[-1] / 1024, 1)
            r["threads_max"] = max(s["threads"] for s in ss)
            r["fds_max"] = max(s["fds"] for s in ss)
            r["cpu_s"] = ss[-1]["cpu_s"]
            if max(rss) / 1024 > args.max_rss_mb:
                fail("%s: resident memory reached %.0f MB (limit %d MB)" % (name, max(rss) / 1024, args.max_rss_mb))
            if max(s["fds"] for s in ss) > args.max_fds:
                fail("%s: %d open files (limit %d)" % (name, max(s["fds"] for s in ss), args.max_fds))
            if args.growth and len(ss) >= 40:
                # Unbounded growth: compare the middle and the last fifth of
                # the run, after the first fifth (start-up and first sessions).
                n = len(ss)
                mid = sorted(s["rss_kb"] for s in ss[n // 5: n * 3 // 5])
                end = sorted(s["rss_kb"] for s in ss[n * 4 // 5:])
                mid_med, end_med = mid[len(mid) // 2], end[len(end) // 2]
                grew = (end_med - mid_med) / 1024
                r["rss_mb_mid_median"] = round(mid_med / 1024, 1)
                r["rss_mb_end_median"] = round(end_med / 1024, 1)
                if grew > args.growth_mb:
                    fail("%s: resident memory grew %.1f MB between the middle and the end of the run (limit %.1f MB)" % (name, grew, args.growth_mb))
    # Bridge queues.
    for path in (args.bridge_logs or "").split(","):
        if not path:
            continue
        rows = parse_peer_stats(path)
        peers = [r for r in rows if r["_peer"]]
        name = os.path.basename(path)
        r = report.setdefault("queues_" + name, {})
        for key in ("reliable_queued", "latest_waiting", "held"):
            vals = [int(p[key]) for p in peers if key in p and p[key].isdigit()]
            if vals:
                r[key + "_max"] = max(vals)
        for key in ("restarts", "late", "skipped", "repeated", "stale", "expired", "overtaken", "reliable_overflow"):
            vals = [int(p[key]) for p in peers if key in p and p[key].isdigit()]
            if vals:
                r[key + "_last"] = vals[-1]
        totals = [r2 for r2 in rows if not r2["_peer"]]
        if totals:
            for key in ("endpoint_overflow", "malformed", "duplicates", "echoes", "send_failures", "refused"):
                if key in totals[-1]:
                    r[key] = totals[-1][key]
        lat = r.get("latest_waiting_max", 0)
        if lat > args.max_latest_waiting:
            fail("%s: %d telemetry values waiting at once (limit %d)" % (name, lat, args.max_latest_waiting))
        if r.get("reliable_queued_max", 0) > args.max_reliable_queued:
            fail("%s: %d reliable frames queued at once (limit %d)" % (name, r["reliable_queued_max"], args.max_reliable_queued))
    report["failures"] = failures
    if args.report:
        save_json(args.report, report)
    print(json.dumps(report, indent=1, sort_keys=True))
    if failures:
        sys.exit(1)
    log("PASS")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    v = sub.add_parser("vehicle")
    v.add_argument("--url", required=True)
    v.add_argument("--sysid", type=int, default=1)
    v.add_argument("--signing", action="store_true")
    v.add_argument("--v1", action="store_true")
    v.add_argument("--ticks", action="store_true")
    v.add_argument("--attitude-hz", type=float, default=50)
    v.add_argument("--flood-hz", type=float, default=0)
    v.add_argument("--flood-keys", type=int, default=200)
    v.add_argument("--stats")
    g = sub.add_parser("gcs")
    g.add_argument("--url", required=True)
    g.add_argument("--sysid", type=int, default=255)
    g.add_argument("--targets", default="1")
    g.add_argument("--events", required=True)
    g.add_argument("--signing", action="store_true")
    g.add_argument("--v1", action="store_true")
    g.add_argument("--cmd-interval", type=float, default=2.0)
    g.add_argument("--first-command", type=int, default=0)
    g.add_argument("--wait-targets", action="store_true",
                   help="send no command until every target has sent a HEARTBEAT")
    b = sub.add_parser("blast")
    b.add_argument("--url", required=True, help="host:port")
    b.add_argument("--rate", type=int, default=20000)
    b.add_argument("--seconds", type=float, default=20)
    b.add_argument("--distinct", type=int, default=100000)
    b.add_argument("--sysid", type=int, default=7)
    b.add_argument("--compid", type=int, default=1)
    b.add_argument("--stats")
    mo = sub.add_parser("monitor")
    mo.add_argument("--match", action="append", required=True, help="name=command-line-prefix")
    mo.add_argument("--out", required=True)
    mo.add_argument("--interval", type=float, default=1.0)
    c = sub.add_parser("check")
    c.add_argument("--events", required=True)
    c.add_argument("--vehicles", default="1")
    c.add_argument("--vehicle-stats")
    c.add_argument("--phases")
    c.add_argument("--monitor")
    c.add_argument("--bridge-logs")
    c.add_argument("--report")
    c.add_argument("--signing", action="store_true")
    c.add_argument("--max-old-sig", type=int, default=0,
                   help="signed frames other than ticks and commands that each receiver may reject as older "
                        "than one it already accepted; owed ticks and commands and signatures that do not "
                        "verify always fail")
    c.add_argument("--ticks", action="store_true")
    c.add_argument("--no-foreign", action="store_true")
    c.add_argument("--first-command", type=int, default=0)
    c.add_argument("--recovery", type=float, default=60, help="seconds allowed after an outage")
    c.add_argument("--outage-lead", type=float, default=OUTAGE_LEAD_S,
                   help="commands sent this close before an outage are not owed (their round trip may not finish)")
    c.add_argument("--settle", type=float, default=20, help="ignore commands and ticks this close to the end")
    c.add_argument("--max-hb-gap", type=float, default=5)
    c.add_argument("--min-attitude", type=int, default=1)
    c.add_argument("--min-tick-ratio", type=float, default=1.0)
    c.add_argument("--max-out-of-order", type=int, default=0)
    c.add_argument("--min-ack-ratio", type=float, default=1.0)
    c.add_argument("--max-ack-median-ms", type=float, default=0)
    c.add_argument("--max-rss-mb", type=int, default=150)
    c.add_argument("--max-fds", type=int, default=256)
    c.add_argument("--growth", action="store_true")
    c.add_argument("--growth-mb", type=float, default=8)
    c.add_argument("--max-latest-waiting", type=int, default=4096)
    c.add_argument("--max-reliable-queued", type=int, default=1024)
    args = ap.parse_args()
    {"vehicle": vehicle, "gcs": gcs, "blast": blast, "monitor": monitor, "check": check}[args.cmd](args)


if __name__ == "__main__":
    main()
