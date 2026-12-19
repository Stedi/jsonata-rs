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

The **Sync upstream JSONata** workflow checks the latest stable GitHub release daily. You can also run it from the Actions tab. Once GitHub verifies the signature on the fixture commit, the workflow creates `automation/jsonata-upstream/<tag>` and links to it in the run summary. Reruns leave existing branches untouched.

New cases that pass both native Rust and WASI go in `groups`. A failing case for an implemented built-in also goes in `groups`. The workflow checks the existing suite before publishing the update branch. It then runs the updated suite on both targets so failures in the new fixtures appear in the workflow run.

The importer identifies a built-in from the case's `function` field, its group name, or a call at the start of the expression. Other failures and assertions the Rust test suite cannot check go in `skip`.

In `Stedi/jsonata-rs`, the workflow opens one issue per affected built-in after publishing the branch. It comments on the open sync issue when additional cases fail. Each report links to the release, the run summary and one example. The workflow uses a hidden marker to recognize cases already reported, including those on closed issues. Rerun an interrupted workflow to finish reporting. Local imports never open issues.

The importer preserves existing cases in both directories. It appends new cases from an existing fixture to a sibling `*.upstream.json` file. `UPSTREAM.md` records the release commit, built-in functions missing in Rust, and existing cases whose expected results changed upstream. If upstream changes a shared dataset or expression file, the import stops and names the file to reconcile.

To reproduce the import in a clean local checkout, install Wasmtime and the Rust WASI target. Run the importer from the repository root with a checked-out upstream release tag.

```sh
rustup target add wasm32-wasip1
git clone --depth 1 --branch v2.3.3 https://github.com/jsonata-js/jsonata.git /tmp/jsonata-upstream
cargo xtask sync-jsonata /tmp/jsonata-upstream v2.3.3
```

Run `cargo test --locked --manifest-path xtask/Cargo.toml` to test the importer independently of the JSONata suite.
