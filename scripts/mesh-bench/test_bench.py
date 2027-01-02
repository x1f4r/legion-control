"""Tests of what needs no network: python3 -m unittest discover -s scripts/mesh-bench

The networks themselves are checked by selftest.py, which needs root.
"""

import contextlib
import io
import json
import re
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import unittest.mock
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path[:0] = [str(HERE), str(HERE / "lib")]

import compare  # noqa: E402
import data  # noqa: E402
import measure  # noqa: E402
import probe  # noqa: E402
import report  # noqa: E402
import selftest  # noqa: E402
import udp  # noqa: E402
import wakeups  # noqa: E402

PROFILES = (HERE / "profiles.conf").read_text()
BUDGETS = json.loads((HERE / "budgets.json").read_text())


def row(case="mesh-call", profile="wan", metric="open", unit="ms", n=20, p50=30.0, p95=40.0, most=50.0):
    return {"case": case, "profile": profile, "metric": metric, "unit": unit, "n": n, "p50": p50, "p95": p95, "max": most}


class Report(unittest.TestCase):
    def test_a_percentile_is_a_value_that_was_measured(self):
        hundred = list(range(1, 101))
        self.assertEqual(report.percentile(hundred, 95), 95, "95 of 100 runs are not above it")
        self.assertEqual(report.percentile(hundred, 50), 50)
        self.assertEqual(report.percentile([1, 2, 3], 50), 2)
        self.assertEqual(report.percentile([1, 2, 3], 95), 3)
        self.assertEqual(report.percentile([7], 50), 7)

    def test_each_column_is_one_line(self):
        rows = "30.5 100 7\n10.25 300 7\n\n20 200 7\n"
        command = [sys.executable, str(HERE / "lib/report.py"), "ssh-cold", "wan", "time", "ms", "sent", "B", "received", "B"]
        lines = subprocess.run(command, input=rows, capture_output=True, text=True, check=True).stdout.splitlines()
        self.assertEqual(
            [json.loads(line) for line in lines],
            [
                row("ssh-cold", metric="time", n=3, p50=20, p95=30.5, most=30.5),
                row("ssh-cold", metric="sent", unit="B", n=3, p50=200, p95=300, most=300),
                row("ssh-cold", metric="received", unit="B", n=3, p50=7, p95=7, most=7),
            ],
        )
        self.assertEqual(list(json.loads(lines[0])), ["case", "profile", "metric", "unit", "n", "p50", "p95", "max"])

    def test_one_lost_packet_of_many_is_not_rounded_away(self):
        self.assertEqual(report.number(100 / 625_000), 0.00016)
        self.assertEqual([report.number(value) for value in (0.0, 2.00049, 306.61249, 7.0)], [0, 2, 306.612, 7])

    def test_it_refuses_a_case_that_measured_nothing_or_something_else(self):
        command = [sys.executable, str(HERE / "lib/report.py"), "ssh-cold", "wan", "time", "ms"]
        for rows in ("", "1 2\n", "nan\n", "many\n"):
            result = subprocess.run(command, input=rows, capture_output=True, text=True, check=False)
            self.assertNotEqual(result.returncode, 0, rows)
            self.assertEqual(result.stdout, "", rows)


