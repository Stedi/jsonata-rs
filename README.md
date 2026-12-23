# jsonata-rs

[<img alt="crates.io" src="https://img.shields.io/crates/v/jsonata-rs?logo=rust&style=for-the-badge" height=22>](https://crates.io/crates/jsonata-rs)
[<img alt="docs.rs" src="https://img.shields.io/docsrs/jsonata-rs?label=docs.rs&logo=docs.rs&style=for-the-badge" height=22>](https://docs.rs/jsonata-rs)
[<img alt="JSONata tests" src="https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FStedi%2Fjsonata-rs%2Fbadges%2Ftestsuite.json&style=for-the-badge" height=22>](https://github.com/Stedi/jsonata-rs/tree/main/tests/testsuite)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/Stedi/jsonata-rs/badge)](https://scorecard.dev/viewer/?uri=github.com/Stedi/jsonata-rs)

An (incomplete) implementation of [JSONata](https://jsonata.org) in Rust.

**Alpha version. All internal and external interfaces are considered unstable and subject to change without notice.**

## What is JSONata?

From the JSONata website:

- Lightweight query and transformation language for JSON data
- Inspired by the location path semantics of XPath 3.1
- Sophisticated query expressions with minimal syntax
- Built-in operators and functions for manipulating and combining data
- Create user-defined functions
- Format query results into any JSON output structure

Read the [complete documentation](https://docs.jsonata.org/overview.html).

## Getting started

Add `jsonata-rs` to your `Cargo.toml`:

```toml
[dependencies]
jsonata-rs = "0"
```

### One-shot evaluation

Compile an `Expression` once and evaluate it against JSON strings (an `Expression` is `Send + Sync` and can be shared across threads):

```rust
use jsonata_rs::Expression;

let input = r#"{ "name": "world" }"#;
let expr = Expression::parse(r#""Hello, " & name & "!""#).unwrap();

// Returns `Ok(None)` when the expression evaluates to JSONata `undefined`.
let result = expr.evaluate_json(input).unwrap();
assert_eq!(result.as_deref(), Some(r#""Hello, world!""#));
```

### Reusable context, bindings, and custom functions

Use `Context` to reuse internal arena storage across evaluations, bind variables, set recursion/time limits, register custom Rust functions, and inspect structured `ValueRef` results without re-parsing JSON:

```rust
use jsonata_rs::{Context, Expression};

let expr = Expression::parse("$scale(value) + $bonus").unwrap();
let factor = 2.0;
let mut ctx = Context::new();
ctx.bind("bonus", 5)
    .register_function("scale", 1, move |ctx, args| {
        let n = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
        Ok(ctx.number(n * factor))
    });

let result = ctx.evaluate_json(&expr, r#"{ "value": 7 }"#).unwrap();
assert_eq!(result.as_f64(), Some(19.0));
```

To install the CLI, enable the optional `cli` feature.

```
# cargo install jsonata-rs --features cli

# jsonata "1 + 1"
2

# jsonata '"Hello, " & name & "!"' '{ "name": "world" }'
"Hello, world!"
```

The expression and input can be specified on the command line, which requires manual escaping. Alternatively, they can be provided from files. Here's the `--help` output:

```
# jsonata --help
jsonata-rs
A command line JSON processor using JSONata

USAGE:
    jsonata [FLAGS] [OPTIONS] [ARGS]

FLAGS:
    -a, --ast        Parse the given expression, print the AST and exit
    -h, --help       Prints help information
    -V, --version    Prints version information

OPTIONS:
    -e, --expr-file <expr-file>      File containing the JSONata expression to evaluate (overrides expr on command line)
    -i, --input-file <input-file>    Input JSON file (if not specified, STDIN)

ARGS:
    <expr>     JSONata expression to evaluate
    <input>    JSON input
```

## Missing (but planned) features

There are several JSONata features which are not yet implemented:

- Many built-in [functions are missing](https://github.com/Stedi/jsonata-rs/tree/main/tests/testsuite/skip)
- Parent operator
- Regular expressions
- Partial function application

## Tests

A [daily workflow](tests/testsuite/TESTSUITE.md#sync-upstream-releases) opens or refreshes a PR for new JSONata test suite releases.

Run the reference JSONata test suite with:

```bash
cargo test testsuite
```

`tests/testsuite/groups` contains active fixtures. Cargo ignores fixtures in `tests/testsuite/skip` by default. See [how the upstream suite is updated](tests/testsuite/TESTSUITE.md#sync-upstream-releases).

### Mutation testing

Install [cargo-mutants](https://mutants.rs/) with `cargo install --locked cargo-mutants` (tested with 27.1.0). Optionally install [kache](https://ninja.kunobi.com/docs/kache/getting-started/mutation-testing); `scripts/mutants` uses it as `RUSTC_WRAPPER` automatically when present and `RUSTC_WRAPPER` is unset (set `RUSTC_WRAPPER=""` to opt out). Run `just mutants` for the full suite, `just mutants 'fn_split'` to match mutation names with a regular expression, or `just mutants-diff` (or `./scripts/mutants --in-diff <file>`) to mutate only changed lines. The default is eight workers sharing 14 Cargo job slots with a 30s per-mutant test timeout (`MUTANTS_TIMEOUT`). For a smaller machine, try `CARGO_MUTANTS_JOBS=2 MUTANTS_TASKS=4 just mutants`.

Pull requests and merge queue runs execute `./scripts/mutants --in-diff` automatically as part of the required `build` workflow in `.github/workflows/rust.yaml`, using `kache` to reuse compiled builds across runs.

The library pass compiles unit tests and an in-process fail-fast fixture runner into one executable in a temporary copy (without CLI or build-script dependencies). It runs unit tests first, then ordinary fixtures interleaved across groups with cached datasets, then four expensive fixtures in parallel. The CLI pass runs only when the pattern matches `src/bin/**`, testing `--bins` and any non-`testsuite` integration tests. Both passes return a nonzero status for missed mutations or timeouts. Inspect `target/mutants/{lib,bin}/mutants.out/` for results and logs. To reproduce a finding with the normal targets, run `cargo mutants --re 'fn_split'`.
## Development status and goals

### Status

There are several issues to be resolved:

- There are still a few missing features. We're aiming for feature parity with the reference implementation wherever feasible.
- We have made a couple of optimization passes, but there are still opportunities for improvement.
- The internal evaluator code could be more Rust-idiomatic in some places.

### Goals

- Feature-parity with the reference implementation (within reason)
- Clean API and idiomatic code (i.e. make the easy things easy and the complex possible)
- Well-documented for users and easy to onboard for contributors
- Efficient and optimized with minimal low-hanging fruit.

## Contribution

We welcome community contributions and pull requests.

## License

This project is licensed under the Apache-2.0 License. Any code you submit will be released under that license.
