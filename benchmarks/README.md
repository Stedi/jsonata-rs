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

On December 26, 2026 (UTC), jsonata-rs had the lowest median time on 27 of 29 workloads. gnata led on `deep-nesting` and `events-fastpath-match`.

This run used an Apple M5 Max (18 cores, 128 GiB RAM) running macOS 27.3.1, with [jsonata-rs at `c7a73ad8`](https://github.com/Stedi/jsonata-rs/commit/c7a73ad8ac49b9a0c0697089e4eaf366ab3702b8) and jsonata-core 2.3.4 with Rust 1.100.1, jsonata-js 2.3.3 with Node.js 24.22.1, and gnata 0.6.5 with Go 1.27.1.

Each cell shows the median time per call over five rounds, in microseconds. 🟢 marks the fastest engine for each workload. The last row is the geometric mean of the unrounded time ratios relative to jsonata-rs, with equal weight for each workload. A value of 2× means twice as much time per call.

| Workload | Input (bytes) | jsonata-rs (µs) | jsonata-js (µs) | gnata (µs) | jsonata-core (µs) |
|:---|---:|---:|---:|---:|---:|
| `fixed-overhead` | 22 | 🟢 **0.14** | 1.70 | 0.45 | 0.31 |
| `simple-path` | 2,518 | 🟢 **1.31** | 4.39 | 5.44 | 3.74 |
| `predicate-filter` | 2,518 | 🟢 **1.38** | 6.38 | 4.98 | 4.29 |
| `aggregation` | 2,518 | 🟢 **1.43** | 8.53 | 4.93 | 4.42 |
| `object-transform` | 2,518 | 🟢 **2.11** | 15.22 | 6.48 | 5.61 |
| `sort-transform` | 2,518 | 🟢 **3.09** | 23.75 | 8.11 | 6.65 |
| `hof-map-reduce` | 2,518 | 🟢 **2.55** | 17.41 | 6.10 | 12.60 |
| `string-ops` | 2,367 | 🟢 **3.07** | 16.18 | 6.43 | 8.87 |
| `perf-items-count` | 21,193 | 🟢 **1,739.03** | 102,027.83 | 5,198.04 | 9,641.93 |
| `perf-items-join` | 21,193 | 🟢 **1,416.59** | 116,137.62 | 4,336.82 | 12,836.98 |
| `deep-nesting` | 467 | 0.29 | 4.72 | 🟢 **0.25** | 2.60 |
| `catalog-filter-100` | 17,513 | 🟢 **32.17** | 315.47 | 97.36 | 85.81 |
| `catalog-group-by-100` | 17,513 | 🟢 **31.33** | 320.44 | 114.36 | 92.84 |
| `catalog-aggregate-500` | 87,355 | 🟢 **115.91** | 1,440.86 | 448.50 | 397.54 |
| `events-fastpath-match` | 4,611 | 1.94 | 9.80 | 🟢 **0.70** | 12.06 |
| `sift-object-fields` | 2,518 | 🟢 **5.48** | 44.55 | 10.35 | 16.24 |
| `format-and-average` | 17,513 | 🟢 **24.54** | 51.93 | 63.47 | 61.36 |
| `url-and-coalesce` | 17,513 | 🟢 **41.56** | 395.92 | 98.52 | 144.05 |
| `regex-replace-books` | 2,367 | 🟢 **4.27** | 25.24 | 23.48 | 14.22 |
| `transform-update-100` | 17,513 | 🟢 **78.86** | 530.79 | 214.14 | 284.23 |
| `descendant-wildcard` | 17,513 | 🟢 **25.95** | 171.37 | 91.52 | 102.96 |
| `large-output-500` | 87,355 | 🟢 **649.67** | 4,993.04 | 1,234.12 | 1,106.60 |
| `datetime-parse-format` | 10,162 | 🟢 **99.17** | 589.46 | 196.93 | 353.60 |
| `distinct-and-merge` | 87,355 | 🟢 **143.50** | 732.17 | 459.18 | 397.61 |
| `string-parse-pipeline` | 10,162 | 🟢 **69.21** | 501.25 | 85.26 | 317.68 |
| `recursion-tco-and-bindings` | 4,832 | 🟢 **93.88** | 1,081.19 | 109.76 | 163.27 |
| `large-event-tail-match` | 52,711 | 🟢 **21.72** | 67.97 | 33.23 | 124.60 |
| `format-number-exponents` | 17,513 | 🟢 **52.56** | 567.58 | 144.87 | 265.19 |
| `boolean-coercion-chains` | 87,355 | 🟢 **187.83** | 1,716.23 | 459.01 | 428.07 |
| Geometric mean vs. jsonata-rs | | 1.00× | 8.16× | 2.38× | 3.45× |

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
- `sort` orders each batch by descending duration, selects the first event, and sums the selected IDs.
- `project` combines the service name and message from every event into a large array of strings.

The generator computes expected outputs independently of all four engines. Each runner checks every result. An error, timeout, or incorrect answer marks only that engine, query, and input size as **Failed**. The script discards any partial timings for that cell, logs the reason to stderr, and continues. Use `--timeout` to change the 120-second limit per process.

Node.js returned `ERR_STRING_TOO_LONG` while loading the 1 GiB file for jsonata-js, before evaluation. 🟢 marks the lowest median elapsed time for each workload.

### Elapsed time (seconds)

| Input (MiB) | Query | Events | Output (bytes) | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|---:|---:|
| 64.0 | filter | 105,856 | 9 | 🟢 **0.005** | 0.260 | 0.347 | 0.370 |
| 64.0 | sort | 105,856 | 8 | 🟢 **0.006** | 0.593 | 0.389 | 0.390 |
| 64.0 | project | 105,856 | 6,830,724 | 🟢 **0.006** | 0.398 | 0.377 | 0.422 |
| 256.0 | filter | 422,144 | 9 | 🟢 **0.021** | 0.992 | 1.371 | 1.513 |
| 256.0 | sort | 422,144 | 10 | 🟢 **0.014** | 2.366 | 1.581 | 1.568 |
| 256.0 | project | 422,144 | 27,571,826 | 🟢 **0.020** | 1.646 | 1.596 | 1.715 |
| 1,024.0 | filter | 1,685,376 | 10 | 🟢 **0.064** | Failed | 5.642 | 6.370 |
| 1,024.0 | sort | 1,685,376 | 11 | 🟢 **0.060** | Failed | 6.487 | 6.527 |
| 1,024.0 | project | 1,685,376 | 111,096,959 | 🟢 **0.083** | Failed | 6.288 | 7.191 |

### Peak resident memory (MiB)

| Input (MiB) | Query | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|
| 64.0 | filter | 67 | 411 | 879 | 1,157 |
| 64.0 | sort | 67 | 411 | 876 | 1,154 |
| 64.0 | project | 84 | 484 | 956 | 1,179 |
| 256.0 | filter | 259 | 1,077 | 3,481 | 4,607 |
| 256.0 | sort | 259 | 1,072 | 3,466 | 4,592 |
| 256.0 | project | 327 | 1,249 | 3,765 | 4,700 |
| 1,024.0 | filter | 1,027 | Failed | 13,872 | 18,324 |
| 1,024.0 | sort | 1,027 | Failed | 13,810 | 18,324 |
| 1,024.0 | project | 1,281 | Failed | 15,024 | 18,324 |

### CPU time (seconds)

| Input (MiB) | Query | jsonata-rs | jsonata-js | gnata | jsonata-core |
|---:|:---|---:|---:|---:|---:|
| 64.0 | filter | 0.057 | 0.332 | 0.565 | 0.369 |
| 64.0 | sort | 0.057 | 0.655 | 0.605 | 0.390 |
| 64.0 | project | 0.063 | 0.542 | 0.606 | 0.421 |
| 256.0 | filter | 0.222 | 1.202 | 2.247 | 1.511 |
| 256.0 | sort | 0.224 | 2.570 | 2.448 | 1.560 |
| 256.0 | project | 0.250 | 1.884 | 2.501 | 1.710 |
| 1,024.0 | filter | 0.894 | Failed | 9.249 | 6.356 |
| 1,024.0 | sort | 0.898 | Failed | 10.070 | 6.519 |
| 1,024.0 | project | 1.013 | Failed | 10.023 | 7.166 |

### Measurement details

These results used the [same machine and engine versions](#results) with Python 3.15.3. All three queries match [specialized evaluation paths](https://github.com/Stedi/jsonata-rs/blob/c7a73ad8ac49b9a0c0697089e4eaf366ab3702b8/src/evaluator/stream.rs#L1864-L1929) that jsonata-rs can run in parallel. For `sort`, it [finds the slowest event in one pass](https://github.com/Stedi/jsonata-rs/blob/c7a73ad8ac49b9a0c0697089e4eaf366ab3702b8/src/evaluator/stream.rs#L2990-L3104) without sorting the full batch.

Each sample runs in a fresh process, one engine at a time. The starting engine rotates each round. The [Rust](src/bin/large.rs), [Go](gnata/cmd/large/main.go), and [JavaScript](jsonata-js/large.mjs) runners time JSON parsing, evaluation, and compact serialization. File I/O, expression compilation, and output checks are outside the timer.

Elapsed time and CPU time are medians of three runs. CPU time sums user and system time across all threads. Peak resident memory is the highest value observed across the three runs, including the input.
