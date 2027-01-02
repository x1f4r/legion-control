"""Both ends of the self-test's measurements. Runs on the machines of a network.

probe.py serve <port>...               answer on these ports, TCP and UDP, until killed
probe.py wait <host> <port>            until a TCP server answers, 10 seconds at most
probe.py wait-udp <host> <port>        until a UDP server answers what every QUIC server has to answer
probe.py connect <host> <port>         can a TCP connection be opened? And its round trip in ms
probe.py hold <host> <port> <seconds>  does the other side end a TCP connection within that time?
probe.py ask <host> <port>             does a UDP server answer? And the address it sees
probe.py tcp <up|down> <host> <port> <seconds> <skip> [connections]
probe.py udp <up|down> <host> <port> <Mbit/s> <packets> <payload> [ms]
                                       the sender stands still for so long on the way
probe.py punch <relay> <port> <other port> <name> <peer>
                                       try to reach the peer by UDP through the routers of both
probe.py tick <host> <port> <label>    send a UDP packet every 20 ms until killed
probe.py ticks <host> <port> <label>   when those arrived there, and from which address
probe.py beat <file>                   write the time into a file every 20 ms until killed
probe.py wake <times> <ms>             wake up so many times each second, and work for so long each time

All but `serve`, `tick`, `beat` and `wake` print one line of JSON. Times are those of the monotonic clock, which all
machines of a network share with the host.
"""

import contextlib
import json
import socket
import struct
import sys
import threading
import time
from concurrent import futures

# What the line counts of a packet beside its payload: Ethernet, IPv4, and UDP.
UDP_AROUND = 14 + 20 + 8
LABEL = 8
BUFFER = 8 * 1024 * 1024
# So many packets at once are well within the queue before any line, which holds 166 or more.
AT_ONCE = 50
SO_RCVBUFFORCE, SO_SNDBUFFORCE = 33, 32


def udp_socket():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for option, usual in ((SO_RCVBUFFORCE, socket.SO_RCVBUF), (SO_SNDBUFFORCE, socket.SO_SNDBUF)):
        try:
            sock.setsockopt(socket.SOL_SOCKET, option, BUFFER)
        except PermissionError:
            sock.setsockopt(socket.SOL_SOCKET, usual, BUFFER)
    return sock


def quic_question():
    """The first packet of a QUIC connection in a version that is there to be refused (RFC 9000, 15)."""
    return (b"\xc0\x1a\x2a\x3a\x4a" + b"\x08far-side" + b"\x08our-side").ljust(1200, b"\0")


def quic_versions(question):
    """The answer to it: the versions the server knows, with the two names exchanged (RFC 8999, 6)."""
    far = question[6 : 6 + question[5]]
    our = question[7 + len(far) :][: question[6 + len(far)]]
    return b"\x80\0\0\0\0" + bytes([len(our)]) + our + bytes([len(far)]) + far + b"\0\0\0\1"


def label_bytes(label):
    return label.encode().ljust(LABEL)[:LABEL]


def paced(packets, interval):
    """The number of each packet of a steady stream, once it is its turn.

    A program stands still for some milliseconds now and then. To send at once all that has become due
    would overflow a queue, which counts packets and not their bytes, and look like a line that loses them.
    So what is more than it may catch up with makes the rest of the stream later.
    """
    start = time.perf_counter()
    for number in range(packets):
        ahead = start + number * interval - time.perf_counter()
        if ahead > 0.0002:
            time.sleep(ahead)
        start += max(0, -ahead - AT_ONCE * interval)
        yield number


def send_paced(send, mbits, packets, payload, label, pause=0):
    """Send numbered packets at a steady rate, and stand still for some milliseconds after a third of them."""
    interval = (payload + UDP_AROUND) * 8 / (mbits * 1e6)
    filler = bytes(payload - LABEL - 4)
    head = label_bytes(label)
    for number in paced(packets, interval):
        if number == packets // 3:
            time.sleep(pause / 1000)
        with contextlib.suppress(OSError):
            send(head + number.to_bytes(4, "big") + filler)


