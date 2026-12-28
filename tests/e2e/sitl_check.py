#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Ground-station checks against ArduPilot SITL through two op-mavlink bridges.

Connects to the ground bridge and proves, against a real autopilot:

1. HEARTBEAT from the vehicle arrives.
2. Telemetry (ATTITUDE, SYS_STATUS, GLOBAL_POSITION_INT, GPS_RAW_INT) arrives
   after requesting streams with REQUEST_DATA_STREAM.
3. A 5-item mission uploads (MISSION_COUNT / MISSION_REQUEST_INT /
   MISSION_ITEM_INT / MISSION_ACK) and reads back: 5 items, items 1 to 4
   identical to what was sent (command, latitude, longitude, altitude).
   Item 0 is home, which ArduPilot replaces with the vehicle's own home
   position, so for it only its presence and command (NAV_WAYPOINT) are
   checked.
4. COMMAND_LONG MAV_CMD_DO_SET_MODE to GUIDED is acknowledged with
   MAV_RESULT_ACCEPTED and the HEARTBEAT shows GUIDED.
5. COMMAND_LONG MAV_CMD_COMPONENT_ARM_DISARM is acknowledged and the
   HEARTBEAT shows armed.
6. COMMAND_LONG MAV_CMD_NAV_TAKEOFF to 10 m is acknowledged and
   GLOBAL_POSITION_INT shows the vehicle climbing above 5 m.
7. LAND is commanded and acknowledged.

