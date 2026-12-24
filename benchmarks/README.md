# JSONata benchmarks

Compare [29 small workloads](workloads/manifest.json) across jsonata-rs, jsonata-js, gnata, and jsonata-core. Inputs range from a 22-byte object to an 85 KiB catalog. The suite uses [upstream fixtures](../tests/testsuite/datasets) and [generated data](workloads/generate.py) with fixed random seeds.

For inputs up to 1 GiB, see the separate [large-file comparison](#large-files).

The four-engine comparison requires Python 3.10+, Rust with Cargo, Go 1.25.6+, and Node.js with npm. Run it from the repository root.

```sh
python3 benchmarks/bench.py
```

The script installs locked dependencies, builds the runners, and prints a Markdown table to stdout. You can also check outputs without timing or select workloads by ID.

```sh
python3 benchmarks/bench.py --verify-only
python3 benchmarks/bench.py --rounds 3 simple-path catalog-filter-100
```

## Results

On December 24, 2026 (UTC), jsonata-rs had the lowest median time on 25 of 29 workloads. gnata led on the other four.

This run used an Apple M5 Max (18 cores, 128 GiB RAM) running macOS 27.3.1, with [jsonata-rs v0.16.0](https://github.com/Stedi/jsonata-rs/commit/d36c3602f8b69028ac095c5a6ae25aac6212f6e0) and jsonata-core 2.3.4 with Rust 1.100.1, jsonata-js 2.3.3 with Node.js 24.22.1, and gnata 0.6.5 with Go 1.27.1.

Each cell shows the median time per call over five rounds, in microseconds. 🟢 marks the fastest engine for each workload. The last row is the geometric mean of the unrounded time ratios relative to jsonata-rs, with equal weight for each workload. A value of 2× means twice as much time per call.

| Workload | Input (bytes) | jsonata-rs (µs) | jsonata-js (µs) | gnata (µs) | jsonata-core (µs) |
|:---|---:|---:|---:|---:|---:|
| `fixed-overhead` | 22 | 🟢 **0.15** | 1.74 | 0.47 | 0.30 |
| `simple-path` | 2,518 | 🟢 **1.68** | 4.52 | 5.42 | 3.69 |
| `predicate-filter` | 2,518 | 🟢 **1.80** | 6.28 | 4.98 | 4.25 |
| `aggregation` | 2,518 | 🟢 **1.81** | 8.42 | 4.97 | 4.39 |
| `object-transform` | 2,518 | 🟢 **2.45** | 14.99 | 6.54 | 5.63 |
| `sort-transform` | 2,518 | 🟢 **3.31** | 23.41 | 8.21 | 6.66 |
| `hof-map-reduce` | 2,518 | 🟢 **2.91** | 17.66 | 6.09 | 12.44 |
| `string-ops` | 2,367 | 🟢 **3.37** | 16.19 | 6.39 | 8.79 |
| `perf-items-count` | 21,193 | 🟢 **1,643.71** | 100,428.04 | 5,156.87 | 9,569.32 |
| `perf-items-join` | 21,193 | 🟢 **1,372.03** | 115,626.25 | 4,405.89 | 12,691.51 |
| `deep-nesting` | 467 | 0.59 | 4.47 | 🟢 **0.25** | 2.57 |
| `catalog-filter-100` | 17,513 | 🟢 **32.72** | 312.97 | 93.37 | 86.14 |
| `catalog-group-by-100` | 17,513 | 🟢 **32.22** | 318.26 | 115.33 | 94.02 |
| `catalog-aggregate-500` | 87,355 | 🟢 **119.26** | 1,474.58 | 439.77 | 404.00 |
| `events-fastpath-match` | 4,611 | 3.56 | 9.74 | 🟢 **0.70** | 12.24 |
| `sift-object-fields` | 2,518 | 🟢 **5.53** | 43.76 | 10.33 | 16.42 |
| `format-and-average` | 17,513 | 🟢 **25.19** | 53.02 | 64.22 | 60.81 |
| `url-and-coalesce` | 17,513 | 🟢 **40.67** | 395.88 | 92.84 | 140.62 |
| `regex-replace-books` | 2,367 | 🟢 **4.69** | 25.41 | 22.93 | 14.20 |
| `transform-update-100` | 17,513 | 🟢 **77.98** | 547.08 | 216.30 | 282.02 |
| `descendant-wildcard` | 17,513 | 🟢 **25.50** | 176.55 | 92.48 | 103.51 |
| `large-output-500` | 87,355 | 🟢 **638.67** | 5,300.55 | 1,238.35 | 1,110.75 |
| `datetime-parse-format` | 10,162 | 🟢 **97.34** | 585.31 | 198.68 | 351.81 |
| `distinct-and-merge` | 87,355 | 🟢 **143.33** | 725.95 | 461.12 | 392.96 |
| `string-parse-pipeline` | 10,162 | 🟢 **68.50** | 495.50 | 86.17 | 310.15 |
| `recursion-tco-and-bindings` | 4,832 | 🟢 **91.91** | 1,059.64 | 110.75 | 164.98 |
| `large-event-tail-match` | 52,711 | 35.47 | 66.57 | 🟢 **33.53** | 123.46 |
| `format-number-exponents` | 17,513 | 160.03 | 562.54 | 🟢 **146.60** | 259.44 |
| `boolean-coercion-chains` | 87,355 | 🟢 **184.37** | 1,700.22 | 448.06 | 422.33 |
| Geometric mean vs. jsonata-rs | | 1.00× | 7.08× | 2.07× | 2.98× |

## Method

Each runner compiles the expression once per round. Each timed call starts with JSON text, evaluates the expression, and serializes the result to JSON. Process startup, expression compilation, file I/O, and output checks are outside the timer.

The runners take turns, rotating the starting engine each round. For each workload, the runner doubles the batch size until a warm-up batch takes at least 50 ms. It then times one more batch of that size and divides by the call count.

After each round, the script compares the last output of every measured batch with jsonata-js. Object key order can differ, array order must match, and numbers can differ by at most `1e-9` in absolute value. A missing result or mismatch stops the run before it prints the table.

## Large files

Run all four engines on the same 64 MiB, 256 MiB, and 1 GiB files. Use the [same tools](#jsonata-benchmarks) on Linux or macOS. The default run uses about 1.2 GiB of temporary disk space. Peak memory reached 17.9 GiB on the test machine.

```sh
python3 benchmarks/large.py
```

For a quick check with less memory, run `python3 benchmarks/large.py --sizes 8 32 --rounds 1`.

The [generator](large.py) writes one JSON document at a time. Larger inputs extend the same sequence of batches. Each batch has 64 events with six nested spans per event.

- `filter` sums request durations for status codes of 500 or higher.
- `sort` sorts each batch by duration and sums the IDs of the slowest events.
- `project` combines the service name and message from every event into a large array of strings.

The generator computes expected outputs independently of all four engines. Each runner checks every result. An error, timeout, or incorrect answer marks only that engine, query, and input size as **Failed**. The script discards any partial timings for that cell, logs the reason to stderr, and continues. Use `--timeout` to change the 120-second limit per process.

Node.js returned `ERR_STRING_TOO_LONG` while loading the 1 GiB file for jsonata-js, before evaluation. 🟢 marks the lowest median elapsed time for each workload.

### Elapsed time (seconds)

| Input (MiB) | Query | Events | Output (bytes) | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|---:|---:|
| 64.0 | filter | 105,856 | 9 | 🟢 **0.068** | 0.249 | 0.361 | 0.385 |
| 64.0 | sort | 105,856 | 8 | 🟢 **0.119** | 0.576 | 0.396 | 0.399 |
| 64.0 | project | 105,856 | 6,830,724 | 🟢 **0.083** | 0.366 | 0.384 | 0.455 |
| 256.0 | filter | 422,144 | 9 | 🟢 **0.272** | 1.030 | 1.436 | 1.644 |
| 256.0 | sort | 422,144 | 10 | 🟢 **0.474** | 2.387 | 1.604 | 1.612 |
| 256.0 | project | 422,144 | 27,571,826 | 🟢 **0.329** | 1.458 | 1.542 | 1.812 |
| 1,024.0 | filter | 1,685,376 | 10 | 🟢 **1.086** | Failed | 5.664 | 6.595 |
| 1,024.0 | sort | 1,685,376 | 11 | 🟢 **1.936** | Failed | 6.450 | 6.435 |
| 1,024.0 | project | 1,685,376 | 111,096,959 | 🟢 **1.316** | Failed | 6.096 | 7.231 |

### Peak resident memory (MiB)

| Input (MiB) | Query | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|
| 64.0 | filter | 83 | 441 | 879 | 1,157 |
| 64.0 | sort | 305 | 411 | 876 | 1,154 |
| 64.0 | project | 145 | 485 | 962 | 1,178 |
| 256.0 | filter | 324 | 1,077 | 3,480 | 4,607 |
| 256.0 | sort | 1,208 | 1,072 | 3,466 | 4,592 |
| 256.0 | project | 570 | 1,249 | 3,756 | 4,700 |
| 1,024.0 | filter | 1,289 | Failed | 13,870 | 18,324 |
| 1,024.0 | sort | 4,815 | Failed | 13,809 | 18,324 |
| 1,024.0 | project | 2,270 | Failed | 15,024 | 18,324 |

### CPU time (seconds)

| Input (MiB) | Query | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|
| 64.0 | filter | 0.068 | 0.323 | 0.577 | 0.384 |
| 64.0 | sort | 0.119 | 0.643 | 0.617 | 0.399 |
| 64.0 | project | 0.097 | 0.509 | 0.622 | 0.453 |
| 256.0 | filter | 0.271 | 1.238 | 2.357 | 1.627 |
| 256.0 | sort | 0.473 | 2.585 | 2.494 | 1.609 |
| 256.0 | project | 0.381 | 1.690 | 2.492 | 1.810 |
| 1,024.0 | filter | 1.084 | Failed | 9.418 | 6.579 |
| 1,024.0 | sort | 1.934 | Failed | 10.147 | 6.426 |
| 1,024.0 | project | 1.543 | Failed | 9.892 | 7.211 |

### Measurement details

These results used the [same machine and engine versions](#results) with Python 3.15.3.

Each sample runs in a fresh process, one engine at a time. The starting engine rotates each round. The [Rust](src/bin/large.rs), [Go](gnata/cmd/large/main.go), and [JavaScript](jsonata-js/large.mjs) runners time JSON parsing, evaluation, and compact serialization. File I/O, expression compilation, and output checks are outside the timer.

Elapsed time and CPU time are medians of three runs. CPU time sums user and system time across all threads. Peak resident memory is the highest value observed across the three runs, including the input.