class Counter:
    """What has arrived of a numbered series of packets."""

    def __init__(self):
        self.packets = self.bytes = 0
        self.first = self.last = 0.0

    def add(self, size):
        now = time.perf_counter()
        if not self.packets:
            self.first = now
        else:
            # The first packet starts the clock, so its bytes do not count for the rate.
            self.bytes += size + UDP_AROUND
        self.last = now
        self.packets += 1

    def result(self):
        seconds = self.last - self.first
        return {"received": self.packets, "mbits": self.bytes * 8 / seconds / 1e6 if seconds else 0}


def flood(sock, seconds):
    data = bytes(65536)
    end = time.monotonic() + seconds
    with contextlib.suppress(OSError):
        while time.monotonic() < end:
            sock.send(data)
        sock.shutdown(socket.SHUT_WR)


def swallow(sock, skip, seconds):
    """The rate at which a stream arrives between `skip` and `seconds` after it began."""
    data = bytearray(1 << 20)
    counted, first, begun, last = 0, None, None, None
    while size := sock.recv_into(data):
        now = time.perf_counter()
        first = first or now
        if now - first > seconds:
            break
        if begun is not None:
            counted, last = counted + size, now
        elif now - first >= skip:
            begun = now
    # 1448 bytes of each packet of 1514 on the line are content.
    return {"mbits": counted * 8 / (last - begun) / 1e6 * 1514 / 1448 if last else 0}


class Server:
    def __init__(self, ports):
        self.counters, self.callers, self.ticks, self.meeting = {}, {}, {}, {}
        self.changed = threading.Condition()
        for port in ports:
            udp = udp_socket()
            udp.bind(("0.0.0.0", port))
            tcp = socket.create_server(("0.0.0.0", port), backlog=64)
            threading.Thread(target=self.serve_udp, args=(udp,), daemon=True).start()
            threading.Thread(target=self.serve_tcp, args=(tcp, udp), daemon=True).start()

    def serve_udp(self, sock):
        while True:
            data, caller = sock.recvfrom(2048)
            label = data[:LABEL]
            if (counter := self.counters.get(label)) is not None:
                counter.add(len(data))
            elif data[:1] == b"\xc0":
                sock.sendto(quic_versions(data), caller)
            elif label == b"who-am-i":
                sock.sendto(f"{caller[0]}:{caller[1]}".encode(), caller)
            elif label == b"tick    ":
                name = data[LABEL:].decode()
                self.ticks.setdefault(name, []).append((time.monotonic(), caller[0]))
            elif label == b"call-me ":
                with self.changed:
                    self.callers[data[LABEL:].decode()] = caller
                    self.changed.notify_all()

    def serve_tcp(self, listener, udp):
        while True:
            sock, _ = listener.accept()
            threading.Thread(target=self.serve_caller, args=(sock, udp), daemon=True).start()

    def serve_caller(self, sock, udp):
        with sock, contextlib.suppress(OSError):
            lines = sock.makefile("r", encoding="utf-8")
            line = lines.readline()
            if line:
                sock.sendall((json.dumps(self.answer(json.loads(line), sock, lines, udp)) + "\n").encode())
                # To close while something is unread would take the answer back if it got lost on the way.
                sock.shutdown(socket.SHUT_WR)
                while sock.recv(65536):
                    pass

    def wait_for(self, table, key):
        with self.changed:
            self.changed.wait_for(lambda: key in table, timeout=20)
            return table.get(key)

    def answer(self, asked, sock, lines, udp):
        match asked["do"]:
            case "tcp-up":
                sock.sendall(b"go\n")
                return swallow(sock, asked["skip"], asked["seconds"])
            case "tcp-down":
                flood(sock, asked["seconds"])
                return None
            case "udp-up":
                label = label_bytes(asked["label"])
                counter = self.counters[label] = Counter()
                sock.sendall(b"go\n")
                lines.readline()
                del self.counters[label]
                return counter.result()
            case "udp-down":
                caller = self.wait_for(self.callers, asked["label"])
                if caller is None:
                    return {"error": "no packet from the caller"}
                send_paced(lambda data: udp.sendto(data, caller), asked["mbits"], asked["packets"], asked["payload"], asked["label"], asked["pause"])
                return {"sent": asked["packets"]}
            case "meet":
                with self.changed:
                    self.meeting[asked["name"]] = asked["seen"]
                    self.changed.notify_all()
                return self.wait_for(self.meeting, asked["peer"])
            case "ticks":
                return self.ticks.get(asked["label"], [])
        return {"error": "unknown request"}


