"""Compare the time to evaluate a compiled expression from JSON text to JSON text."""

import argparse
import json
import statistics
import subprocess
import sys
from pathlib import Path

from workloads.generate import generate_datasets

ROOT = Path(__file__).resolve().parent
WORKLOADS = ROOT / "workloads"
RUST = ROOT / "target/release/jsonata-bench"
ENGINES = {
    "jsonata-rs": [RUST, "jsonata-rs"],
    "jsonata-js": ["node", ROOT / "jsonata-js/bench.mjs"],
    "gnata": [ROOT / "target/gnata"],
    "jsonata-core": [RUST, "jsonata-core"],
}
SAMPLE_NS = 50_000_000


def build(*, large=False):
    cargo = ["cargo", "build", "--release", "--locked", "--target-dir", "target"]
    go = ["go", "build", "-mod=readonly", "-o"]
    if large:
        cargo.extend(["--features", "large", "--bin", "large"])
        go.extend(["../target/gnata-large", "./cmd/large"])
    else:
        go.extend(["../target/gnata", "."])
    for directory, command in [
        (ROOT, cargo),
        (ROOT / "gnata", go),
        (ROOT / "jsonata-js", ["npm", "ci", "--ignore-scripts", "--no-fund", "--no-audit"]),
    ]:
        subprocess.run(command, cwd=directory, stdout=sys.stderr, check=True)


def load_workloads(selected):
    cases = json.loads((WORKLOADS / "manifest.json").read_text())["workloads"]
    ids = {case["id"] for case in cases}
    if not ids or len(ids) != len(cases):
        sys.exit("Expected a nonempty list of workloads with unique IDs")
    unknown = set(selected) - ids
    if unknown:
        sys.exit(f"Unknown workload: {', '.join(sorted(unknown))}")

    generate_datasets(WORKLOADS / "generated")
    return [
        {
            "id": case["id"],
            "expr": case["expr"],
            "input": (WORKLOADS / case["dataset"]).read_text(encoding="utf-8"),
        }
        for case in cases
        if not selected or case["id"] in selected
    ]


def equivalent(a, b):
    # bool is a subclass of int in Python, but true and 1 are distinct JSON values.
    if type(a) in (int, float) and type(b) in (int, float):
        return abs(a - b) <= 1e-9
    if type(a) is not type(b):
        return False
    if isinstance(a, list):
        return len(a) == len(b) and all(equivalent(x, y) for x, y in zip(a, b))
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(equivalent(a[k], b[k]) for k in a)
    return a == b


def run(engine, workloads, duration):
    result = subprocess.run(
        [*ENGINES[engine], str(duration)],
        input=json.dumps(workloads),
        text=True,
        stdout=subprocess.PIPE,
        check=True,
    )
    rows = [json.loads(line) for line in result.stdout.splitlines()]
    if [row["id"] for row in rows] != [case["id"] for case in workloads]:
        sys.exit(f"{engine} did not return exactly one result per workload in order")
    for row in rows:
        if row["iterations"] < 1 or (duration and row["elapsed"] <= 0):
            sys.exit(f"{engine} returned an invalid measurement for {row['id']}")
    return {row["id"]: row for row in rows}


def report(workloads, samples):
    relative = {name: [] for name in ENGINES}
    print("| Workload | Input (bytes) | " + " | ".join(f"{name} (µs)" for name in ENGINES) + " |")
    print("|:---|---:|" + "---:|" * len(ENGINES))
    for case in workloads:
        times = {k: statistics.median(v) for k, v in samples[case["id"]].items()}
        for name, time in times.items():
            relative[name].append(time / times["jsonata-rs"])
        cells = [f"{t:,.2f}" for t in times.values()]
        best = f"{min(times.values()):,.2f}"
        cells = [f"🟢 **{cell}**" if cell == best else cell for cell in cells]
        size = len(case["input"].encode("utf-8"))
        print(f'| `{case["id"]}` | {size:,} | ' + " | ".join(cells) + " |")

    ratios = [f"{statistics.geometric_mean(values):.2f}×" for values in relative.values()]
    print("| Geometric mean vs. jsonata-rs | | " + " | ".join(ratios) + " |")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workloads", nargs="*", help="workload IDs (default: all)")
    parser.add_argument("--rounds", type=int, default=5, help="rounds per engine (default: 5)")
    parser.add_argument("--verify-only", action="store_true", help="check outputs once without timing")
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("--rounds must be positive")

    workloads = load_workloads(args.workloads)
    build()
    samples = {case["id"]: {name: [] for name in ENGINES} for case in workloads}
    engines = list(ENGINES)
    rounds = 1 if args.verify_only else args.rounds
    for i in range(rounds):
        results = {}
        for name in engines:
            print(f"Round {i + 1}/{rounds}  {name}", file=sys.stderr)
            results[name] = run(name, workloads, 0 if args.verify_only else SAMPLE_NS)
        for key, timings in samples.items():
            expected = json.loads(results["jsonata-js"][key]["output"])
            for name, values in timings.items():
                row = results[name][key]
                if not equivalent(json.loads(row["output"]), expected):
                    sys.exit(f"{key}: {name} disagrees with jsonata-js in round {i + 1}")
                values.append(row["elapsed"] / row["iterations"] / 1000)
        engines = engines[1:] + engines[:1]

    if args.verify_only:
        print(f"All {len(workloads)} workloads matched jsonata-js.", file=sys.stderr)
    else:
        report(workloads, samples)


if __name__ == "__main__":
    main()
