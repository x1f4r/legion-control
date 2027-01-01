"""Tests of what needs no network: python3 -m unittest discover -s scripts/mesh-bench

The networks themselves are checked by selftest.py, which needs root.
"""

import json
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path[:0] = [str(HERE), str(HERE / "lib")]

import compare  # noqa: E402
import data  # noqa: E402
import measure  # noqa: E402
import probe  # noqa: E402
import report  # noqa: E402
import udp  # noqa: E402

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


class Probe(unittest.TestCase):
    def test_the_question_for_any_quic_server_has_the_form_all_versions_share(self):
        question = probe.quic_question()
        self.assertGreaterEqual(len(question), 1200, "a server need not answer a smaller one")
        self.assertEqual(question[0] & 0x80, 0x80, "a long header")
        self.assertEqual([byte & 0x0F for byte in question[1:5]], [0x0A] * 4, "a version no server has")
        self.assertEqual(probe.quic_versions(question)[:23], b"\x80\0\0\0\0\x08our-side\x08far-side")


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
            finally:
                server.kill()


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
        self.assertEqual(run(json.dumps(row("ssh-cold", metric="time"))), 2, "nothing in it has a budget")
        self.assertEqual(run(""), 2)
        self.assertEqual(run(None), 2)
        self.assertEqual(run("mesh-bench: failed\n"), 2)
        self.assertEqual(run('{"case": "mesh-call"}\n'), 2)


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
            ("mesh-back", "terminal", "move", 3000),
            ("mesh-back", "pipe", "move", 5000),
            ("mesh-copy", "tree", "lan", 700),
            ("mesh-copy", "tiny-out", "lan", 900_000),
        ):
            self.assertEqual(compare.limit(limits[case, metric], profile, profiles, []), most, f"{case} {metric}")
        for case, metric, profile, other, most in (
            ("mesh-udp", "down-lost", "loss", ("udp", "down-lost"), 105),
            ("mesh-udp", "up-delay-p99", "lan", ("udp", "up-delay-p99"), 110),
            ("mesh-copy", "big", "wan", ("tar", "big"), 102),
        ):
            budget = limits[case, metric]
            results = [row(other[0], profile, other[1], p50=100, p95=100, most=100)]
            self.assertAlmostEqual(compare.limit(budget, profile, profiles, results), most, msg=f"{case} {metric}")

    def test_the_profiles_are_those_of_the_design(self):
        profiles = {line.split()[0]: line.split()[1:] for line in PROFILES.splitlines() if line and not line.startswith("#")}
        self.assertLessEqual({"lan", "dsl", "far", "loss", "nat", "noudp", "move", "sleep"}, set(profiles))
        self.assertEqual(profiles["dsl"][:2], ["10", "100"])
        self.assertEqual(profiles["far"][1], "300")
        self.assertEqual(profiles["loss"][2], "2")
        self.assertEqual([profiles[name][4] for name in ("nat", "noudp", "move")], ["strict", "web", "move"])


if __name__ == "__main__":
    unittest.main()
