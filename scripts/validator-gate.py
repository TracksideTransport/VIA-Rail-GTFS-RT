#!/usr/bin/env python3
"""Gate for validate-feeds.yml: fail on ERROR-severity notices that are not allowlisted.

    validator-gate.py gtfs-validator <report-dir> <allowlist.json>
    validator-gate.py gtfs-realtime-validator <feeds-dir> <allowlist.json>

For gtfs-validator, <report-dir> holds report.json and system_errors.json. For the GTFS-Realtime
validator, every *.pb in <feeds-dir> must have a *.pb.results.json beside it (a missing one means
the validator did not run, which is a failure, not a pass). Warnings and infos are counted and
printed but never fail the gate. Every allowlist entry must carry a non-empty written reason.
Run it with `python3 -I`.
"""
import collections
import json
import pathlib
import sys


def load(path):
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def static_notices(report_dir):
    out = []
    for name in ("report.json", "system_errors.json"):
        p = report_dir / name
        if not p.is_file():
            sys.exit(f"gate: missing {p}; the validator did not produce its report")
        for n in load(p)["notices"]:
            out.append((n["code"], n["severity"], n.get("totalNotices", 1), name))
    return out


def rt_notices(feeds_dir):
    feeds = sorted(feeds_dir.glob("*.pb"))
    if not feeds:
        sys.exit(f"gate: no .pb files in {feeds_dir}")
    out = []
    for feed in feeds:
        p = feed.with_name(feed.name + ".results.json")
        if not p.is_file():
            sys.exit(f"gate: missing {p}; the validator did not process {feed.name}")
        results = load(p)
        if not isinstance(results, list):
            sys.exit(f"gate: {p} is not a JSON list")
        for r in results:
            rule = r["errorMessage"]["validationRule"]
            count = len(r.get("occurrenceList") or [1])
            out.append((rule["errorId"], rule["severity"], count, feed.name))
    return out


def main():
    if len(sys.argv) != 4 or sys.argv[1] not in ("gtfs-validator", "gtfs-realtime-validator"):
        sys.exit(__doc__)
    kind, target, allow_path = sys.argv[1], pathlib.Path(sys.argv[2]), sys.argv[3]
    allowed = load(allow_path).get(kind, {})
    for code, reason in allowed.items():
        if not isinstance(reason, str) or not reason.strip():
            sys.exit(f"gate: allowlist entry {code} has no reason")
    notices = static_notices(target) if kind == "gtfs-validator" else rt_notices(target)

    totals = collections.Counter()
    for code, severity, count, _src in notices:
        totals[(severity, code)] += count
    for (severity, code), count in sorted(totals.items()):
        print(f"{severity:8} {code}: {count}")
    if not totals:
        print("no notices")

    failing = [n for n in notices if n[1] == "ERROR" and n[0] not in allowed]
    for code, _severity, count, src in failing:
        print(f"::error::{kind}: ERROR {code} x{count} ({src})")
    if failing:
        sys.exit(1)
    print("gate passed")


main()
