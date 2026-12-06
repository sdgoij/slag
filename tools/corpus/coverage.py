#!/usr/bin/env python3
"""The S0 baseline dashboard: coverage and helper traffic, per row.

`SLAG_JIT_COVERAGE=1` prints a compiled-body summary at exit, and
`JIT_HELPER_STATS=1` prints the helper histogram. Both are per-process (the
helper array is process-wide; the coverage counters belong to one agent), so
this runs one row per process — the same attribution rule as `helper_rows.py`.

Columns answer the redesign's four questions per row:
  * bodies / loop / never / cold — how much compiled code exists, and how much
    of it was entered after compilation (`never` = 0 dispatched entries,
    `cold` = <= 1). `entries` counts *dispatched* entries, so a body reached
    only by a self/direct compiled call under-counts; use it as a lower bound,
    not an exact execution count.
  * calls / helpers / helpers_per_call — the exact number of `bench()` calls
    the runner made, the exact helper total, and their ratio: the row's
    per-iteration helper traffic, the headline "generic-op" number.
  * helpers_per_ms — the same traffic as a rate, for rows with no iteration
    count (the standalone scripts).

Usage:
    python tools/corpus/coverage.py [--slag PATH] [--only SUBSTR]
    python tools/corpus/coverage.py --scripts DIR   # standalone scripts (Octane)

`--scripts DIR` runs each `*.js` directly (the Octane row protocol) and prints
the engine scores instead of the timing rows. Node is required for the ratio.
"""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
WORKLOADS = HERE / "workloads"
ROOT = HERE.parent.parent
RUN_NODE = HERE / "run_node.js"


def parse(text):
    out = {"ms": None, "value": None, "score": None, "coverage": {}, "helpers": 0, "calls": 0}
    for line in text.splitlines():
        parts = line.split("\t")
        if parts[0] == "bench" and len(parts) >= 5:
            try:
                out["ms"] = float(parts[3])
            except ValueError:
                pass
            out["value"] = parts[4]
        elif parts[0] == "bench-calls" and len(parts) == 2:
            out["calls"] = int(parts[1])
        elif parts[0] == "coverage" and len(parts) >= 2:
            for field in parts[1:]:
                key, _, value = field.partition("=")
                try:
                    out["coverage"][key] = int(value)
                except ValueError:
                    pass
        elif parts[0] == "helper" and len(parts) == 3:
            out["helpers"] += int(parts[2])
        elif parts[0].endswith(":") or (": " in line and parts[0] and line[0].isalpha()):
            # A standalone script's `Name: score` line (Octane's own metric).
            name, _, value = line.partition(":")
            try:
                out["score"] = float(value.strip())
            except ValueError:
                pass
    return out


def slag_env(helpers=False):
    env = dict(os.environ)
    env["SLAG_JIT_COVERAGE"] = "1"
    if helpers:
        env["JIT_HELPER_STATS"] = "1"
    else:
        env.pop("JIT_HELPER_STATS", None)
    return env


