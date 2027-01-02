"""A steady stream of UDP packets, and how it arrives. For the case `udp`, and for a case that sends
the same stream through the mesh.

udp.py serve <port>
    Send a stream to whoever asks for one, and count those that others send, until killed.
udp.py measure <up|down> <host> <port> [--mbits N] [--seconds N] [--size BYTES] [--runs N]
    Send a stream to such a server or ask it for one. Each run prints a row with four numbers for
    report.py: the percent of the packets that were lost, how many came after one that was sent
    later, and the median and the 99th percentile of the delay in milliseconds. If the sender needed
    a tenth longer for the stream than it should, this fails: a slower one is easier to carry.

All of it goes through that one port, so it can be a forwarded one. The delay is from just before a
packet is sent to when a program has it, by the clock that all machines of a network share. The rate
is that of the content, without the headers.
"""

import argparse
import array
import json
import math
import os
import socket
import struct
import sys
import threading
import time

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from probe import paced, quic_versions, udp_socket  # noqa: E402
from report import percentile  # noqa: E402

# A packet of the stream: what it is, which stream, its number, and when it was sent in ns.
PACKET = struct.Struct("!4s8sIq")
DATA, ASK, END, RESULT = b"data", b"ask ", b"end ", b"got "
# Seconds until a question is asked again, and for the last packets of a stream to come.
AGAIN, PATIENCE = 0.3, 5


class Arrivals:
    """What has arrived of a stream."""

    def __init__(self):
        self.seen, self.highest, self.disordered = set(), -1, 0
        self.delays = array.array("d")
        self.first = self.last = None

    def add(self, number, delay):
        if number in self.seen:
            return
        self.seen.add(number)
        self.delays.append(delay)
        if number < self.highest:
            self.disordered += 1
        self.highest = max(self.highest, number)

    def take(self, packet):
        """Count a packet of the stream; the number it has."""
        _, _, number, sent = PACKET.unpack_from(packet)
        if number > self.highest:
            self.first, self.last = self.first or (number, sent), (number, sent)
        self.add(number, (time.monotonic_ns() - sent) / 1e6)
        return number

    def slower(self, interval):
        """How many times as long as it should the sender has needed, from the first packet here to the last."""
        (first, began), (last, ended) = self.first, self.last
        return (ended - began) / 1e9 / ((last - first) * interval) if last > first else 1

    def row(self, packets):
        if not self.seen:
            return None
        ordered = sorted(self.delays)
        return [100 * (packets - len(self.seen)) / packets, self.disordered, percentile(ordered, 50), percentile(ordered, 99)]


def result(arrivals, packets, interval):
    """The row of a stream and how much slower it was sent than it should be, or nothing if none of it came."""
    return arrivals and [arrivals.row(packets), arrivals.slower(interval)]


def send_stream(send, stream, packets, interval, size):
    filler = bytes(size - PACKET.size)
    for number in paced(packets, interval):
        try:
            send(PACKET.pack(DATA, stream, number, time.monotonic_ns()) + filler)
        except OSError:
            # No way out at the moment: this packet is lost.
            continue


def serve(port):
    sock = udp_socket()
    sock.bind(("0.0.0.0", port))
    arrivals, sending = {}, set()
    while True:
        packet, caller = sock.recvfrom(65536)
        kind, stream = packet[:4], packet[4:12]
        if kind == DATA:
            arrivals.setdefault(stream, Arrivals()).take(packet)
        elif kind == ASK and stream not in sending:
            sending.add(stream)
            asked = json.loads(packet[12:])
            threading.Thread(target=send_stream, args=(lambda data, to=caller: sock.sendto(data, to), stream, *asked), daemon=True).start()
        elif kind == END:
            sock.sendto(RESULT + stream + json.dumps(result(arrivals.get(stream), *json.loads(packet[12:]))).encode(), caller)
        elif packet[:1] == b"\xc0":
            # Whoever waits for this server asks as if it spoke QUIC.
            sock.sendto(quic_versions(packet), caller)


def receive(sock, stream, kind, seconds):
    """The next packet of this kind, or nothing."""
    end = time.monotonic() + seconds
    while (left := end - time.monotonic()) > 0:
        sock.settimeout(left)
        try:
            packet = sock.recv(65536)
        except OSError:
            # Nothing came in time, or the port is closed for now.
            time.sleep(min(0.01, max(0, left)))
            continue
        if packet[:4] == kind and packet[4:12] == stream:
            return packet
    return None


def ask(sock, question, stream, kind):
    """Ask until there is an answer of this kind."""
    for _ in range(round(20 / AGAIN)):
        try:
            sock.send(question)
        except OSError:
            time.sleep(AGAIN)
        if packet := receive(sock, stream, kind, AGAIN):
            return packet
    return None


def measure_down(sock, stream, packets, interval, size):
    arrivals = Arrivals()
    packet = ask(sock, ASK + stream + json.dumps([packets, interval, size]).encode(), stream, DATA)
    if not packet:
        return None
    end = time.monotonic() + packets * interval + PATIENCE
    # What this program needs for a packet delays the next one, if that is there already. So the kernel
    # watches the time from here on, and hands over only the head.
    sock.settimeout(None)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVTIMEO, struct.pack("@ll", 1, 0))
    head, ours = PACKET.size, DATA + stream
    while True:
        if packet and packet.startswith(ours):
            if arrivals.take(packet) == packets - 1:
                # The last one. Some that were sent before it may still come.
                end = min(end, time.monotonic() + 1)
        elif time.monotonic() > end:
            return result(arrivals, packets, interval)
        try:
            packet = sock.recv(head)
        except BlockingIOError:
            # Nothing came for a second.
            packet = None
        except OSError:
            # The port is closed for now.
            packet = None
            time.sleep(0.01)


def measure_up(sock, stream, packets, interval, size):
    send_stream(sock.send, stream, packets, interval, size)
    time.sleep(1)
    packet = ask(sock, END + stream + json.dumps([packets, interval]).encode(), stream, RESULT)
    return json.loads(packet[12:]) if packet else None


def measure(options):
    if options.size < PACKET.size:
        sys.exit(f"udp: a packet has at least {PACKET.size} bytes")
    interval = options.size * 8 / (options.mbits * 1e6)
    packets = math.ceil(options.seconds / interval)
    for run in range(options.runs):
        sock = udp_socket()
        sock.connect((socket.gethostbyname(options.host), options.port))
        stream = os.urandom(8)
        with sock:
            found = {"up": measure_up, "down": measure_down}[options.direction](sock, stream, packets, interval, options.size)
        if found is None:
            sys.exit(f"udp: nothing of run {run + 1} arrived")
        row, slower = found
        if slower > 1.1:
            sys.exit(f"udp: to send run {run + 1} took {slower:.2f} times as long as {options.mbits:g} Mbit/s take, so this machine is too slow or too busy")
        print(*row, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(required=True)
    server = commands.add_parser("serve")
    server.add_argument("port", type=int)
    server.set_defaults(run=lambda options: serve(options.port))
    client = commands.add_parser("measure")
    client.add_argument("direction", choices=("up", "down"))
    client.add_argument("host")
    client.add_argument("port", type=int)
    client.add_argument("--mbits", type=float, default=20)
    client.add_argument("--seconds", type=float, default=300)
    client.add_argument("--size", type=int, default=1200)
    client.add_argument("--runs", type=int, default=1)
    client.set_defaults(run=measure)
    options = parser.parse_args()
    options.run(options)


if __name__ == "__main__":
    main()
