"""Turn measured values into the lines run.sh prints.

report.py <case> <profile> <metric> <unit> [<metric> <unit> ...]

Reads rows with one number for each metric and writes one line of JSON for each metric.
"""

import json
import math
import sys


def percentile(ordered, percent):
    """The smallest value that at least this percentage of the sorted values does not exceed.

    So "p95 at most 250" says the same as "at most 250 in 95 of 100 runs".
    """
    return ordered[max(0, math.ceil(len(ordered) * percent / 100) - 1)]


def number(value):
    """Three places after the point, and small ones with three digits: one lost packet of a million shows."""
    value = round(value, 3) if abs(value) >= 1 else float(f"{value:.3g}")
    return int(value) if value == int(value) else value


def measurement(case, profile, metric, unit, values):
    ordered = sorted(values)
    return {
        "case": case,
        "profile": profile,
        "metric": metric,
        "unit": unit,
        "n": len(ordered),
        "p50": number(percentile(ordered, 50)),
        "p95": number(percentile(ordered, 95)),
        "max": number(ordered[-1]),
    }


def main(arguments, rows):
    case, profile, *names = arguments
    metrics = list(zip(names[::2], names[1::2], strict=True))
    values = [[float(part) for part in row.split()] for row in rows if row.strip()]
    if not values:
        sys.exit(f"report: nothing was measured for {names}")
    for row in values:
        if len(row) != len(metrics) or not all(map(math.isfinite, row)):
            sys.exit(f"report: expected {len(metrics)} numbers for {names}, got {row}")
    for (metric, unit), column in zip(metrics, zip(*values), strict=True):
        print(json.dumps(measurement(case, profile, metric, unit, column)), flush=True)


if __name__ == "__main__":
    main(sys.argv[1:], sys.stdin)
