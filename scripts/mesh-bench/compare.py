#!/usr/bin/env python3
"""Hold the results of run.sh against the budgets.

    compare.py <results> [budgets.json] [--all]

Results are the lines run.sh printed, from as many runs as you like: each has to meet the budget. A
case that was measured must have every metric the budgets name, also as what another is compared with.
A budget is listed, and is a miss only with --all, if its case, or the one it is compared with, was not
measured in that profile.

It ends with 0 when every budget that applies is met, 1 on a miss, and 2 when the files cannot be
read or hold nothing that could be compared.
"""

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
KEYS = {"case": str, "profile": str, "metric": str, "unit": str, "n": int, "p50": (int, float), "p95": (int, float), "max": (int, float)}


class Unusable(Exception):
    """Files that cannot be compared at all."""


def round_trips(text):
    """The round trip of each profile in milliseconds, from profiles.conf."""
    lines = (line.split() for line in text.splitlines() if line.strip() and not line.startswith("#"))
    return {fields[0]: float(fields[2]) for fields in lines}


def read_results(text):
    results = []
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except ValueError as error:
            raise Unusable(f"line {number} of the results is not JSON: {error}") from error
        if not isinstance(row, dict) or any(not isinstance(row.get(key), kind) for key, kind in KEYS.items()):
            raise Unusable(f"line {number} of the results is not a measurement: {line}")
        results.append(row)
    return results


def limit(budget, profile, rtts, results):
    """The most a budget allows in a profile, or nothing if what it compares with was not measured."""
    if "of" in budget:
        others = [row[budget["stat"]] for row in matching(results, budget["of"]["case"], profile, budget["of"]["metric"])]
        # The best of several runs is what has to be reached.
        return min(others) * budget["times"] + budget.get("plus", 0) if others else None
    return budget.get("max", 0) + budget.get("round_trips", 0) * rtts[profile] + budget.get("plus", 0)


def matching(results, case, profile, metric):
    return [row for row in results if (row["case"], row["profile"], row["metric"]) == (case, profile, metric)]


def compare(results, budgets, rtts):
    """One (state, text) for each budget and profile; the state is ok, MISS or not measured."""
    measured = {(row["case"], row["profile"]) for row in results}
    for budget in budgets:
        profiles = budget["profile"] if isinstance(budget["profile"], list) else [budget["profile"]]
        for profile in profiles:
            name = f"{budget['case']} {profile} {budget['metric']}"
            if (budget["case"], profile) not in measured:
                yield "not measured", f"{name}: {budget['why']}"
                continue
            rows = matching(results, budget["case"], profile, budget["metric"])
            if not rows:
                yield "MISS", f"{name}: the case ran, but did not measure this"
                continue
            most = limit(budget, profile, rtts, results)
            if most is None:
                other = budget["of"]["case"]
                state = "MISS" if (other, profile) in measured else "not measured"
                yield state, f"{name}: there is no {other} {profile} {budget['of']['metric']} to compare with"
                continue
            for row in rows:
                found, unit = row[budget["stat"]], budget["unit"]
                text = f"{name}: {budget['stat']} {found:g} {row['unit']}, at most {most:g} {unit} ({budget['why']})"
                if row["unit"] != unit:
                    yield "MISS", f"{text}: another unit"
                elif row["n"] < budget.get("runs", 1):
                    yield "MISS", f"{text}: only {row['n']} runs, and it takes {budget['runs']}"
                else:
                    yield ("ok" if found <= most else "MISS"), text


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("results", type=Path)
    parser.add_argument("budgets", type=Path, nargs="?", default=HERE / "budgets.json")
    parser.add_argument("--all", action="store_true", help="a budget that was not measured is a miss")
    options = parser.parse_args()
    try:
        results = read_results(options.results.read_text())
        budgets = json.loads(options.budgets.read_text())["budgets"]
        rtts = round_trips((HERE / "profiles.conf").read_text())
        lines = list(compare(results, budgets, rtts))
    except (OSError, ValueError, KeyError, Unusable) as error:
        print(f"compare.py: {type(error).__name__}: {error}", file=sys.stderr)
        return 2
    for state, text in lines:
        print(f"{state:12}  {text}")
    states = [state for state, _ in lines]
    print(f"{states.count('ok')} met, {states.count('MISS')} missed, {states.count('not measured')} not measured")
    if "MISS" in states or (options.all and "not measured" in states):
        return 1
    if "ok" not in states:
        print("compare.py: none of these results has a budget", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
