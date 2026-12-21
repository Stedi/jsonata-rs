# Jsonata Test Suite

> Note: this directory is a fork from the `jsonata-js` repo here: [jsonata-js/jsonata](https://github.com/jsonata-js/jsonata/tree/master/test/test-suite)

The data contained in this directory is an attempt at a language neutral
test suite for `jsonata`. The original test suite (written in Javascript)
was transformed into a series of JSON files.

## `datasets` directory

The `datasets` directory contains a set of JSON files.  Each file represents
potential input data to a `jsonata` test.  The point of putting this input in
named files is so that it can be re-used (rather than repeated) by different
test cases.

## `groups/<groupname>/case###.json`

Each `<groupname>` directory is a bundle of test cases related to a given 
topic.  Inside each of those directories are JSON files that represent
individual test cases.  Each JSON file contains a test case and each test
case includes the following fields:

* `expr`: The `jsonata` expression to be evaluated.
* `data` or `dataset`: If `data` is defined, use the value of the `data` field
  as the input data for the test case.  Otherwise, the `dataset` field contains
  the name of the dataset (in the `datasets` directory) to use as input data.
  If value of the `dataset` field is `null`, then use `undefined` as the input
  data when evaluating the `jsonata` expression.
* `timelimit`: If a timelimit should be imposed on the test, this specifies the
  timelimit in milliseconds.
* `depth`: If the depth of evaluation should be limited, this specifies the depth.
* `bindings`: Any variable bindings to be applied when evaluating the expression.

In addition, (exactly) one of the following fields is specified for each test case:

* `result`: The expected result of evaluation (if defined)
* `undefinedResult`: A flag indicating the expected result of evaluation will be `undefined`
* `code`: The code associated with the exception that is expected to be thrown when either compiling the expression or evaluating it

If the `code` field is present, an optional `token` field may also be present indicating which token token the exception
should be associated with.

## Sync upstream releases

The [daily workflow](../../.github/workflows/sync-jsonata.yml) compares the latest JSONata release with the tag and commit in `tests/testsuite/UPSTREAM` on `main`. Until the full import merges, each run regenerates a single PR on `automation/sync-jsonata` from the latest `main`. The run summary links to that PR.

- New cases go in `groups/` so the PR's native Rust and WASI checks expose regressions. Fix failures in separate PRs, then rerun the workflow after those fixes merge. The workflow replaces edits made directly on the automation branch.
- The importer puts a case in `skip/` only when the harness cannot check an assertion. It records the reason in `skipReason`. Existing cases keep their classification. Document any deliberate skip in the fixture.
- If upstream changes an existing expectation, dataset or expression file, the import stops. Reconcile the difference on `main` before retrying.

To reproduce the import locally, use a clean checkout and the desired upstream tag.

```sh
git clone --depth 1 --branch v2.3.3 https://github.com/jsonata-js/jsonata.git /tmp/jsonata-upstream
cargo xtask sync-jsonata /tmp/jsonata-upstream v2.3.3
```

Test the importer with `cargo test --locked --manifest-path xtask/Cargo.toml`.