def request(host, port, asked, timeout=60):
    sock = socket.create_connection((host, port), timeout=timeout)
    sock.sendall((json.dumps(asked) + "\n").encode())
    return sock, sock.makefile("r", encoding="utf-8")


def simple_request(host, port, asked):
    sock, lines = request(host, port, asked)
    with sock:
        return json.loads(lines.readline())


def wait(host, port):
    end = time.monotonic() + 10
    while time.monotonic() < end:
        try:
            socket.create_connection((host, int(port)), timeout=2).close()
            return {"answers": True}
        except OSError:
            time.sleep(0.05)
    sys.exit(f"probe: {host} does not answer on port {port}")


def wait_udp(host, port):
    sock = udp_socket()
    sock.connect((socket.gethostbyname(host), int(port)))
    sock.settimeout(0.25)
    end = time.monotonic() + 10
    while time.monotonic() < end:
        try:
            sock.send(quic_question())
            # Any answer will do, also one to an earlier question.
            return {"answers": bool(sock.recv(2048))}
        except TimeoutError:
            pass
        except OSError:
            # The port is closed as yet.
            time.sleep(0.05)
    sys.exit(f"probe: {host} does not answer on UDP port {port}")


def hold(host, port, seconds):
    with socket.create_connection((host, int(port)), timeout=5) as sock:
        print("connected", file=sys.stderr, flush=True)
        sock.settimeout(float(seconds))
        try:
            return {"ended": not sock.recv(1)}
        except TimeoutError:
            return {"ended": False}
        except OSError:
            return {"ended": True}


