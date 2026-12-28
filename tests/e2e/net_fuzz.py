#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Hostile traffic against a running bridge, for tests/e2e/chaos.sh.

crowd      many local clients at once: UDP clients from distinct ports
           sending valid HEARTBEATs and oversized datagrams, and TCP
           clients (half of which never read) sending frames and noise.
           Checks the TCP server accepts exactly its limit (16) and
           refuses the rest.
endpoints  random and mutated bytes into a UDP and a TCP endpoint:
           random datagrams up to 65,507 bytes, valid frames with bits
           flipped, truncated and spliced frames, long runs of start bytes.
mesh       hostile peer streams against a bridge's mesh.listen port:
           connect and close, random bytes, a zero length, a length above
           the 1 MiB ceiling, a large body dripped slowly, a preamble that
           does not verify, and idle connections that never send one.
sniff      copies the identity assertion a bridge sends when it dials off
           the wire (root, AF_PACKET), as anyone on the network could.
replay     checks a listening bridge sends nothing to a dialer that proved
           nothing (so its assertion cannot be copied that way), then
           presents a copied assertion to another bridge once a second, as
           an attacker on the network could.

Exits non-zero only when a check of its own fails; whether the bridges
survived is checked by chaos.sh.
"""
import argparse
import os
import random
import socket
import struct
import sys
import time

os.environ["MAVLINK20"] = "1"
from pymavlink.dialects.v20 import ardupilotmega as apm  # noqa: E402

rng = random.Random(0xF022)


def log(*a):
    print("[net_fuzz]", *a, flush=True)


def hostport(s):
    h, p = s.rsplit(":", 1)
    return h, int(p)


def valid_frames(n=200):
    mav = apm.MAVLink(None, srcSystem=42, srcComponent=1)
    out = []
    for i in range(n):
        mav.seq = i & 0xFF
        kind = i % 5
        if kind == 0:
            m = apm.MAVLink_heartbeat_message(6, 8, 0, 0, 0, 3)
        elif kind == 1:
            m = apm.MAVLink_attitude_message(i, 0.1, 0.2, 0.3, 0, 0, 0)
        elif kind == 2:
            m = apm.MAVLink_statustext_message(6, b"fuzz %d" % i)
        elif kind == 3:
            m = apm.MAVLink_param_value_message(b"FUZZ_%d" % i, 1.0, 9, 100, i)
        else:
            m = apm.MAVLink_named_value_float_message(i, b"n%d" % (i % 50), float(i))
        out.append(m.pack(mav))
    return out


def mutate(frames):
    data = bytearray()
    for _ in range(rng.randint(1, 6)):
        data += rng.choice(frames)
    for _ in range(rng.randint(1, 8)):
        if not data:
            break
        at = rng.randrange(len(data))
        op = rng.randrange(7)
        if op == 0:
            data[at] ^= 1 << rng.randrange(8)
        elif op == 1:
            data.insert(at, rng.choice([0xFD, 0xFE, 0x00, 0xFF, rng.randrange(256)]))
        elif op == 2:
            del data[at]
        elif op == 3:
            del data[at:]
        elif op == 4:
            data[at:at] = bytes([0xFD]) * rng.randint(1, 300)
        elif op == 5:
            data[at:at] = os.urandom(rng.randint(1, 300))
        else:
            data[at] = rng.randrange(256)
    return bytes(data)


def crowd(args):
    frames = valid_frames()
    end = time.time() + args.seconds
    udp = []
    for i in range(args.udp_clients):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.setblocking(False)
        s.bind(("127.0.0.1", 0))
        udp.append(s)
    dest = hostport(args.udp)
    tcp = []
    accepted = refused = 0
    for i in range(args.tcp_clients):
        s = socket.create_connection(hostport(args.tcp), timeout=5)
        tcp.append(s)
    # The server closes refused connections at once; accepted ones stay.
    time.sleep(2)
    live = []
    for i, s in enumerate(tcp):
        s.setblocking(False)
        try:
            d = s.recv(1)
            if d == b"":
                refused += 1
                s.close()
                continue
        except BlockingIOError:
            pass
        except OSError:
            refused += 1
            s.close()
            continue
        accepted += 1
        live.append((s, i % 2 == 0))  # even ones read, odd ones never do
    log("tcp: %d accepted, %d refused" % (accepted, refused))
    got = {}
    sent_udp = sent_tcp = oversized = 0
    mav = apm.MAVLink(None)
    while time.time() < end:
        for i, s in enumerate(udp):
            mav.srcSystem = 100 + i
            hb = apm.MAVLink_heartbeat_message(6, 8, 0, 0, 0, 3).pack(mav)
            try:
                s.sendto(hb, dest)
                sent_udp += 1
                if rng.random() < 0.02:
                    s.sendto(os.urandom(65507), dest)
                    oversized += 1
            except (BlockingIOError, OSError):
                pass
            try:
                while True:
                    d = s.recv(65536)
                    got[i] = got.get(i, 0) + len(d)
            except (BlockingIOError, OSError):
                pass
        for s, reads in live:
            try:
                s.send(rng.choice(frames) + (os.urandom(rng.randint(0, 40)) if rng.random() < 0.3 else b""))
                sent_tcp += 1
            except (BlockingIOError, OSError):
                pass
            if reads:
                try:
                    while s.recv(65536):
                        pass
                except (BlockingIOError, OSError):
                    pass
        time.sleep(0.2)
    log("udp: %d heartbeats and %d oversized datagrams from %d clients; %d clients received data" % (
        sent_udp, oversized, len(udp), len(got)))
    log("tcp: %d sends on %d accepted connections (half never read)" % (sent_tcp, len(live)))
    for s, _ in live:
        s.close()
    if accepted != args.tcp_limit:
        log("FAIL: the TCP server accepted %d clients, its limit is %d" % (accepted, args.tcp_limit))
        sys.exit(1)
    if refused != args.tcp_clients - args.tcp_limit:
        log("FAIL: %d refused, expected %d" % (refused, args.tcp_clients - args.tcp_limit))
        sys.exit(1)
    log("PASS crowd")


def endpoints(args):
    frames = valid_frames()
    end = time.time() + args.seconds
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udest = hostport(args.udp)
    n_udp = n_tcp = 0
    conns = []
    while time.time() < end:
        for _ in range(50):
            kind = rng.randrange(4)
            if kind == 0:
                d = os.urandom(rng.choice([1, 2, 9, 10, 11, 100, 280, 281, 1500, 65507]))
            elif kind == 1:
                d = mutate(frames)
            elif kind == 2:
                d = bytes([rng.choice([0xFD, 0xFE])]) * rng.randint(1, 2000)
            else:
                d = rng.choice(frames)[: rng.randint(1, 20)]
            try:
                u.sendto(d[:65507], udest)
                n_udp += 1
            except OSError:
                pass
        if len(conns) < 6:
            try:
                conns.append(socket.create_connection(hostport(args.tcp), timeout=2))
            except OSError:
                pass
        for c in list(conns):
            try:
                c.sendall(mutate(frames) if rng.random() < 0.7 else os.urandom(rng.randint(1, 4096)))
                n_tcp += 1
                if rng.random() < 0.05:
                    c.close()
                    conns.remove(c)
            except OSError:
                conns.remove(c)
        time.sleep(0.02)
    for c in conns:
        c.close()
    log("endpoints: %d datagrams to %s, %d TCP writes to %s" % (n_udp, args.udp, n_tcp, args.tcp))
    log("PASS endpoints")


def frame_body(body):
    return struct.pack(">I", len(body)) + body


def mesh(args):
    target = hostport(args.target)
    end = time.time() + args.seconds
    counts = {}
    idle = []

    def attempt(name, fn):
        try:
            s = socket.create_connection(target, timeout=3)
        except OSError:
            counts[name + "_connect_failed"] = counts.get(name + "_connect_failed", 0) + 1
            return
        try:
            s.settimeout(2)
            fn(s)
        except OSError:
            pass
        counts[name] = counts.get(name, 0) + 1
        if name != "idle":
            s.close()

    cases = [
        ("close", lambda s: None),
        ("random", lambda s: s.sendall(os.urandom(rng.randint(1, 65536)))),
        ("zero_length", lambda s: s.sendall(struct.pack(">I", 0) + os.urandom(64))),
        ("over_ceiling", lambda s: s.sendall(struct.pack(">I", (1 << 20) + 1) + os.urandom(1024))),
        ("max_u32", lambda s: s.sendall(b"\xff\xff\xff\xff")),
        ("bad_preamble", lambda s: s.sendall(frame_body(os.urandom(96 + rng.randint(0, 64))))),
        ("short_preamble", lambda s: s.sendall(frame_body(os.urandom(rng.randint(1, 95))))),
        ("drip", lambda s: [s.sendall(struct.pack(">I", 1 << 20) if i == 0 else os.urandom(512)) or time.sleep(0.05)
                            for i in range(20)]),
        ("many_frames", lambda s: s.sendall(b"".join(frame_body(os.urandom(rng.randint(1, 200))) for _ in range(500)))),
    ]
    while time.time() < end:
        name, fn = rng.choice(cases)
        attempt(name, fn)
        # A few connections that never send a preamble, held until the
        # bridge's preamble deadline closes them.
        if len(idle) < 2 and rng.random() < 0.1:
            try:
                idle.append((socket.create_connection(target, timeout=3), time.time()))
                counts["idle"] = counts.get("idle", 0) + 1
            except OSError:
                pass
        for s, t in list(idle):
            if time.time() - t > 15:
                s.close()
                idle.remove((s, t))
        time.sleep(0.05)
    for s, _ in idle:
        s.close()
    log("mesh: %s" % sorted(counts.items()))
    log("PASS mesh")


def sniff(args):
    """Copy the identity assertion a bridge sends when it dials, off the wire
    (needs root: an AF_PACKET socket on the interface)."""
    s = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.ntohs(3))
    s.bind((args.iface, 0))
    s.settimeout(1.0)
    dst_ip = socket.inet_aton(args.dst)
    flows = {}
    end = time.time() + args.seconds
    while time.time() < end:
        try:
            pkt = s.recv(65536)
        except socket.timeout:
            continue
        if len(pkt) < 34 or pkt[12:14] != b"\x08\x00":
            continue
        ip = pkt[14:]
        ihl = (ip[0] & 0x0F) * 4
        if ip[9] != 6 or ip[16:20] != dst_ip:
            continue
        tcp = ip[ihl:]
        sport, dport = struct.unpack(">HH", tcp[:4])
        if dport != args.dport:
            continue
        total = struct.unpack(">H", ip[2:4])[0]
        payload = tcp[(tcp[12] >> 4) * 4: total - ihl]
        if not payload:
            continue
        buf = flows.get(sport, b"") + payload
        flows[sport] = buf
        if len(buf) >= 4:
            n = struct.unpack(">I", buf[:4])[0]
            if 96 <= n <= 4096 and len(buf) >= 4 + n:
                with open(args.out, "wb") as f:
                    f.write(buf[4:4 + n])
                log("copied a %d-byte identity assertion off the wire (%s:%d to %s:%d)" % (
                    n, socket.inet_ntoa(ip[12:16]), sport, args.dst, dport))
                return
    log("FAIL: no identity assertion seen on %s within %.0f s" % (args.iface, args.seconds))
    sys.exit(1)


def listener_keeps_assertion(source):
    """Connect to a listening bridge and send nothing: it must send nothing."""
    s = socket.create_connection(source, timeout=5)
    s.settimeout(3)
    try:
        d = s.recv(4096)
    except socket.timeout:
        d = None
    s.close()
    return not d


def replay(args):
    target = hostport(args.target)
    if args.source:
        source = hostport(args.source)
        if listener_keeps_assertion(source):
            log("%s sent nothing to a dialer that proved nothing" % args.source)
        else:
            log("FAIL: %s sent bytes (its identity assertion) to a dialer that proved nothing" % args.source)
            sys.exit(1)
    with open(args.assertion_file, "rb") as f:
        assertion = f.read()
    log("presenting a copied %d-byte identity assertion to %s" % (len(assertion), args.target))
    end = time.time() + args.seconds
    held = []
    tries = 0
    while time.time() < end:
        try:
            s = socket.create_connection(target, timeout=3)
            s.sendall(frame_body(assertion))
            s.setblocking(False)
            held.append(s)
            tries += 1
        except OSError:
            pass
        # Keep the latest one open, reading and discarding what the bridge
        # sends (one at a time, so the per-address stream limit is not what
        # gets in the way).
        for c in list(held):
            try:
                while c.recv(65536):
                    pass
            except BlockingIOError:
                pass
            except OSError:
                held.remove(c)
        while len(held) > 1:
            held.pop(0).close()
        time.sleep(args.interval)
    for c in held:
        c.close()
    log("replay: presented it to %s %d times" % (args.target, tries))


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("crowd")
    c.add_argument("--udp", required=True)
    c.add_argument("--tcp", required=True)
    c.add_argument("--udp-clients", type=int, default=64)
    c.add_argument("--tcp-clients", type=int, default=40)
    c.add_argument("--tcp-limit", type=int, default=16)
    c.add_argument("--seconds", type=float, default=60)
    e = sub.add_parser("endpoints")
    e.add_argument("--udp", required=True)
    e.add_argument("--tcp", required=True)
    e.add_argument("--seconds", type=float, default=30)
    m = sub.add_parser("mesh")
    m.add_argument("--target", required=True)
    m.add_argument("--seconds", type=float, default=45)
    r = sub.add_parser("replay")
    r.add_argument("--source", help="a bridge's mesh.listen that must not hand out its assertion")
    r.add_argument("--assertion-file", required=True, help="the copied assertion (from sniff)")
    r.add_argument("--target", required=True, help="the bridge to present it to")
    r.add_argument("--seconds", type=float, default=40)
    r.add_argument("--interval", type=float, default=1.0)
    sn = sub.add_parser("sniff")
    sn.add_argument("--iface", required=True)
    sn.add_argument("--dst", required=True, help="the address the bridge dials")
    sn.add_argument("--dport", type=int, required=True)
    sn.add_argument("--out", required=True)
    sn.add_argument("--seconds", type=float, default=60)
    args = ap.parse_args()
    {"crowd": crowd, "endpoints": endpoints, "mesh": mesh, "replay": replay,
     "sniff": sniff}[args.cmd](args)


if __name__ == "__main__":
    main()
