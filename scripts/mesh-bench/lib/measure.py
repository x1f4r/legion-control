"""The stopwatches of the cases. Each runs on a machine and prints one row of numbers for each run,
for report.py.

measure.py command [--runs N] [--warm N] [--gap MS] -- <command...>
    Time a command from its start to its end, as somebody at a prompt would. A row is the
    milliseconds, and the bytes this machine sent and received meanwhile. --warm runs come first and
    are not counted; --gap is the pause between two.

measure.py interrupt [--runs N] [--flood S] -- <command...>
    The command opens a shell on a terminal. Let that flood the terminal for some seconds, type
    Ctrl-C, and time how long the prompt takes. A row is the milliseconds. It is an error if the
    flood has ended by then, as the prompt takes no time on a terminal that is silent.

The bytes are those on the wire with their IP headers, acknowledgements and repeats, without the
frames of the Ethernet around them.
"""

import argparse
import fcntl
import math
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time

ETHERNET_HEADER = 14
PROMPT = b"PROMPT> "
# A flood goes on if something of it came in the last so many seconds. That is longer than any round trip,
# and the shortest flood lasts longer than what was on its way when it stopped.
SILENCE, SHORTEST_FLOOD = 0.5, 2


def wire_bytes(table="/proc/net/dev"):
    """What the network devices of this machine have sent and received so far."""
    sent = received = 0
    with open(table, encoding="ascii") as file:
        for line in file.readlines()[2:]:
            device, numbers = line.split(":", 1)
            if device.strip() == "lo":
                continue
            fields = [int(field) for field in numbers.split()]
            received += fields[0] - ETHERNET_HEADER * fields[1]
            sent += fields[8] - ETHERNET_HEADER * fields[9]
    return sent, received


def settled(quiet=0.05, limit=3.0):
    """The same, once nothing has come or gone for a moment."""
    end = time.monotonic() + limit
    now = wire_bytes()
    while time.monotonic() < end:
        before = now
        time.sleep(quiet)
        now = wire_bytes()
        if now == before:
            break
    return now


def time_command(options):
    for run in range(options.warm + options.runs):
        time.sleep(options.gap / 1000)
        sent, received = settled()
        start = time.perf_counter()
        result = subprocess.run(options.command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False)
        took = time.perf_counter() - start
        if result.returncode != 0:
            sys.exit(f"measure: run {run + 1} of {options.command} ended with {result.returncode}")
        sent_now, received_now = settled()
        if run >= options.warm:
            print(f"{took * 1000:.3f} {sent_now - sent} {received_now - received}", flush=True)


class Terminal:
    """A program on a terminal of its own, 80 by 24."""

    def __init__(self, command):
        self.process, self.terminal = pty.fork()
        if self.process == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            os.execvp(command[0], command)

    def type(self, text):
        os.write(self.terminal, text)

    def read(self, seconds):
        """What it prints next, or nothing if it stays silent."""
        if not select.select([self.terminal], [], [], max(0, seconds))[0]:
            return b""
        try:
            data = os.read(self.terminal, 65536)
        except OSError:
            data = b""
        if not data:
            sys.exit("measure: the shell on the terminal has ended")
        return data

    def until(self, text, seconds):
        """Read until this text comes; the bytes read, or stop the measurement."""
        end = time.monotonic() + seconds
        tail, count = b"", 0
        while time.monotonic() < end:
            data = self.read(end - time.monotonic())
            count += len(data)
            tail = (tail + data)[-len(text) - 65536 :]
            if text in tail:
                return count
        sys.exit(f"measure: {text!r} did not appear in {seconds} seconds, but {tail[-200:]!r}")

    def flooded(self, seconds):
        """Read for so long, and stop the measurement if nothing comes any more; the bytes read."""
        last, count = -math.inf, 0
        end = time.monotonic() + seconds
        while (left := end - time.monotonic()) > 0:
            if data := self.read(left):
                last, count = time.monotonic(), count + len(data)
        if last < end - SILENCE:
            sys.exit(f"measure: nothing came in the last {SILENCE} seconds before Ctrl-C, after {count} bytes in {seconds} seconds")
        return count

    def close(self):
        os.close(self.terminal)
        os.waitpid(self.process, 0)


def time_interrupt(options):
    for run in range(options.runs):
        shell = Terminal(options.command)
        shell.until(PROMPT, 30)
        shell.type(b"yes 'the quick brown fox jumps over it'\r")
        flood = shell.flooded(options.flood)
        start = time.perf_counter()
        shell.type(b"\x03")
        after = shell.until(PROMPT, 60)
        took = (time.perf_counter() - start) * 1000
        print(f"{took:.3f}", flush=True)
        rate = flood * 8 / options.flood / 1e6
        print(f"run {run + 1}: {took:.0f} ms, {after} bytes after Ctrl-C, {rate:.1f} Mbit/s before", file=sys.stderr)
        shell.type(b"exit\r")
        shell.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    kinds = parser.add_subparsers(required=True)
    command = kinds.add_parser("command")
    command.add_argument("--runs", type=int, default=20)
    command.add_argument("--warm", type=int, default=1)
    command.add_argument("--gap", type=float, default=0)
    command.set_defaults(measure=time_command)
    interrupt = kinds.add_parser("interrupt")
    interrupt.add_argument("--runs", type=int, default=10)
    interrupt.add_argument("--flood", type=float, default=6)
    interrupt.set_defaults(measure=time_interrupt)
    for kind in (command, interrupt):
        kind.add_argument("command", nargs="+")
    options = parser.parse_args()
    if options.measure is time_interrupt and options.flood < SHORTEST_FLOOD:
        interrupt.error(f"a flood takes at least {SHORTEST_FLOOD} seconds")
    options.measure(options)


if __name__ == "__main__":
    main()
