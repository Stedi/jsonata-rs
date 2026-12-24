"""Measure jsonata-rs on nested JSON files in fresh processes (Linux and macOS)."""

import argparse
import json
import random
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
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


def measure(directory, size, rounds):
    print(f"Generating {size:,} MiB", file=sys.stderr)
    source, count = generate(directory, size)
    samples = {name: [] for name in QUERIES}
    for i in range(rounds):
        for name, expr in QUERIES.items():
            print(f"{size:,} MiB  round {i + 1}/{rounds}  {name}", file=sys.stderr)
            result = subprocess.run(
                [ROOT / "target/release/large", source, expr, directory / name],
                stdout=subprocess.PIPE,
                check=True,
            )
            samples[name].append(json.loads(result.stdout))

    for name, rows in samples.items():
        wall = statistics.median(row["seconds"] for row in rows)
        cpu = statistics.median(row["cpu"] for row in rows)
        peak = max(row["peak_bytes"] for row in rows) / MIB
        output = (directory / name).stat().st_size
        yield (
            f"| {source.stat().st_size / MIB:,.1f} | {count:,} | {name} | "
            f"{wall:.3f} | {cpu:.3f} | {peak:,.0f} | {output:,} |"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--sizes", type=int, nargs="+", default=[64, 256, 1024],
        help="target sizes in MiB (default: 64 256 1024)",
    )
    parser.add_argument("--rounds", type=int, default=3, help="runs per query (default: 3)")
    args = parser.parse_args()
    if sys.platform not in ("linux", "darwin"):
        parser.error("peak memory measurement requires Linux or macOS")
    if min(args.sizes) < 1 or args.rounds < 1:
        parser.error("sizes and rounds must be positive")
    subprocess.run(
        [
            "cargo", "build", "--release", "--locked", "--target-dir", "target",
            "--features", "large", "--bin", "large",
        ],
        cwd=ROOT,
        check=True,
        stdout=sys.stderr,
    )
    rows = []
    for size in args.sizes:
        with tempfile.TemporaryDirectory() as tmp:
            rows.extend(measure(Path(tmp), size, args.rounds))
    print("| Input (MiB) | Events | Query | Wall (s) | CPU (s) | Peak RSS (MiB) | Output (bytes) |")
    print("|---:|---:|:---|---:|---:|---:|---:|")
    print("\n".join(rows))


if __name__ == "__main__":
    main()