def run_slag(binary, args, helpers=False, timeout=1800):
    proc = subprocess.run(
        [binary, *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env=slag_env(helpers),
        check=False,
    )
    if proc.returncode != 0:
        return None
    return parse(proc.stdout)


def run_node(args, timeout=1800):
    env = dict(os.environ, SLAG_JIT_COVERAGE="", JIT_HELPER_STATS="")
    proc = subprocess.run(
        ["node", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
        env=env,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return parse(proc.stdout)


def rate(numerator, denominator):
    return f"{numerator / denominator:.2f}" if denominator else "-"


def corpus_row(binary, path):
    tmp = Path(tempfile.mkdtemp(prefix="coverage-"))
    try:
        shutil.copy(path, tmp / path.name)
        # Clean timing first (the helper counters are emitted into the compiled
        # bodies and inflate a row by ~5%), then the census on its own run.
        plain = run_slag(binary, ["--corpus", str(tmp)])
        census = run_slag(binary, ["--corpus", str(tmp)], helpers=True)
        node = run_node([str(RUN_NODE), str(tmp)])
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    if plain is None or census is None or node is None:
        return None
    if plain["ms"] is None or node["ms"] is None:
        return None
    cov = plain["coverage"]
    entries = cov.get("entries", 0)
    helpers = census["helpers"]
    calls = census["calls"]
    return {
        "row": path.relative_to(WORKLOADS).as_posix(),
        "slag_ms": plain["ms"],
        "node_ms": node["ms"],
        "bodies": cov.get("bodies", 0),
        "loop": cov.get("loop_bodies", 0),
        "never": cov.get("never_entered", 0),
        "cold": cov.get("cold", 0),
        "entries": entries,
        "calls": calls,
        "helpers": helpers,
        "helpers_per_call": rate(helpers, calls),
        "helpers_per_ms": rate(helpers, plain["ms"]),
    }


def scripts_row(binary, path):
    plain = run_slag(binary, [str(path)])
    census = run_slag(binary, [str(path)], helpers=True)
    node = run_node([str(path)])
    if plain is None or census is None or node is None:
        return None
    if plain["score"] is None or node["score"] is None:
        return None
    cov = plain["coverage"]
    entries = cov.get("entries", 0)
    return {
        "row": path.name,
        "slag_score": plain["score"],
        "node_score": node["score"],
        "bodies": cov.get("bodies", 0),
        "loop": cov.get("loop_bodies", 0),
        "never": cov.get("never_entered", 0),
        "cold": cov.get("cold", 0),
        "entries": entries,
        "helpers": census["helpers"],
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--slag", default=str(ROOT / "target" / "release" / "slag.exe"))
    ap.add_argument("--only", default="", help="substring filter on the row path")
    ap.add_argument(
        "--scripts",
        default=None,
        help="run each *.js under DIR directly (the Octane protocol)",
    )
    ap.add_argument(
        "--files",
        default="",
        help="comma-separated names under --scripts DIR (default: every *.js)",
    )
    ap.add_argument("--timeout", type=int, default=1800)
    args = ap.parse_args(argv)
    binary = Path(args.slag)
    if not binary.exists():
        sys.exit(f"coverage: no binary at {binary}")

    if args.scripts:
        directory = Path(args.scripts)
        if not directory.is_dir():
            sys.exit(f"coverage: not a directory: {directory}")
        header = (
            "script\tslag_score\tnode_score\tratio\tbodies\tloop\tnever\tcold"
            "\tentries\thelpers"
        )
        print(header)
        wanted = [name for name in args.files.split(",") if name]
        paths = (
            [directory / name for name in wanted]
            if wanted
            else sorted(directory.glob("*.js"))
        )
        for path in paths:
            if args.only and path.name != args.only:
                continue
            if not path.exists():
                print(f"{path.name}\t-\t-\t-\t-\t-\t-\t-\t-\t-")
                continue
            row = scripts_row(str(binary), path)
            if row is None:
                print(f"{path.name}\t-\t-\t-\t-\t-\t-\t-\t-\t-")
                continue
            ratio = row["node_score"] / row["slag_score"] if row["slag_score"] else 0.0
            print(
                f"{row['row']}\t{row['slag_score']:.4g}\t{row['node_score']:.0f}"
                f"\t{ratio:.1f}x\t{row['bodies']}\t{row['loop']}\t{row['never']}"
                f"\t{row['cold']}\t{row['entries']}\t{row['helpers']}"
            )
        return

    header = (
        "row\tslag_ms\tnode_ms\tratio\tbodies\tloop\tnever\tcold\tentries"
        "\tcalls\thelpers\thelpers_per_call\thelpers_per_ms"
    )
    print(header)
    rows = []
    for path in sorted(p for p in WORKLOADS.rglob("*.js") if args.only in p.as_posix()):
        row = corpus_row(str(binary), path)
        if row is None:
            print(
                f"{path.relative_to(WORKLOADS).as_posix()}"
                "\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-"
            )
            continue
        rows.append(row)
        ratio = row["slag_ms"] / row["node_ms"]
        print(
            f"{row['row']}\t{row['slag_ms']:.2f}\t{row['node_ms']:.2f}\t{ratio:.2f}"
            f"\t{row['bodies']}\t{row['loop']}\t{row['never']}\t{row['cold']}"
            f"\t{row['entries']}\t{row['calls']}\t{row['helpers']}"
            f"\t{row['helpers_per_call']}\t{row['helpers_per_ms']}"
        )

    if rows:
        def total(key):
            return sum(r[key] for r in rows)

        calls = total("calls")
        helpers = total("helpers")
        print(
            f"# totals\trows={len(rows)}\tbodies={total('bodies')}"
            f"\tnever={total('never')}\tcold={total('cold')}"
            f"\tentries={total('entries')}\tcalls={calls}\thelpers={helpers}"
            f"\thelpers_per_call={rate(helpers, calls)}"
        )


if __name__ == "__main__":
    main()