def connect(host, port):
    """Connect 20 times within a second. Looking up the name is no part of the round trip."""
    address, times = (socket.gethostbyname(host), int(port)), []
    for _ in range(20):
        with socket.socket() as sock:
            sock.settimeout(1.5)
            start = time.perf_counter()
            try:
                sock.connect(address)
            except OSError:
                break
            times.append((time.perf_counter() - start) * 1000)
        time.sleep(0.05)
    return {"open": bool(times), "rtt": sorted(times)[len(times) // 2] if times else None}


def who_am_i(sock, address, tries=8):
    """The address the server sees this socket at, or nothing if it cannot be asked."""
    sock.settimeout(0.3)
    for _ in range(tries):
        with contextlib.suppress(OSError):
            sock.sendto(b"who-am-i", address)
            while True:
                data, sender = sock.recvfrom(2048)
                if sender == address:
                    return data.decode()
    return None


def ask(host, port):
    return {"seen": who_am_i(udp_socket(), (socket.gethostbyname(host), int(port)))}


def tcp(direction, host, port, seconds, skip, connections=1):
    """The rate of all connections together, each of which sends as much as it can."""
    with futures.ThreadPoolExecutor(int(connections)) as pool:
        rates = list(pool.map(lambda _: one_tcp(direction, host, int(port), float(seconds), float(skip))["mbits"], range(int(connections))))
    return {"mbits": sum(rates)}


def one_tcp(direction, host, port, seconds, skip):
    sock, lines = request(host, port, {"do": f"tcp-{direction}", "seconds": seconds, "skip": skip})
    with sock:
        if direction == "down":
            return swallow(sock, skip, seconds)
        lines.readline()
        # The far side stops to count before this side stops to send.
        flood(sock, seconds + 1)
        answer = json.loads(lines.readline())
        # What is still to be sent would be in the way of the next measurement: throw it away.
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        return answer


def udp(direction, host, port, mbits, packets, payload, pause=0):
    mbits, packets, payload, pause = float(mbits), int(packets), int(payload), float(pause)
    address = (socket.gethostbyname(host), int(port))
    label = f"{time.monotonic_ns() % 10**8:08}"
    asked = {"do": f"udp-{direction}", "label": label, "mbits": mbits, "packets": packets, "payload": payload, "pause": pause}
    sock = udp_socket()
    control, lines = request(host, int(port), asked)
    with control, sock:
        if direction == "up":
            lines.readline()
            sock.connect(address)
            send_paced(sock.send, mbits, packets, payload, label, pause)
            time.sleep(1)
            control.sendall(b"stop\n")
            return json.loads(lines.readline()) | {"sent": packets}
        counter = Counter()
        sock.settimeout(0.3)
        head = label_bytes(label)
        end = time.monotonic() + 20
        while time.monotonic() < end and counter.packets < packets:
            try:
                data = sock.recv(2048)
                if data[:LABEL] == head:
                    counter.add(len(data))
            except TimeoutError:
                if counter.packets:
                    break
                sock.sendto(b"call-me " + label.encode(), address)
        return counter.result() | {"sent": packets}


def punch(relay, port, other_port, name, peer):
    relay_address = socket.gethostbyname(relay)
    sock = udp_socket()
    sock.bind(("0.0.0.0", 41414))
    seen = [who_am_i(sock, (relay_address, int(at))) for at in (port, other_port)]
    others = simple_request(relay, int(port), {"do": "meet", "name": name, "seen": seen, "peer": peer})
    targets = [(address, int(at)) for address, at in (other.split(":") for other in others if other)]
    heard = None
    sock.settimeout(0.05)
    end = time.monotonic() + 3
    while time.monotonic() < end:
        for target in targets:
            with contextlib.suppress(OSError):
                sock.sendto(b"hello from " + name.encode(), target)
        with contextlib.suppress(OSError):
            data, sender = sock.recvfrom(2048)
            if data == b"hello from " + peer.encode():
                heard = f"{sender[0]}:{sender[1]}"
    return {"seen": seen, "tried": others, "heard": heard, "relay": who_am_i(sock, (relay_address, int(port)))}


def tick(host, port, label):
    address = (socket.gethostbyname(host), int(port))
    sock = udp_socket()
    while True:
        # Between two networks there is no way to send; the next packet may find one.
        with contextlib.suppress(OSError):
            sock.sendto(b"tick    " + label.encode(), address)
        time.sleep(0.02)


def beat(path):
    with open(path, "w", encoding="ascii") as file:
        while True:
            print(time.monotonic(), file=file, flush=True)
            time.sleep(0.02)


def wake(times, work):
    """Two threads that take turns, beside a first one that never wakes up."""
    pause, work = 2 / float(times), float(work) / 1000
    start = time.monotonic()

    def turns(at):
        while True:
            time.sleep(max(0, at - time.monotonic()))
            at += pause
            end = time.thread_time() + work
            while time.thread_time() < end:
                pass

    for first in (start + pause, start + pause * 1.5):
        threading.Thread(target=turns, args=(first,), daemon=True).start()
    threading.Event().wait()


def main(command, *arguments):
    if command == "serve":
        Server([int(port) for port in arguments])
        threading.Event().wait()
    elif command in ("tick", "beat", "wake"):
        {"tick": tick, "beat": beat, "wake": wake}[command](*arguments)
    elif command == "ticks":
        host, port, label = arguments
        print(json.dumps(simple_request(host, int(port), {"do": "ticks", "label": label})))
    else:
        commands = {"wait": wait, "wait-udp": wait_udp, "hold": hold, "connect": connect, "ask": ask, "tcp": tcp, "udp": udp, "punch": punch}
        print(json.dumps(commands[command](*arguments)))


if __name__ == "__main__":
    main(*sys.argv[1:])
