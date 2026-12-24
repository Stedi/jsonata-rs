# jsonata-rs

[<img alt="crates.io" src="https://img.shields.io/crates/v/jsonata-rs?logo=rust&style=for-the-badge" height=22>](https://crates.io/crates/jsonata-rs)
[<img alt="docs.rs" src="https://img.shields.io/docsrs/jsonata-rs?label=docs.rs&logo=docs.rs&style=for-the-badge" height=22>](https://docs.rs/jsonata-rs)
[<img alt="JSONata tests" src="https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FStedi%2Fjsonata-rs%2Fbadges%2Ftestsuite.json&style=for-the-badge" height=22>](https://github.com/Stedi/jsonata-rs/tree/main/tests/testsuite)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/Stedi/jsonata-rs/badge)](https://scorecard.dev/viewer/?uri=github.com/Stedi/jsonata-rs)

Query and transform JSON with [JSONata](https://docs.jsonata.org/overview.html) in Rust or on the command line.
Before 1.0, minor releases can introduce breaking changes to the [Rust API](https://docs.rs/jsonata-rs/).

## jsonata-js compatibility

We aim to match the results and errors of the [JSONata reference implementation](https://github.com/jsonata-js/jsonata).
A [daily workflow](https://github.com/Stedi/jsonata-rs/blob/main/.github/workflows/sync-jsonata.yml) checks for upstream releases and opens or updates a pull request with new tests.

`cargo test testsuite` runs the [upstream tests](https://github.com/Stedi/jsonata-rs/blob/main/tests/testsuite/TESTSUITE.md) in `tests/testsuite/groups/`.
If the test runner can't check an assertion, the importer puts the case in `tests/testsuite/skip/` and records why in `skipReason`.
Cargo ignores those cases by default.

## Rust

```sh
cargo add jsonata-rs
```

This expression calculates an order total. Parse it once and reuse it across orders, even on different threads.

```rust
use jsonata_rs::Expression;

let expr = Expression::parse("$sum(items.(price * quantity))").unwrap();
let input = r#"{
	"items": [
		{"price": 3, "quantity": 4},
		{"price": 10, "quantity": 3}
	]
}"#;

let total = expr.evaluate_json(input).unwrap();
assert_eq!(total.as_deref(), Some("42"));
```

`Expression::evaluate_json` returns serialized JSON as `Ok(Some(json))`, including for JSON `null`.
It returns `Ok(None)` for JSONata `undefined`, for example when a field is missing.

### Bind variables and read results

Use a [`Context`](https://docs.rs/jsonata-rs/latest/jsonata_rs/struct.Context.html) to pass Rust values into an expression.
To bind `$budget`, pass `"budget"` to `bind`.

```rust
use jsonata_rs::{Context, Expression};

let expr = Expression::parse("items[price <= $budget].name").unwrap();
let input = r#"{
	"items": [
		{"name": "pen", "price": 2},
		{"name": "notebook", "price": 8}
	]
}"#;

let mut ctx = Context::new();
ctx.bind("budget", 5);

let result = ctx.evaluate_json(&expr, input).unwrap();
assert_eq!(result.as_str(), Some("pen"));
```

`Context::evaluate_json` returns a [`ValueRef`](https://docs.rs/jsonata-rs/latest/jsonata_rs/struct.ValueRef.html) that borrows from the context.
Call `result.to_json()` to keep an owned copy across evaluations.

You can also [register Rust functions](https://docs.rs/jsonata-rs/latest/jsonata_rs/struct.Context.html#method.register_function) and set time and recursion limits on the context.

## Command line

```sh
cargo install jsonata-rs --features cli
jsonata '$sum(items.price)' '{"items": [{"price": 12}, {"price": 30}]}'
# 42
```

To read from files, use `--expr-file PATH` for the expression and `--input-file PATH` for the JSON.
If you omit the input, `jsonata` uses `{}`.

## Performance

Considerable effort has been made to reduce the time and memory needed to evaluate JSONata expressions.

On large inputs, `evaluate_json` can [skip allocating values for unused fields](https://github.com/Stedi/jsonata-rs/pull/260) while still validating the entire document.

`jsonata-rs` runs on a single core. On native targets, it can [use multiple cores](https://github.com/Stedi/jsonata-rs/pull/349) to filter large arrays, find nested fields, and write compact JSON.

The [benchmarks](https://github.com/Stedi/jsonata-rs/tree/main/benchmarks) compare jsonata-rs, jsonata-js, gnata, and jsonata-core on the same workloads.

## Contributing

- Run `cargo test --all-features` to test the library and CLI.
- Add regression cases to [`tests/customsuite`](https://github.com/Stedi/jsonata-rs/tree/main/tests/customsuite).
- Run `just mutants-diff` to check changes since `origin/main` with [cargo-mutants](https://mutants.rs/).

## Release notes

See [GitHub Releases](https://github.com/Stedi/jsonata-rs/releases) for release notes.

## License

[Apache-2.0](https://github.com/Stedi/jsonata-rs/blob/main/LICENSE-APACHE) applies to the project and all contributions.