class Measure(unittest.TestCase):
    def test_bytes_on_the_wire_are_without_ethernet_and_loopback(self):
        table = (
            "Inter-|   Receive                                                |  Transmit\n"
            " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n"
            "    lo:  999999     999    0    0    0     0          0         0   999999     999    0    0    0     0       0          0\n"
            "  eth0:    1140      10    0    0    0     0          0         0    15140      10    0    0    0     0       0          0\n"
            " wlan0:     114       1    0    0    0     0          0         0      214       1    0    0    0     0       0          0\n"
        )
        with tempfile.NamedTemporaryFile("w", suffix=".txt") as file:
            file.write(table)
            file.flush()
            self.assertEqual(measure.wire_bytes(file.name), (15200, 1100))

    def test_ctrl_c_counts_only_while_the_terminal_is_flooded(self):
        """A program that hangs, or is not there, leaves a terminal on which Ctrl-C is very fast."""
        shells = {
            "": (0, ""),
            'yes() { command yes "$1" | head -c 100000; sleep 1000; }': (1, "nothing came"),
            "yes() { sleep 1000; }": (1, "nothing came"),
            "yes() { :; }": (1, "nothing came"),
        }
        with tempfile.TemporaryDirectory() as directory:
            started = []
            for number, definition in enumerate(shells):
                file = Path(directory, str(number))
                file.write_text(f"PS1='PROMPT> '\n{definition}\n")
                command = [sys.executable, str(HERE / "lib/measure.py"), "interrupt", "--runs", "1", "--flood", "2", "--"]
                shell = ["bash", "--noprofile", "--rcfile", str(file), "-i"]
                started.append(subprocess.Popen([*command, *shell], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
            for process, (definition, (status, text)) in zip(started, shells.items(), strict=True):
                with self.subTest(definition):
                    rows, said = process.communicate(timeout=60)
                    self.assertEqual((process.returncode, len(rows.split())), (status, 1 - status), rows + said)
                    self.assertIn(text, said)

    def test_a_flood_lasts_longer_than_what_is_on_its_way(self):
        command = [sys.executable, str(HERE / "lib/measure.py"), "interrupt", "--flood", "0.5", "--", "bash"]
        result = subprocess.run(command, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=60, check=False)
        self.assertEqual((result.returncode, result.stdout), (2, ""))
        self.assertIn("at least 2 seconds", result.stderr)


class Clock:
    """The time for a program that sends, which goes on only when that sleeps or sends."""

    def __init__(self):
        self.now = 0.0

    def perf_counter(self):
        return self.now

    def monotonic_ns(self):
        return round(self.now * 1e9)

    def sleep(self, seconds):
        self.now += seconds


class Sending(unittest.TestCase):
    PACKETS, INTERVAL, SIZE = 5000, 20e-6, 60

    def sent(self, stream, pause):
        """When each packet was sent by a program that stands still for a moment in the middle."""
        clock, sent = Clock(), []

        def send(_):
            clock.sleep(5e-6 + (pause if len(sent) == self.PACKETS // 2 else 0))
            sent.append(clock.now)

        with unittest.mock.patch.object(probe, "time", clock), unittest.mock.patch.object(udp, "time", clock):
            stream(send)
        return sent

    def longest_queue(self, sent):
        """The most packets that wait before a line that takes twice as many as are sent."""
        each, free, most = self.INTERVAL / 2, 0.0, 0.0
        for at in sent:
            free = max(free, at) + each
            most = max(most, (free - at) / each)
        return most

    def test_who_was_held_up_does_not_overflow_the_queue_of_a_line(self):
        # It counts packets, so many small ones fill it in a moment.
        lines = [line.split() for line in PROFILES.splitlines() if line and not line.startswith("#")]
        room = min(1 + float(rate) * float(queue) * 1000 / 8 / 1514 for _, rate, _, _, queue, _ in lines)
        mbits = (self.SIZE + probe.UDP_AROUND) * 8 / self.INTERVAL / 1e6
        for name, stream in (
            ("the self-test", lambda send: probe.send_paced(send, mbits, self.PACKETS, self.SIZE, "label")),
            ("the case udp", lambda send: udp.send_stream(send, b"8 bytes ", self.PACKETS, self.INTERVAL, self.SIZE)),
        ):
            for pause in (0, 0.005, 0.02, 0.5):
                with self.subTest(name, pause=pause):
                    sent = self.sent(stream, pause)
                    self.assertEqual(len(sent), self.PACKETS)
                    self.assertLess(self.longest_queue(sent), room / 2)
                    self.assertAlmostEqual(sent[-1], self.PACKETS * self.INTERVAL + pause, delta=0.002)


class Probe(unittest.TestCase):
    def test_the_question_for_any_quic_server_has_the_form_all_versions_share(self):
        question = probe.quic_question()
        self.assertGreaterEqual(len(question), 1200, "a server need not answer a smaller one")
        self.assertEqual(question[0] & 0x80, 0x80, "a long header")
        self.assertEqual([byte & 0x0F for byte in question[1:5]], [0x0A] * 4, "a version no server has")
        self.assertEqual(probe.quic_versions(question)[:23], b"\x80\0\0\0\0\x08our-side\x08far-side")

    def test_the_round_trip_by_tcp_is_that_of_the_line(self):
        def slowly(look_up):
            def look_up_slowly(*arguments, **options):
                time.sleep(0.03)
                return look_up(*arguments, **options)

            return look_up_slowly

        with socket.create_server(("127.0.0.1", 0), backlog=50) as server:
            slow = {name: slowly(getattr(socket, name)) for name in ("getaddrinfo", "gethostbyname")}
            start = time.monotonic()
            with unittest.mock.patch.multiple(socket, **slow):
                found = probe.connect("localhost", server.getsockname()[1])
            took = time.monotonic() - start
        self.assertTrue(found["open"])
        self.assertLess(found["rtt"], 25, "without the time it takes to look up a name")
        self.assertGreater(took, 0.9, "one busy moment of this machine does not decide")


class Udp(unittest.TestCase):
    def test_what_is_lost_late_or_there_twice_is_counted_once(self):
        arrivals = udp.Arrivals()
        # Of ten packets 6 and 9 are lost, 2 and 3 come after 4, and 5 comes twice.
        for number, delay in ((0, 10), (1, 11), (4, 12), (2, 31), (3, 30), (5, 13), (5, 90), (7, 14), (8, 15)):
            arrivals.add(number, delay)
        self.assertEqual(arrivals.row(10), [20, 2, 13, 31])
        self.assertIsNone(udp.Arrivals().row(10), "nothing arrived, so there is nothing to say about the delay")

    def test_a_stream_goes_through_one_port_in_both_directions(self):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as free:
            free.bind(("127.0.0.1", 0))
            port = str(free.getsockname()[1])
        program = [sys.executable, "-I", str(HERE / "lib/udp.py")]
        client = [*program, "measure"]
        with subprocess.Popen([*program, "serve", port]) as server:
            try:
                waited = subprocess.run([sys.executable, "-I", str(HERE / "lib/probe.py"), "wait-udp", "127.0.0.1", port], capture_output=True, text=True, check=False)
                self.assertEqual(waited.returncode, 0, waited.stderr)
                for direction in ("down", "up"):
                    command = [*client, direction, "127.0.0.1", port, "--mbits", "2", "--seconds", "1", "--runs", "2"]
                    rows = subprocess.run(command, capture_output=True, text=True, check=True).stdout.splitlines()
                    self.assertEqual(len(rows), 2)
                    for line in rows:
                        lost, disordered, middle, most = map(float, line.split())
                        self.assertEqual((lost, disordered), (0, 0), direction)
                        self.assertTrue(0 < middle <= most < 1000, line)
                    # Nothing is lost or late of a stream that no program can send so fast, but it is not that stream.
                    command = [*client, direction, "127.0.0.1", port, "--mbits", "5000", "--size", "100", "--seconds", "0.01"]
                    result = subprocess.run(command, capture_output=True, text=True, check=False)
                    self.assertEqual((result.returncode, result.stdout), (1, ""), direction)
                    self.assertIn("times as long as 5000 Mbit/s take", result.stderr)
            finally:
                server.kill()


class Wakeups(unittest.TestCase):
    """With a /proc of files, as the numbers of a real one are never the same."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.proc = Path(directory.name)
        (self.proc / "self").symlink_to("1")
        self.process(1, "python3 -I wakeups.py", 5, {1: (5, 5)})

    def process(self, number, command, ticks, threads):
        place = self.proc / str(number)
        (place / "task").mkdir(parents=True, exist_ok=True)
        (place / "cmdline").write_bytes(b"".join(word.encode() + b"\0" for word in command.split()))
        (place / "stat").write_text(f"{number} (a) b (c) S 1 1 1 0 -1 0 0 0 0 0 {ticks - 1} 1 0 0 20 0 1 0 5\n")
        for old in (place / "task").iterdir():
            (old / "status").unlink()
            old.rmdir()
        for thread, (slept, interrupted) in threads.items():
            (place / "task" / str(thread)).mkdir()
            (place / "task" / str(thread) / "status").write_text(f"Name:\ta\nvoluntary_ctxt_switches:\t{slept}\nnonvoluntary_ctxt_switches:\t{interrupted}\n")

    def look(self, group, **options):
        with contextlib.redirect_stderr(io.StringIO()) as said:
            group.look(self.proc, wakeups.running(self.proc), **options)
        return said.getvalue()

    def test_all_threads_and_processes_of_a_group_count_from_the_first_look_on(self):
        group = wakeups.Group("legion guard, legion node run")
        self.process(10, "/usr/local/bin/legion guard", 100, {10: (1000, 10)})
        self.process(11, "legion node run --under-guard", 200, {11: (2000, 20), 12: (500, 5)})
        self.process(20, "legion term tower", 900, {20: (9000, 900)})
        self.process(21, "bash -c legion guard", 900, {21: (9000, 900)})
        self.look(group, first=True)
        self.assertEqual(sorted(group.processes), ["10", "11"])
        self.assertEqual(group.total, [0, 0, 0])
        # One thread has gone, and two have come, one of them with the old number.
        self.process(10, "/usr/local/bin/legion guard", 101, {10: (1001, 10)})
        self.process(11, "legion node run --under-guard", 203, {11: (2010, 21), 12: (7, 1), 13: (30, 2)})
        self.assertEqual(self.look(group), "")
        self.assertEqual(group.total, [1 + 10 + 7 + 30, 1 + 1 + 2, 4])
        # The guard starts another node.
        self.process(11, "true", 0, {})
        self.process(30, "legion node run --under-guard", 50, {30: (100, 1)})
        said = self.look(group)
        self.assertIn("begun a process: 30 legion node run", said)
        self.assertIn("ended: 11 legion node run", said)
        self.assertEqual(group.total, [48 + 100, 4 + 1, 4 + 50])
        ticks = wakeups.os.sysconf("SC_CLK_TCK")
        self.assertEqual(group.row(30), f"296.000 10.000 {100 * 54 / ticks / 30:.4f}")

    def watch(self, *texts, meanwhile=lambda: None):
        """Its row, or what it says when it gives up; `meanwhile` happens between its two looks."""
        with (
            contextlib.redirect_stderr(io.StringIO()),
            unittest.mock.patch.object(wakeups.time, "sleep", lambda _: meanwhile()),
            unittest.mock.patch.object(wakeups.time, "monotonic", iter(range(9)).__next__),
        ):
            try:
                return wakeups.watch(self.proc, texts, 1)
            except SystemExit as end:
                return end.code

    def test_every_program_of_a_group_has_to_run_all_the_time(self):
        both = "legion guard,legion node run"
        self.process(10, "/usr/local/bin/legion guard", 100, {10: (1000, 10)})
        self.assertEqual(self.watch(both), "wakeups: no process runs 'legion node run'")
        self.process(11, "legion node run", 200, {11: (2000, 20)})
        self.assertRegex(self.watch(both, "legion guard"), r"^\S+ \S+ \S+ \S+ \S+ \S+$")
        ends = lambda: self.process(11, "true", 0, {})  # noqa: E731
        self.assertEqual(self.watch(both, meanwhile=ends), "wakeups: no process runs 'legion node run' any more")

    def test_it_says_so_if_a_program_does_not_run(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaisesRegex(SystemExit, "no process runs 'tailscaled'"):
            wakeups.watch(self.proc, ["tailscaled"], 0)
        with self.assertRaisesRegex(SystemExit, "no process runs 'python3'"):
            wakeups.watch(self.proc, ["python3"], 0)  # It does not count itself.
        with self.assertRaisesRegex(SystemExit, "names no program"):
            wakeups.Group(" , ")


class Files(unittest.TestCase):
    def test_the_files_have_the_sizes_the_budgets_speak_of(self):
        with tempfile.TemporaryDirectory() as directory:
            data.main(directory, ["tiny", "tree"])
            tiny = [file.stat().st_size for file in Path(directory, "tiny").rglob("*") if file.is_file()]
            tree = [file.stat().st_size for file in Path(directory, "tree").rglob("*") if file.is_file()]
        self.assertEqual(len(tiny), 10_000)
        self.assertAlmostEqual(sum(tiny) / len(tiny), 155, delta=10)
        self.assertAlmostEqual(sum(tree) / 1e6, 24, delta=1)


class Compare(unittest.TestCase):
    rtts = compare.round_trips(PROFILES)

    def states(self, results, *budgets):
        return [state for state, _ in compare.compare(results, budgets, self.rtts)]

    def test_a_limit_counts_round_trips_of_the_profile(self):
        budget = {"case": "mesh-call", "profile": ["wan", "far"], "metric": "open", "unit": "ms", "stat": "p50", "round_trips": 1, "plus": 15, "why": ""}
        self.assertEqual(self.states([row(p50=36)], budget), ["ok", "not measured"], "21 + 15 is allowed")
        self.assertEqual(self.states([row(p50=36.1)], budget), ["MISS", "not measured"])
        self.assertEqual(self.states([row(profile="far", p50=315)], budget), ["not measured", "ok"])

    def test_every_result_has_to_meet_the_budget(self):
        budget = {"case": "mesh-call", "profile": "wan", "metric": "open", "unit": "ms", "stat": "p95", "max": 45, "why": ""}
        self.assertEqual(self.states([row(), row(p95=46)], budget), ["ok", "MISS"])

    def test_a_case_that_ran_without_the_metric_is_a_miss(self):
        budget = {"case": "mesh-call", "profile": "wan", "metric": "first", "unit": "ms", "stat": "p50", "max": 99, "why": ""}
        self.assertEqual(self.states([row()], budget), ["MISS"])

    def test_too_few_runs_and_another_unit_are_misses(self):
        budget = {"case": "mesh-call", "profile": "wan", "metric": "open", "unit": "ms", "stat": "p95", "max": 250, "runs": 100, "why": ""}
        self.assertEqual(self.states([row(n=99)], budget), ["MISS"])
        self.assertEqual(self.states([row(n=100)], budget), ["ok"])
        self.assertEqual(self.states([row(n=100, unit="s")], budget), ["MISS"])

    def test_a_budget_can_be_relative_to_another_case(self):
        budget = {"case": "mesh-copy", "profile": "wan", "metric": "big", "unit": "ms", "stat": "p50", "times": 1.02, "of": {"case": "tar", "metric": "big"}, "why": ""}
        ours = lambda p50: row("mesh-copy", metric="big", p50=p50)  # noqa: E731
        ssh = [row("tar", metric="big", p50=1000), row("tar", metric="big", p50=1100), row("tar", "dsl", "big", p50=1)]
        self.assertEqual(self.states([ours(1020), *ssh], budget), ["ok"])
        self.assertEqual(self.states([ours(1021), *ssh], budget), ["MISS"], "the best run through ssh counts, and only in this profile")
        self.assertEqual(self.states([ours(1020)], budget), ["not measured"])
        self.assertEqual(self.states([ours(1020), row("tar", metric="tiny")], budget), ["MISS"], "tar ran, but not as it has to")
        self.assertEqual(self.states([row("mesh-copy", metric="tiny-out")], budget), ["MISS"], "ours ran without it, whatever ssh did")

    def test_a_case_has_to_measure_what_it_is_compared_with_itself(self):
        budget = {"case": "mesh-exec", "profile": "dsl", "metric": "output", "unit": "ms", "stat": "p50", "times": 1.25, "of": {"case": "mesh-exec", "metric": "copy-down"}, "why": ""}
        ours = lambda metric, p50: row("mesh-exec", "dsl", metric, p50=p50)  # noqa: E731
        other_way = [ours("input", 100), ours("copy-up", 100)]
        self.assertEqual(self.states([ours("output", 125), ours("copy-down", 100), *other_way], budget), ["ok"])
        self.assertEqual(self.states(other_way, budget), ["MISS"], "neither of the two")
        self.assertEqual(self.states([ours("output", 90_000), *other_way], budget), ["MISS"], "nothing to hold it against")
        self.assertEqual(self.states([ours("copy-down", 100), *other_way], budget), ["MISS"])

    def test_and_allow_something_more_than_the_other(self):
        budget = {"case": "mesh-udp", "profile": "lan", "metric": "down-delay-p99", "unit": "ms", "stat": "max", "times": 1, "plus": 10, "of": {"case": "udp", "metric": "down-delay-p99"}, "why": ""}
        ours = lambda most: row("mesh-udp", "lan", "down-delay-p99", most=most)  # noqa: E731
        plain = row("udp", "lan", "down-delay-p99", most=1.2)
        self.assertEqual(self.states([ours(11.2), plain], budget), ["ok"])
        self.assertEqual(self.states([ours(11.3), plain], budget), ["MISS"])
        lost = {"case": "mesh-udp", "profile": "lan", "metric": "down-lost", "unit": "%", "stat": "max", "times": 1.05, "of": {"case": "udp", "metric": "down-lost"}, "why": ""}
        none = row("udp", "lan", "down-lost", "%", most=0)
        self.assertEqual(self.states([row("mesh-udp", "lan", "down-lost", "%", most=0), none], lost), ["ok"])
        self.assertEqual(self.states([row("mesh-udp", "lan", "down-lost", "%", most=0.00016), none], lost), ["MISS"], "one packet, where the line loses none")

    def test_the_exit_code_says_what_was_found(self):
        def run(text, *options):
            with tempfile.TemporaryDirectory() as directory:
                file = Path(directory, "results.jsonl")
                if text is not None:
                    file.write_text(text)
                command = [sys.executable, str(HERE / "compare.py"), str(file), str(HERE / "budgets.json"), *options]
                return subprocess.run(command, capture_output=True, text=True, check=False).returncode

        good = json.dumps(row()) + "\n" + json.dumps(row(metric="first", p50=113)) + "\n"
        self.assertEqual(run(good), 0)
        self.assertEqual(run(good, "--all"), 1, "most budgets were not measured")
        self.assertEqual(run(good + json.dumps(row(p50=37))), 1)
        one_way = "".join(json.dumps(row("mesh-exec", "dsl", metric, p50=100)) + "\n" for metric in ("input", "copy-up"))
        self.assertEqual(run(one_way), 1, "the output of programs was not measured")
        self.assertEqual(run(json.dumps(row("ssh-cold", metric="time"))), 2, "nothing in it has a budget")
        self.assertEqual(run(""), 2)
        self.assertEqual(run(None), 2)
        self.assertEqual(run("mesh-bench: failed\n"), 2)
        self.assertEqual(run('{"case": "mesh-call"}\n'), 2)


class Networks(unittest.TestCase):
    def test_down_is_done_when_the_next_one_begins_at_that_moment(self):
        # Taken, free, and taken again by somebody who has waited for that.
        play = """
            source "$1"
            calls=0
            held() { calls=$((calls + 1)); ((calls != 2)); }
            process_of() { return 1; }
            sweep() { :; }
            down lan
        """
        result = subprocess.run(["bash", "-c", play, "-", str(HERE / "net.sh")], capture_output=True, text=True, check=False)
        self.assertEqual((result.returncode, result.stderr), (0, ""))


    def test_the_processors_that_are_there_may_have_gaps_between_them(self):
        for text, wanted in (("0-3", "0 1 2 3"), ("0", "0"), ("0-1,4,62-65", "0 1 4 62 63 64 65")):
            play = 'source "$1"; numbers "$2"'
            result = subprocess.run(["bash", "-c", play, "-", str(HERE / "net.sh"), text], capture_output=True, text=True, check=False)
            self.assertEqual((result.stdout.split(), result.stderr), (wanted.split(), ""))


class SelfTest(unittest.TestCase):
    def test_what_was_there_for_a_moment_has_been_there(self):
        """A program that runs at one look may have ended, and the next one not begun, at another."""
        looks = iter([[], ["ssh"], []])
        self.assertEqual(selftest.wait_until(lambda: next(looks)), ["ssh"])


class Settings(unittest.TestCase):
    def test_every_budget_can_be_compared(self):
        profiles = compare.round_trips(PROFILES)
        seen = set()
        for budget in BUDGETS["budgets"]:
            name = f"{budget['case']} {budget['metric']}"
            self.assertNotIn(name, seen)
            seen.add(name)
            self.assertIn(budget["stat"], ("p50", "p95", "max"), name)
            self.assertTrue(budget["why"], name)
            for profile in budget["profile"] if isinstance(budget["profile"], list) else [budget["profile"]]:
                self.assertIn(profile, profiles, name)
                others = [row(budget["of"]["case"], profile, budget["of"]["metric"])] if "of" in budget else []
                self.assertGreater(compare.limit(budget, profile, profiles, others), 0, name)

    def test_the_budgets_are_those_of_the_design(self):
        profiles = compare.round_trips(PROFILES)
        limits = {(budget["case"], budget["metric"]): budget for budget in BUDGETS["budgets"]}
        for case, metric, profile, most in (
            ("mesh-call", "open", "far", 315),
            ("mesh-call", "first", "wan", 114),
            ("mesh-terminal", "echo", "wan", 23),
            ("mesh-terminal", "attach", "wan", 42),
            ("mesh-ctrl-c", "prompt", "dsl", 250),
            ("beside", "call-exec", "dsl", 150),
            ("beside", "call-copy", "far", 350),
            ("mesh-back", "terminal", "move", 3000),
            ("mesh-back", "pipe", "move", 5000),
            ("mesh-copy", "tree", "lan", 700),
            ("mesh-copy", "tiny-out", "lan", 900_000),
        ):
            self.assertEqual(compare.limit(limits[case, metric], profile, profiles, []), most, f"{case} {metric}")
        for case, metric, profile, other, most in (
            ("beside", "transfer", "dsl", ("beside", "transfer-alone"), 333),
            ("mesh-exec", "output", "far", ("mesh-exec", "copy-down"), 125),
            ("mesh-exec", "input", "dsl", ("mesh-exec", "copy-up"), 125),
            ("mesh-udp", "down-lost", "loss", ("udp", "down-lost"), 105),
            ("mesh-udp", "up-delay-p99", "lan", ("udp", "up-delay-p99"), 110),
            ("wakeups", "mesh-voluntary", "wan", ("wakeups", "tailscaled-voluntary"), 100),
            ("mesh-copy", "big", "wan", ("tar", "big"), 102),
        ):
            budget = limits[case, metric]
            results = [row(other[0], profile, other[1], p50=100, p95=100, most=100)]
            self.assertAlmostEqual(compare.limit(budget, profile, profiles, results), most, msg=f"{case} {metric}")

    def test_the_example_of_a_case_measures_the_call_the_budget_is_for(self):
        """sys.info alone takes 250 ms, and would miss it whatever the mesh does."""
        example = re.search(r'measure\.py" command .* -- (legion \S+ on=tower)', (HERE / "README.md").read_text())
        why = next(budget["why"] for budget in BUDGETS["budgets"] if (budget["case"], budget["metric"]) == ("mesh-call", "open"))
        self.assertEqual(example[1], "legion meta.version on=tower")
        self.assertIn(example[1], why)

    def test_the_profiles_are_those_of_the_design(self):
        profiles = {line.split()[0]: line.split()[1:] for line in PROFILES.splitlines() if line and not line.startswith("#")}
        self.assertLessEqual({"lan", "dsl", "far", "loss", "nat", "noudp", "move", "sleep"}, set(profiles))
        self.assertEqual(profiles["dsl"][:2], ["10", "100"])
        self.assertEqual(profiles["far"][1], "300")
        self.assertEqual(profiles["loss"][2], "2")
        self.assertEqual([profiles[name][4] for name in ("nat", "noudp", "move")], ["strict", "web", "move"])


if __name__ == "__main__":
    unittest.main()
