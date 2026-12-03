#!/usr/bin/env python3
"""Measure UDP NAT port allocation without changing the network.

Modes:

  server  Echo the source address the OS sees. Run this on a host with a public
          IP (the VPS that runs hbbs) so the client can query several
          destinations from one local socket.

              python3 nat_probe.py server --ports 40000,40001

  alloc   Open local sockets and ask each destination which public source port
          it sees. Reports per-socket stability, mapping differences between
          destinations, and how consecutive sockets are allocated.

              python3 nat_probe.py alloc --hbbs www.example.com:21116
              python3 nat_probe.py alloc --echo 1.2.3.4:40000,1.2.3.4:40001

The --hbbs destination speaks the RustDesk TestNatRequest/Response protocol, so
an existing hbbs can be used without any change. --echo destinations must be a
`server` mode instance.

No external dependencies.
"""

import argparse
import socket
import sys
import time

SPRAY_PORTS = 4096
PORT_SPACE = 65536


def varint(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def testnat_request(serial: int) -> bytes:
    nested = b"\x08" + varint(serial)
    return b"\xa2\x01" + varint(len(nested)) + nested


def _read_varint(buf: bytes, i: int):
    value = 0
    shift = 0
    while True:
        b = buf[i]
        i += 1
        value |= (b & 0x7F) << shift
        shift += 7
        if not b & 0x80:
            return value, i


def testnat_response_port(data: bytes):
    i = 0
    while i < len(data):
        tag, i = _read_varint(data, i)
        wt, field = tag & 7, tag >> 3
        if wt == 2:
            length, i = _read_varint(data, i)
            value = data[i : i + length]
            i += length
            if field == 21:
                j = 0
                while j < len(value):
                    tag2, j = _read_varint(value, j)
                    if tag2 & 7 == 0:
                        port, j = _read_varint(value, j)
                        if tag2 >> 3 == 1:
                            return port
        elif wt == 0:
            _, i = _read_varint(data, i)
        else:
            return None
    return None


def parse_echo(data: bytes):
    try:
        parts = data.decode("ascii", "replace").split()
    except Exception:
        return None
    if len(parts) >= 2 and parts[0] == "ECHO":
        try:
            return int(parts[2] if len(parts) >= 3 else parts[1]), parts
        except ValueError:
            return None
    return None


def ask(sock, dest, serial, timeout):
    """Return (ip, port) as seen by `dest`, or None."""
    host, port, proto = dest
    payload = (
        testnat_request(serial)
        if proto == "hbbs"
        else ("NATPROBE %d" % serial).encode()
    )
    try:
        sock.sendto(payload, (host, port))
    except OSError:
        return None
    end = time.time() + timeout
    while time.time() < end:
        sock.settimeout(max(0.001, end - time.time()))
        try:
            data, addr = sock.recvfrom(2048)
        except (socket.timeout, OSError):
            return None
        if proto == "hbbs":
            mapped = testnat_response_port(data)
            if mapped:
                return (addr[0], mapped)
        else:
            parsed = parse_echo(data)
            if parsed and parsed[0]:
                return (addr[0], parsed[0])
    return None


def resolve(host):
    return socket.gethostbyname(host)


def bind_interface(sock, name):
    """Keep traffic off a TUN/VPN default route.

    IP_BOUND_IF is macOS; SO_BINDTODEVICE is Linux and needs CAP_NET_RAW.
    """
    if not name:
        return
    if sys.platform == "darwin":
        sock.setsockopt(socket.IPPROTO_IP, 25, socket.if_nametoindex(name))
    else:
        sock.setsockopt(socket.SOL_SOCKET, 25, name.encode() + b"\0")


def make_dests(args):
    out = []
    if args.hbbs:
        for item in args.hbbs.split(","):
            host, port = item.rsplit(":", 1)
            ip = resolve(host)
            if not args.bind_if and ip.startswith("198.18."):
                print(
                    "WARNING: %s resolves to fake-ip %s (a TUN proxy is intercepting "
                    "traffic); pass --bind-if en0 to measure the real uplink" % (host, ip),
                    file=sys.stderr,
                )
            out.append((ip, int(port), "hbbs"))
    if args.echo:
        for item in args.echo.split(","):
            host, port = item.rsplit(":", 1)
            out.append((resolve(host), int(port), "echo"))
    return out


def run_server(args):
    ports = [int(p) for p in args.ports.split(",")]
    socks = []
    for port in ports:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((args.bind, port))
        socks.append(s)
    print("listening:", ", ".join("%s:%d" % (args.bind, p) for p in ports), flush=True)
    while True:
        import select

        ready, _, _ = select.select(socks, [], [])
        for s in ready:
            data, addr = s.recvfrom(2048)
            reply = ("ECHO %s %d %s" % (addr[0], addr[1], data.decode("ascii", "replace"))).encode()
            try:
                s.sendto(reply, addr)
            except OSError:
                pass
            print("from %s:%d port=%d" % (addr[0], addr[1], s.getsockname()[1]), flush=True)


def run_alloc(args):
    dests = make_dests(args)
    if not dests:
        sys.exit("give at least one of --hbbs / --echo")
    print("destinations:", ", ".join("%s:%d(%s)" % d for d in dests))
    sockets = []
    for _ in range(args.sockets):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("0.0.0.0", 0))
        bind_interface(s, args.bind_if)
        sockets.append(s)
    if args.bind_if:
        print("egress interface:", args.bind_if)

    passes = []
    for p in range(args.rounds):
        if p and args.gap:
            time.sleep(args.gap)
        rows = []
        for idx, s in enumerate(sockets):
            row = {"local": s.getsockname()[1], "seen": []}
            for dest in dests:
                row["seen"].append(ask(s, dest, 100000 * p + idx + 1, args.timeout))
            rows.append(row)
        passes.append(rows)
        print("pass %d done" % p, flush=True)

    # Stability of one socket's mapping for the same destination.
    stable = unstable = missing = 0
    for i in range(args.sockets):
        for d in range(len(dests)):
            vals = [passes[p][i]["seen"][d] for p in range(args.rounds)]
            if any(v is None for v in vals):
                missing += 1
            elif all(v[1] == vals[0][1] for v in vals):
                stable += 1
            else:
                unstable += 1
    print("\n== stability (same socket, same destination, %d passes) ==" % args.rounds)
    print("stable=%d unstable=%d missing=%d" % (stable, unstable, missing))

    # Endpoint dependence: one socket, several destinations.
    if len(dests) > 1:
        print("\n== mapping per destination (same socket) ==")
        deltas = []
        for i in range(min(args.sockets, 16)):
            vals = [passes[0][i]["seen"][d] for d in range(len(dests))]
            ports = [v[1] if v else None for v in vals]
            print("local=%-5d %s" % (passes[0][i]["local"], ports))
            if all(p is not None for p in ports):
                deltas.extend(abs(ports[j + 1] - ports[j]) for j in range(len(ports) - 1))
        if deltas:
            print(
                "abs delta across destinations: min=%d max=%d avg=%.1f"
                % (min(deltas), max(deltas), sum(deltas) / len(deltas))
            )

    # Allocation across consecutive sockets, first destination only.
    print("\n== allocation across sockets (dest 0) ==")
    mapped = [passes[0][i]["seen"][0] for i in range(args.sockets)]
    ports = [m[1] for m in mapped if m]
    locals_ = [passes[0][i]["local"] for i in range(args.sockets)]
    print("local :", locals_[:32], "..." if len(locals_) > 32 else "")
    print("mapped:", ports[:32], "..." if len(ports) > 32 else "")
    if ports:
        unique = len(set(ports))
        adjacent_one = sum(1 for a, b in zip(ports, ports[1:]) if abs(a - b) == 1)
        small = sum(1 for a, b in zip(ports, ports[1:]) if abs(a - b) <= 16)
        print(
            "mapped=%d unique=%d range=%d..%d adjacent|delta|==1:%d <=16:%d"
            % (len(ports), unique, min(ports), max(ports), adjacent_one, small)
        )
        if len(ports) >= 2:
            print("sampled adjacent deltas:", [b - a for a, b in zip(ports, ports[1:])][:24])
        p_hit = 1 - (1 - SPRAY_PORTS / PORT_SPACE) ** len(ports)
        print(
            "birthday estimate: %d live mappings vs %d sprayed ports -> %.1f%% hit"
            % (len(ports), SPRAY_PORTS, p_hit * 100)
        )

    for s in sockets:
        s.close()


def main():
    ap = argparse.ArgumentParser(description="UDP NAT allocation probe")
    sub = ap.add_subparsers(dest="mode")

    srv = sub.add_parser("server", help="echo observed source address")
    srv.add_argument("--bind", default="0.0.0.0")
    srv.add_argument("--ports", required=True)
    srv.set_defaults(func=run_server)

    alloc = sub.add_parser("alloc", help="measure mapping allocation")
    alloc.add_argument("--hbbs", help="host:port[,host:port] RustDesk TestNat endpoint")
    alloc.add_argument("--echo", help="host:port[,host:port] nat_probe server endpoints")
    alloc.add_argument("--sockets", type=int, default=64)
    alloc.add_argument("--rounds", type=int, default=2)
    alloc.add_argument("--gap", type=float, default=0, help="seconds between passes")
    alloc.add_argument("--timeout", type=float, default=1.5)
    alloc.add_argument(
        "--bind-if",
        default="",
        help="force egress via this interface (e.g. en0) to bypass a TUN proxy",
    )
    alloc.set_defaults(func=run_alloc)

    args = ap.parse_args()
    if not args.mode:
        ap.error("choose a mode: server or alloc")
    args.func(args)


if __name__ == "__main__":
    main()
