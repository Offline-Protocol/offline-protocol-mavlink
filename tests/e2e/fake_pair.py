#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Two pymavlink endpoints on either side of two bridges, no autopilot.

The "vehicle" (sysid 1) sends HEARTBEAT at 1 Hz and ATTITUDE at 50 Hz, and
answers COMMAND_LONG with COMMAND_ACK. The "ground station" (sysid 255)
checks that heartbeats and rate-limited telemetry arrive, that a command is
acknowledged, that STATUSTEXT (reliable class) arrives complete and in
order, and, with --signing, that MAVLink 2 signed frames still verify after
crossing the mesh.

Usage:
  fake_pair.py --vehicle udpout:127.0.0.1:14551 --gcs udpout:127.0.0.1:14561
  fake_pair.py --role vehicle --vehicle URL --stats out.json   (until SIGTERM)
  fake_pair.py --role gcs --gcs URL
"""
import argparse
import json
import os
import signal
import sys
import threading
import time

os.environ.setdefault("MAVLINK20", "1")
from pymavlink import mavutil  # noqa: E402

KEY = bytes(range(32))


def log(*a):
    print("[fake_pair]", *a, flush=True)


def fail(msg):
    log("FAIL:", msg)
    sys.exit(1)


def save_stats(path, stats):
    """Writes the counters atomically, so a reader never sees half a file."""
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(stats, f)
    os.replace(tmp, path)


def vehicle(url, stop, signing, stats, stats_path=None, ticks=False):
    if url.startswith("/"):
        m = mavutil.mavlink_connection(url, baud=57600, source_system=1, source_component=1)
    else:
        m = mavutil.mavlink_connection(url, source_system=1, source_component=1)
    if signing:
        m.setup_signing(KEY, sign_outgoing=True)
    last_hb = 0.0
    last_saved = 0.0
    last_tick = 0.0
    tick = 0
    n = 0
    while not stop.is_set():
        now = time.time()
        if stats_path and now - last_saved >= 1.0:
            # Saved every second as well as at exit, so the counters can be
            # read even if the process is stuck when it is told to stop.
            stats["attitude_sent"] = n
            if signing:
                stats["vehicle_goodsig"] = m.mav.signing.goodsig_count
                stats["vehicle_badsig"] = m.mav.signing.badsig_count
            save_stats(stats_path, stats)
            last_saved = now
        if now - last_hb >= 1.0:
            m.mav.heartbeat_send(mavutil.mavlink.MAV_TYPE_QUADROTOR,
                                 mavutil.mavlink.MAV_AUTOPILOT_ARDUPILOTMEGA, 0, 0, 0)
            last_hb = now
        if ticks and now - last_tick >= 1.0:
            # A numbered STATUSTEXT (reliable class) every second, so a
            # ground station can tell which ones went missing or came twice.
            m.mav.statustext_send(mavutil.mavlink.MAV_SEVERITY_INFO, ("tick %06d" % tick).encode())
            stats["ticks_sent"] = tick + 1
            tick += 1
            last_tick = now
        m.mav.attitude_send(int(now * 1000) & 0xFFFFFFFF, 0.1, 0.2, 0.3, 0, 0, 0)
        n += 1
        while True:
            msg = m.recv_match(blocking=False)
            if msg is None:
                break
            t = msg.get_type()
            if t == "COMMAND_LONG" and msg.target_system == 1:
                stats["commands"] += 1
                m.mav.command_ack_send(msg.command, mavutil.mavlink.MAV_RESULT_ACCEPTED)
                # A burst of status text after the first command, which
                # must all arrive in order.
                for i in range(20 if stats["commands"] == 1 else 0):
                    m.mav.statustext_send(mavutil.mavlink.MAV_SEVERITY_INFO,
                                          ("seq %02d" % i).encode())
        time.sleep(0.02)
    stats["attitude_sent"] = n
    if signing:
        stats["vehicle_goodsig"] = m.mav.signing.goodsig_count
        stats["vehicle_badsig"] = m.mav.signing.badsig_count


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--vehicle")
    ap.add_argument("--gcs")
    ap.add_argument("--signing", action="store_true")
    ap.add_argument("--timeout", type=float, default=90)
    ap.add_argument("--role", choices=["both", "vehicle", "gcs", "listener"], default="both")
    ap.add_argument("--stats", help="vehicle role: write counters here on exit")
    ap.add_argument("--ticks", action="store_true",
                    help="vehicle role: send STATUSTEXT 'tick N' once a second")
    args = ap.parse_args()

    stop = threading.Event()
    stats = {"commands": 0}
    if args.role == "vehicle":
        signal.signal(signal.SIGTERM, lambda *a: stop.set())
        try:
            vehicle(args.vehicle, stop, args.signing, stats, args.stats, args.ticks)
        except KeyboardInterrupt:
            pass
        log("vehicle stats: %s" % stats)
        if args.stats:
            save_stats(args.stats, stats)
        return
    if args.role == "listener":
        # A passive ground station that only listens (as QGroundControl does
        # on UDP 14550): it must receive the vehicle's HEARTBEAT.
        lst = mavutil.mavlink_connection(args.gcs, source_system=254)
        end = time.time() + args.timeout
        while time.time() < end:
            hb = lst.recv_match(type="HEARTBEAT", blocking=True, timeout=1)
            if hb and hb.get_srcSystem() == 1:
                log("listener: HEARTBEAT from sysid 1")
                log("PASS")
                return
        fail("listener: no HEARTBEAT")
    t = None
    if args.role == "both":
        t = threading.Thread(target=vehicle, args=(args.vehicle, stop, args.signing, stats), daemon=True)
        t.start()

    g = mavutil.mavlink_connection(args.gcs, source_system=255, source_component=190)
    rejected = {}
    if args.signing:
        g.setup_signing(KEY, sign_outgoing=True, allow_unsigned_callback=lambda *a: False)
        # Record which message ids fail verification (pymavlink returns
        # them as BAD_DATA, which recv_match would otherwise skip silently).
        orig_recv = g.recv_msg

        def recv_hook():
            m = orig_recv()
            if m is not None and m.get_type() == "BAD_DATA":
                d = bytes(m.data)
                if len(d) > 9 and d[0] == 0xFD:
                    mid = d[7] | (d[8] << 8) | (d[9] << 16)
                    rejected[mid] = rejected.get(mid, 0) + 1
                    if len(d) >= 25 and d[2] & 1:
                        link = d[-13]
                        ts = int.from_bytes(d[-12:-6], "little")
                        key = (link, d[5], d[6])
                        last = g.mav.signing.stream_timestamps.get(key)
                        log("rejected signed frame: msgid=%d sys=%d comp=%d seq=%d link=%d ts=%d "
                            "last_accepted_ts=%s %s" % (mid, d[5], d[6], d[4], link, ts, last,
                                                          "repeat" if last == ts else
                                                          ("older" if last is not None and ts < last else "")))
            return m

        g.recv_msg = recv_hook

    deadline = time.time() + args.timeout

    def gcs_heartbeat():
        g.mav.heartbeat_send(mavutil.mavlink.MAV_TYPE_GCS, mavutil.mavlink.MAV_AUTOPILOT_INVALID, 0, 0, 0)

    # 1. Vehicle heartbeat reaches the ground station.
    t0 = time.time()
    hb = None
    while time.time() < deadline:
        gcs_heartbeat()
        hb = g.recv_match(type="HEARTBEAT", blocking=True, timeout=1)
        if hb and hb.get_srcSystem() == 1:
            break
        hb = None
    if not hb:
        fail("no HEARTBEAT from the vehicle")
    log("HEARTBEAT from sysid 1 after %.1fs" % (time.time() - t0))

    # 2. Telemetry arrives, rate limited (vehicle sends ATTITUDE at 50 Hz,
    # the bridge's default limit is 2 Hz). The first 3 s are skipped: right
    # after the link comes up, telemetry the SDK held for the last few
    # seconds can arrive in one burst.
    settle = time.time() + 3
    while time.time() < settle:
        g.recv_match(blocking=True, timeout=0.2)
    n = 0
    window = 6.0
    t1 = time.time()
    while time.time() - t1 < window:
        msg = g.recv_match(type="ATTITUDE", blocking=True, timeout=1)
        if msg and msg.get_srcSystem() == 1:
            n += 1
    rate = n / window
    log("ATTITUDE received at %.2f Hz over %.0f s (vehicle sends 50 Hz, limit 2 Hz)" % (rate, window))
    if n == 0:
        fail("no ATTITUDE")
    if rate > 3.0:
        fail("ATTITUDE was not rate limited: %.2f Hz (limit 2 Hz, test allows up to 3)" % rate)

    # 3. COMMAND_LONG round trip.
    ack = None
    latencies = []
    for attempt in range(5):
        sent = time.time()
        g.mav.command_long_send(1, 1, mavutil.mavlink.MAV_CMD_REQUEST_MESSAGE, 0, 148, 0, 0, 0, 0, 0, 0)
        ack = g.recv_match(type="COMMAND_ACK", blocking=True, timeout=5)
        if ack:
            latencies.append(time.time() - sent)
            break
    if not ack:
        fail("no COMMAND_ACK")
    if ack.result != mavutil.mavlink.MAV_RESULT_ACCEPTED:
        fail("COMMAND_ACK result %d" % ack.result)
    log("COMMAND_ACK in %.0f ms" % (latencies[0] * 1000))

    # 4. STATUSTEXT burst (reliable class): all 20, in order.
    texts = []
    t2 = time.time()
    while len(texts) < 20 and time.time() - t2 < 20:
        msg = g.recv_match(type="STATUSTEXT", blocking=True, timeout=1)
        if msg:
            texts.append(msg.text)
    want = ["seq %02d" % i for i in range(20)]
    if texts != want:
        fail("STATUSTEXT burst incomplete or out of order: %r" % texts)
    log("STATUSTEXT burst of 20 arrived complete and in order")
    # Four more, to tell the first command (which may wait for the SDK to
    # finish setting up) from the steady state.
    more = []
    for _ in range(4):
        time.sleep(0.5)
        sent = time.time()
        g.mav.command_long_send(1, 1, mavutil.mavlink.MAV_CMD_REQUEST_MESSAGE, 0, 148, 0, 0, 0, 0, 0, 0)
        ack = g.recv_match(type="COMMAND_ACK", blocking=True, timeout=5)
        if not ack:
            fail("no COMMAND_ACK for a later command")
        more.append(time.time() - sent)
    more.sort()
    log("later COMMAND_ACK in %.0f to %.0f ms (median %.0f ms)" % (more[0] * 1000, more[-1] * 1000, more[len(more) // 2] * 1000))

    if args.signing:
        # pymavlink rejects frames whose signature does not verify; count them.
        bad = g.mav.signing.badsig_count if hasattr(g.mav.signing, "badsig_count") else 0
        good = getattr(g.mav.signing, "goodsig_count", None)
        log("signing: good=%s bad=%s rejected by message id=%s" % (good, bad, rejected))
        if bad:
            fail("%d frames failed signature verification after crossing the mesh" % bad)
        if good is not None and good == 0:
            fail("no signed frames verified")

    stop.set()
    if t is None:
        log("PASS (ground station checks)")
        return
    t.join(timeout=2)
    if args.signing:
        log("vehicle signing: good=%s bad=%s" % (stats.get("vehicle_goodsig"), stats.get("vehicle_badsig")))
        if stats.get("vehicle_badsig"):
            fail("the vehicle rejected %d signed frames from the ground" % stats["vehicle_badsig"])
        if not stats.get("vehicle_goodsig"):
            fail("the vehicle verified no signed frames from the ground")
    log("vehicle handled %d command(s), sent %d ATTITUDE" % (stats["commands"], stats.get("attitude_sent", 0)))
    log("PASS")


if __name__ == "__main__":
    main()
