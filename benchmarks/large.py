"""Compare four JSONata engines on nested JSON files in fresh processes (Linux and macOS)."""

import argparse
import json
import math
import random
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

from bench import ROOT, build

RUST = ROOT / "target/release/large"
ENGINES = {
    "jsonata-rs": [RUST, "jsonata-rs"],
    "jsonata-js": ["node", ROOT / "jsonata-js/large.mjs"],
    "gnata": [ROOT / "target/gnata-large"],
    "jsonata-core": [RUST, "jsonata-core"],
}
MIB = 1024**2
BATCH_SIZE = 64
QUERIES = {
    "filter": "$sum(batches.events[status >= 500].duration)",
    "sort": "$sum(batches.((events^(>duration))[0].id))",
    "project": 'batches.events.(service & ": " & detail.message)',
}


def make_batch(start, rng):
    # Distinct durations give each batch one unambiguous slowest event.
    durations = rng.sample(range(1, 10001), BATCH_SIZE)
    events = []
    for index, duration in enumerate(durations, start):
        status = rng.choice([200, 200, 201, 204, 400, 404, 500, 503])
        events.append(
            {
                "id": index,
                "service": f"api-{rng.randrange(32)}",
                "status": status,
                "duration": duration,
                "detail": {
                    "message": f'Request "{index}" completed with status {status} in {duration} ms',
                    "tags": ["http", "internal", f"shard-{index % 16}"],
                    "spans": [
                        {
                            "name": name,
                            "host": f"worker-{rng.randrange(100)}",
                            "metrics": {
                                "bytes": rng.randrange(65536),
                                "retries": rng.randrange(3),
                            },
                        }
                        for name in ("dispatch", "fetch", "decode", "process", "encode", "send")
                    ],
                },
            }
        )
    return events


def encode(value):
    return json.dumps(value, separators=(",", ":")).encode()


def generate(directory, size):
    """Write one batch at a time and compute the answers independently of JSONata."""
    rng = random.Random(42)
    count = 0
    failed_duration = 0
    slowest_ids = 0
    source = directory / "input.json"
    with source.open("wb") as data, (directory / "project").open("wb") as messages:
        data.write(b'{"batches":[')
        messages.write(b"[")
        while data.tell() < size * MIB:
            events = make_batch(count, rng)
            if count:
                data.write(b",")
                messages.write(b",")
            data.write(encode({"events": events}))
            failed_duration += sum(e["duration"] for e in events if e["status"] >= 500)
            slowest_ids += max(events, key=lambda e: e["duration"])["id"]
            labels = (e["service"] + ": " + e["detail"]["message"] for e in events)
            messages.write(b",".join(map(encode, labels)))
            count += len(events)
        data.write(b"]}")
        messages.write(b"]")
    (directory / "filter").write_bytes(encode(failed_duration))
    (directory / "sort").write_bytes(encode(slowest_ids))
    return source, count


def sample(engine, source, query, expected, timeout):
    result = subprocess.run(
        [*ENGINES[engine], source, query, expected],
        capture_output=True,
        timeout=timeout,
    )
    if result.returncode:
        reason = result.stderr.decode(errors="replace").strip()
        raise ValueError(reason[:400] or f"exit status {result.returncode}")
    stats = json.loads(result.stdout)
    for key in ("seconds", "cpu", "peak_bytes"):
        value = stats.get(key) if isinstance(stats, dict) else None
        if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
            raise ValueError(f"invalid {key} measurement")
    if not stats["seconds"] or not stats["peak_bytes"]:
        raise ValueError("missing elapsed time or peak memory")
    return stats


def measure(directory, size, rounds, timeout):
    print(f"Generating {size:,} MiB", file=sys.stderr)
    source, count = generate(directory, size)
    samples = {name: {engine: [] for engine in ENGINES} for name in QUERIES}
    order = list(ENGINES)
    for i in range(rounds):
        for name, expr in QUERIES.items():
            for engine in order:
                rows = samples[name][engine]
                if rows is None:
                    continue
                print(f"{size:,} MiB  round {i + 1}/{rounds}  {name}  {engine}", file=sys.stderr)
                try:
                    rows.append(sample(engine, source, expr, directory / name, timeout))
                except (OSError, ValueError, subprocess.TimeoutExpired) as error:
                    # A partial set of samples must never contribute a timing.
                    samples[name][engine] = None
                    print(f"Failed: {error}", file=sys.stderr)
        order = order[1:] + order[:1]

    for name, results in samples.items():
        output = (directory / name).stat().st_size
        yield (source.stat().st_size / MIB, count, name, output, results)


def report(rows):
    for key, title, aggregate in [
        ("seconds", "Elapsed time (seconds)", statistics.median),
        ("peak_bytes", "Peak resident memory (MiB)", max),
        ("cpu", "CPU time (seconds)", statistics.median),
    ]:
        print(f"### {title}\n")
        detail = " Events | Output (bytes) |" if key == "seconds" else ""
        print(f"| Input (MiB) | Query |{detail} " + " | ".join(ENGINES) + " |")
        print("|---:|:---|" + "---:|" * (len(ENGINES) + (2 if detail else 0)))
        for size, count, name, output, results in rows:
            cells = []
            for engine in ENGINES:
                samples = results[engine]
                if samples is None:
                    cells.append("Failed")
                    continue
                value = aggregate(row[key] for row in samples)
                cells.append(f"{value / MIB:,.0f}" if key == "peak_bytes" else f"{value:.3f}")
            if key == "seconds":
                valid = [cell for cell in cells if cell != "Failed"]
                if len(valid) > 1:
                    best = min(valid, key=float)
                    cells = [f"🟢 **{cell}**" if cell == best else cell for cell in cells]
            extra = f" {count:,} | {output:,} |" if detail else ""
            print(f"| {size:,.1f} | {name} |{extra} " + " | ".join(cells) + " |")
        print()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--sizes", type=int, nargs="+", default=[64, 256, 1024],
        help="target sizes in MiB (default: 64 256 1024)",
    )
    parser.add_argument("--rounds", type=int, default=3, help="runs per query (default: 3)")
    parser.add_argument("--timeout", type=int, default=120, help="seconds per sample (default: 120)")
    args = parser.parse_args()
    if sys.platform not in ("linux", "darwin"):
        parser.error("peak memory measurement requires Linux or macOS")
    if min(args.sizes) < 1 or args.rounds < 1 or args.timeout < 1:
        parser.error("sizes, rounds and timeout must be positive")
    build(large=True)
    rows = []
    for size in args.sizes:
        with tempfile.TemporaryDirectory() as tmp:
            rows.extend(measure(Path(tmp), size, args.rounds, args.timeout))
    report(rows)


if __name__ == "__main__":
    main()