Writes a JSON summary (timings) to --report.
"""
import argparse
import json
import os
import sys
import time

os.environ.setdefault("MAVLINK20", "1")
from pymavlink import mavutil  # noqa: E402

M = mavutil.mavlink
GUIDED = 4
LAND = 9


def log(*a):
    print("[sitl_check]", *a, flush=True)


class Check:
    def __init__(self, url, report):
        self.m = mavutil.mavlink_connection(url, source_system=255, source_component=190)
        self.report = report
        self.results = {}
        self.last_hb_sent = 0

    def fail(self, msg):
        log("FAIL:", msg)
        self.results["failed"] = msg
        self.write()
        sys.exit(1)

    def write(self):
        if self.report:
            with open(self.report, "w") as f:
                json.dump(self.results, f, indent=2)

    def beat(self):
        now = time.time()
        if now - self.last_hb_sent >= 1:
            self.m.mav.heartbeat_send(M.MAV_TYPE_GCS, M.MAV_AUTOPILOT_INVALID, 0, 0, 0)
            self.last_hb_sent = now

    def recv(self, types, timeout, cond=None):
        end = time.time() + timeout
        while time.time() < end:
            self.beat()
            msg = self.m.recv_match(type=types, blocking=True, timeout=0.5)
            if msg is None or msg.get_srcSystem() != 1:
                continue
            if cond is None or cond(msg):
                return msg
        return None

    def arm(self):
        """Arm, and wait for a HEARTBEAT that shows it."""
        ok = False
        t_arm = time.time()
        while time.time() - t_arm < 120:
            ack, ms = self.command(M.MAV_CMD_COMPONENT_ARM_DISARM, [1, 0, 0, 0, 0, 0, 0], name="arm")
            if ack and ack.result == M.MAV_RESULT_ACCEPTED:
                self.results.setdefault("arm_ack_ms", round(ms))
                ok = True
                break
            time.sleep(3)
        if not ok:
            self.fail("arming not accepted")
        if not self.recv("HEARTBEAT", 15, lambda h: h.base_mode & M.MAV_MODE_FLAG_SAFETY_ARMED):
            self.fail("HEARTBEAT never showed armed")
        log("HEARTBEAT shows armed")

    def command(self, cmd, params, timeout=10, tries=3, name=""):
        for attempt in range(tries):
            sent = time.time()
            self.m.mav.command_long_send(1, 1, cmd, attempt, *params)
            ack = self.recv("COMMAND_ACK", timeout, lambda a: a.command == cmd)
            if ack:
                ms = (time.time() - sent) * 1000
                log("%s: COMMAND_ACK result=%d in %.0f ms" % (name, ack.result, ms))
                return ack, ms
        return None, None

    def run(self):
        t0 = time.time()
        hb = self.recv("HEARTBEAT", 120, lambda h: h.autopilot == M.MAV_AUTOPILOT_ARDUPILOTMEGA)
        if not hb:
            self.fail("no HEARTBEAT from ArduPilot")
        self.results["heartbeat_s"] = round(time.time() - t0, 2)
        log("HEARTBEAT from ArduPilot (type %d) after %.1fs" % (hb.type, time.time() - t0))

        # Ask for telemetry (reliable class) and check it arrives.
        for _ in range(3):
            self.m.mav.request_data_stream_send(1, 0, M.MAV_DATA_STREAM_ALL, 4, 1)
            time.sleep(0.3)
        seen = {}
        want = {"ATTITUDE", "SYS_STATUS", "GLOBAL_POSITION_INT", "GPS_RAW_INT"}
        end = time.time() + 60
        asked = time.time()
        while time.time() < end and not want.issubset(seen):
            msg = self.recv(list(want), 2)
            if msg:
                seen[msg.get_type()] = seen.get(msg.get_type(), 0) + 1
            elif not seen and time.time() - asked >= 10:
                # The requests can expire on the way if a stream stalls on
                # the lossy link (seen in CI: nothing for 60 s). Ground
                # stations ask again until telemetry flows; so does this.
                self.m.mav.request_data_stream_send(1, 0, M.MAV_DATA_STREAM_ALL, 4, 1)
                self.results["stream_requests_repeated"] = self.results.get("stream_requests_repeated", 0) + 1
                asked = time.time()
        if not want.issubset(seen):
            self.fail("telemetry missing: %s" % sorted(want - set(seen)))
        log("telemetry arrived: %s" % sorted(seen))
        self.results["telemetry"] = sorted(seen)

        self.mission()

        # GUIDED needs a position estimate: wait for a 3D fix and retry.
        fix = self.recv("GPS_RAW_INT", 120, lambda g: g.fix_type >= 3)
        if not fix:
            self.fail("no 3D GPS fix in SITL")
        ok = False
        t_mode = time.time()
        while time.time() - t_mode < 120:
            ack, ms = self.command(M.MAV_CMD_DO_SET_MODE, [M.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED, GUIDED, 0, 0, 0, 0, 0], name="set mode GUIDED")
            if ack and ack.result == M.MAV_RESULT_ACCEPTED:
                self.results["mode_ack_ms"] = round(ms)
                ok = True
                break
            time.sleep(3)
        if not ok:
            self.fail("GUIDED mode not accepted")
        if not self.recv("HEARTBEAT", 15, lambda h: h.custom_mode == GUIDED):
            self.fail("HEARTBEAT never showed GUIDED")
        log("HEARTBEAT shows GUIDED")

        # ArduCopter disarms itself about 10 s after arming if it has not
        # taken off (DISARM_DELAY). Over the lossy link one extra TCP
        # retransmission timeout can make arm, the armed HEARTBEAT and the
        # takeoff take that long, and the takeoff is refused with
        # MAV_RESULT_FAILED (seen in CI: takeoff acknowledged 6.3 s after it
        # was sent). A pilot re-arms and tries again, so the check does too,
        # and reports how often it had to.
        for attempt in range(1, 4):
            self.arm()
            ack, ms = self.command(M.MAV_CMD_NAV_TAKEOFF, [0, 0, 0, 0, 0, 0, 10], name="takeoff")
            if ack and ack.result == M.MAV_RESULT_ACCEPTED:
                break
            hb = self.recv("HEARTBEAT", 10, lambda h: h.type != M.MAV_TYPE_GCS)
            disarmed = hb is not None and not (hb.base_mode & M.MAV_MODE_FLAG_SAFETY_ARMED)
            if not disarmed or attempt == 3:
                self.fail("takeoff not accepted: %s" % (ack.result if ack else "no ack"))
            log("takeoff refused (%s): the vehicle disarmed itself before it arrived; arming again"
                % (ack.result if ack else "no ack"))
        self.results["takeoff_attempts"] = attempt
        self.results["takeoff_ack_ms"] = round(ms)
        pos = self.recv("GLOBAL_POSITION_INT", 60, lambda p: p.relative_alt > 5000)
        if not pos:
            self.fail("vehicle did not climb above 5 m")
        log("climbing: relative altitude %.1f m" % (pos.relative_alt / 1000.0))
        self.results["climbed_m"] = pos.relative_alt / 1000.0

        ack, ms = self.command(M.MAV_CMD_DO_SET_MODE, [M.MAV_MODE_FLAG_CUSTOM_MODE_ENABLED, LAND, 0, 0, 0, 0, 0], name="set mode LAND")
        if not ack or ack.result != M.MAV_RESULT_ACCEPTED:
            self.fail("LAND not accepted")
        self.results["total_s"] = round(time.time() - t0, 1)
        self.results["passed"] = True
        self.write()
        log("PASS in %.0fs" % (time.time() - t0))

    def mission(self):
        home_lat, home_lon = -35.363261, 149.165230
        items = []
        for i in range(5):
            cmd = M.MAV_CMD_NAV_TAKEOFF if i == 1 else M.MAV_CMD_NAV_WAYPOINT
            items.append((i, cmd, int((home_lat + 0.0002 * i) * 1e7), int((home_lon + 0.0003 * i) * 1e7), 20.0 + i))
        t = time.time()
        # Upload.
        self.m.mav.mission_count_send(1, 1, len(items), M.MAV_MISSION_TYPE_MISSION)
        sent = set()
        end = time.time() + 90
        result = None
        quiet = 0
        while time.time() < end:
            msg = self.recv(["MISSION_REQUEST_INT", "MISSION_REQUEST", "MISSION_ACK"], 5)
            if msg is None:
                quiet += 1
                # Our MISSION_COUNT or the vehicle's request may be lost:
                # start again. Once items have gone, ArduPilot gives up on a
                # transfer that stalls for a few seconds, so after 10 s with
                # nothing, start the whole upload again, as ground stations
                # do.
                if not sent or quiet >= 2:
                    if sent:
                        self.results["mission_upload_restarts"] = self.results.get("mission_upload_restarts", 0) + 1
                    self.m.mav.mission_count_send(1, 1, len(items), M.MAV_MISSION_TYPE_MISSION)
                    quiet = 0
                continue
            quiet = 0
            if msg.get_type() == "MISSION_ACK":
                if msg.type == M.MAV_MISSION_INVALID_SEQUENCE:
                    # ArduPilot asks again for an item it has not heard
                    # about within about 1 s, so on a slow link we answer
                    # the same request twice and it reports the second copy
                    # as out of sequence. The upload goes on (ground
                    # stations ignore this ack too).
                    self.results["mission_out_of_sequence_acks"] = self.results.get("mission_out_of_sequence_acks", 0) + 1
                    continue
                if (msg.type in (M.MAV_MISSION_OPERATION_CANCELLED, M.MAV_MISSION_ERROR)
                        and self.results.get("mission_upload_restarts", 0) < 3):
                    # ArduPilot cancels a transfer when a requested item
                    # does not arrive within its timeout; at 20 % loss one
                    # TCP retransmission backoff can outlast it. Ground
                    # stations then upload again, so the check does too
                    # (at most three restarts in all, reported). Items of
                    # the cancelled transfer still on the way get
                    # MAV_MISSION_ERROR (no transfer in progress), so let
                    # them drain for a few round trips first, and treat a
                    # stray error the same way.
                    self.results["mission_upload_restarts"] = self.results.get("mission_upload_restarts", 0) + 1
                    log("mission upload ended by the vehicle (ack %d) after items %s; uploading again"
                        % (msg.type, sorted(sent)))
                    drain = time.time() + 5
                    while time.time() < drain:
                        self.recv(["MISSION_REQUEST_INT", "MISSION_REQUEST", "MISSION_ACK"], drain - time.time())
                    sent = set()
                    self.m.mav.mission_count_send(1, 1, len(items), M.MAV_MISSION_TYPE_MISSION)
                    continue
                result = msg.type
                break
            seq, cmd, lat, lon, alt = items[msg.seq]
            self.m.mav.mission_item_int_send(1, 1, seq, M.MAV_FRAME_GLOBAL_RELATIVE_ALT_INT, cmd,
                                             0, 1, 0, 0, 0, 0, lat, lon, alt, M.MAV_MISSION_TYPE_MISSION)
            sent.add(msg.seq)
        if result != M.MAV_MISSION_ACCEPTED:
            self.fail("mission upload not accepted (ack %s, sent %s)" % (result, sorted(sent)))
        up_ms = (time.time() - t) * 1000
        log("mission of %d items uploaded in %.0f ms" % (len(items), up_ms))

        # Read back.
        t = time.time()
        count = None
        for _ in range(3):
            self.m.mav.mission_request_list_send(1, 1, M.MAV_MISSION_TYPE_MISSION)
            count = self.recv("MISSION_COUNT", 10)
            if count:
                break
        if not count or count.count != len(items):
            self.fail("MISSION_COUNT readback %s" % (count.count if count else None))
        got = {}
        for seq in range(count.count):
            for _ in range(3):
                self.m.mav.mission_request_int_send(1, 1, seq, M.MAV_MISSION_TYPE_MISSION)
                it = self.recv("MISSION_ITEM_INT", 10, lambda x: x.seq == seq)
                if it:
                    got[seq] = it
                    break
            if seq not in got:
                self.fail("no MISSION_ITEM_INT %d on readback" % seq)
        self.m.mav.mission_ack_send(1, 1, M.MAV_MISSION_ACCEPTED, M.MAV_MISSION_TYPE_MISSION)
        # Item 0 is home, which ArduPilot replaces with the vehicle's home.
        if got[0].command != M.MAV_CMD_NAV_WAYPOINT:
            self.fail("mission item 0 (home) has command %d on readback" % got[0].command)
        for seq, cmd, lat, lon, alt in items[1:]:
            it = got[seq]
            if it.command != cmd or it.x != lat or it.y != lon or abs(it.z - alt) > 0.01:
                self.fail("mission item %d differs on readback: %s" % (seq, it))
        down_ms = (time.time() - t) * 1000
        log("mission read back in %.0f ms: items 1-4 identical, item 0 is the vehicle's home" % down_ms)
        self.results["mission_upload_ms"] = round(up_ms)
        self.results["mission_readback_ms"] = round(down_ms)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--gcs", required=True)
    ap.add_argument("--report")
    args = ap.parse_args()
    Check(args.gcs, args.report).run()


if __name__ == "__main__":
    main()
