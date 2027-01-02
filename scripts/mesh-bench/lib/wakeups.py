"""How often programs wake up, and how much of a CPU they take. For the case `wakeups`.

wakeups.py [--proc DIR] [--seconds N] [--runs N] -- <programs> [<programs>...]

<programs> is the beginning of a command line, or several with commas between them: `tailscaled`, or
`legion guard,legion node run`. The first word is the name of the program without its folder. Each run
prints a row with three numbers for each group of programs, for report.py: how often a minute their
threads went to sleep and so had to be woken, how often a minute they were interrupted while they had
something to do, and the percent of one CPU they took.

It looks at every process once a second. What a thread does between the last look and its end is not
counted, nor is a process that is not there for any look. Every program named has to run at every look:
without one of them the figures of its group would be too good.
"""

import argparse
import contextlib
import os
import sys
import time


def words(proc, process):
    """The command line of a process, with the name of the program alone as the first word."""
    with open(f"{proc}/{process}/cmdline", "rb") as file:
        first, *rest = file.read().decode(errors="replace").split("\0")
    return [os.path.basename(first), *rest]


def is_one(command, program):
    return command[: len(program)] == program


def counters(proc, process):
    """The counters of a process now: {thread: (slept, interrupted)} and the ticks of its CPU time."""
    threads = {}
    for thread in os.listdir(f"{proc}/{process}/task"):
        with contextlib.suppress(OSError), open(f"{proc}/{process}/task/{thread}/status", encoding="utf-8", errors="replace") as file:
            counts = dict(line.split(":", 1) for line in file if "ctxt_switches" in line)
            threads[thread] = (int(counts["voluntary_ctxt_switches"]), int(counts["nonvoluntary_ctxt_switches"]))
    with open(f"{proc}/{process}/stat", encoding="utf-8", errors="replace") as file:
        # The name of the program, in brackets, can hold anything. This is from the third field on.
        fields = file.read().rpartition(")")[2].split()
    return threads, int(fields[11]) + int(fields[12])


class Group:
    """What the processes of one group have done since the first look."""

    def __init__(self, text):
        self.text = text
        self.programs = [program.split() for program in text.split(",") if program.strip()]
        if not self.programs:
            sys.exit(f"wakeups: '{text}' names no program")
        self.processes, self.missing, self.last, self.total = {}, [], {}, [0, 0, 0]

    def add(self, key, now, first):
        """Count on from the last look. Who was not there then began at zero, except at the first."""
        before = self.last.get(key, now if first else (0,) * len(now))
        if any(value < old for value, old in zip(now, before, strict=True)):
            # Another thread with the number of one that has ended.
            before = (0,) * len(now)
        self.last[key] = now
        return [value - old for value, old in zip(now, before, strict=True)]

    def look(self, proc, processes, first=False):
        found = {}
        for process, command in processes.items():
            if not any(is_one(command, program) for program in self.programs):
                continue
            try:
                threads, ticks = counters(proc, process)
            except OSError:
                continue
            found[process] = f"{process} {' '.join(command).strip()[:60]} ({len(threads)} threads)"
            for thread, counts in threads.items():
                slept, interrupted = self.add((process, thread), counts, first)
                self.total[0] += slept
                self.total[1] += interrupted
            self.total[2] += self.add((process,), (ticks,), first)[0]
        for process in found.keys() - self.processes.keys() if not first else ():
            print(f"wakeups: '{self.text}' has begun a process: {found[process]}", file=sys.stderr)
        for process in self.processes.keys() - found.keys():
            print(f"wakeups: a process of '{self.text}' has ended: {self.processes[process]}", file=sys.stderr)
        self.processes = found
        self.missing = [" ".join(program) for program in self.programs if not any(is_one(processes[process], program) for process in found)]

    def row(self, seconds):
        slept, interrupted, ticks = self.total
        cpu = ticks / os.sysconf("SC_CLK_TCK")
        return f"{slept * 60 / seconds:.3f} {interrupted * 60 / seconds:.3f} {100 * cpu / seconds:.4f}"


def running(proc):
    """The command line of every process but this one. Those of the kernel have none."""
    found, own = {}, os.readlink(f"{proc}/self")
    for process in os.listdir(proc):
        if process.isdigit() and process != own:
            with contextlib.suppress(OSError):
                found[process] = words(proc, process)
    return found


def watch(proc, texts, seconds):
    groups = [Group(text) for text in texts]
    processes, start = running(proc), time.monotonic()
    for group in groups:
        group.look(proc, processes, first=True)
        if group.missing:
            sys.exit(f"wakeups: no process runs '{group.missing[0]}'")
        print(f"wakeups: '{group.text}' is {'; '.join(group.processes.values())}", file=sys.stderr)
    now = start
    while now < start + seconds:
        time.sleep(min(1, start + seconds - now))
        processes, now = running(proc), time.monotonic()
        for group in groups:
            group.look(proc, processes)
            if group.missing:
                sys.exit(f"wakeups: no process runs '{group.missing[0]}' any more")
    return " ".join(group.row(now - start) for group in groups)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--proc", default="/proc")
    parser.add_argument("--seconds", type=float, default=600)
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("programs", nargs="+")
    options = parser.parse_args()
    for _ in range(options.runs):
        print(watch(options.proc, options.programs, options.seconds), flush=True)


if __name__ == "__main__":
    main()
