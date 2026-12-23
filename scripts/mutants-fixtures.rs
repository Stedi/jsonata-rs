use jsonata_rs::{Context, Error, Expression, ValueRef};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SLOW_SUFFIXES: [&str; 4] = [
    "testsuite/groups/range-operator/case021.json",
    "testsuite/groups/range-operator/case024.json",
    "testsuite/groups/flattening/large.json",
    "customsuite/function-pad/limit.json",
];

fn collect_fixtures(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read fixture dir {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();

    for path in entries {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if name == "skip" || name == "datasets" {
                continue;
            }
            collect_fixtures(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
            out.push(path);
        }
    }
}

fn is_slow(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('\\', "/");
    SLOW_SUFFIXES.iter().any(|suffix| s.ends_with(suffix))
}

fn interleave_by_group(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut groups: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for path in paths {
        let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        groups.entry(parent).or_default().push(path);
    }

    let mut ordered = Vec::new();
    let mut idx = 0;
    loop {
        let mut pushed = false;
        for files in groups.values() {
            if let Some(file) = files.get(idx) {
                ordered.push(file.clone());
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
        idx += 1;
    }
    ordered
}

fn load_dataset<'a>(
    tests_dir: &Path,
    subdir: &str,
    dataset: &str,
    cache: &'a mut HashMap<(String, String), String>,
) -> &'a str {
    let key = (subdir.to_string(), dataset.to_string());
    cache.entry(key).or_insert_with(|| {
        let path = tests_dir
            .join(subdir)
            .join("datasets")
            .join(format!("{dataset}.json"));
        fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read dataset {}: {e}", path.display()))
    })
}

fn assert_error(resource: &Path, case: ValueRef<'_>, error: &Error, expr: &str) {
    let expected_code = case
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| case.get("code"))
        .and_then(ValueRef::as_str);
    assert_eq!(
        expected_code,
        Some(error.code()),
        "error mismatch in {} ({expr}): {error}",
        resource.display()
    );

    if let Some(token) = case.get("token") {
        assert_eq!(
            Some(token.as_str_lossy().expect("token must be string").as_ref()),
            error.token(),
            "error.token mismatch in {} ({expr}): {error:?}",
            resource.display()
        );
    }

    if let Some(err_obj) = case.get("error").filter(|e| e.is_object()) {
        for (key, expected) in err_obj.entries() {
            match key {
                "code" => {
                    assert_eq!(
                        expected.as_str(),
                        Some(error.code()),
                        "error.code mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "token" => {
                    assert_eq!(
                        Some(
                            expected
                                .as_str_lossy()
                                .expect("error.token must be string")
                                .as_ref()
                        ),
                        error.token(),
                        "error.token mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "position" => {
                    assert_eq!(
                        Some(
                            usize::try_from(
                                expected.as_u64().expect("error.position must be integer")
                            )
                            .expect("error.position must fit in usize")
                        ),
                        error.position(),
                        "error.position mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "message" => {
                    assert_eq!(
                        expected
                            .as_str_lossy()
                            .expect("error.message must be string")
                            .as_ref(),
                        error.message(),
                        "error.message mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "index" => {
                    assert_eq!(
                        Some(
                            usize::try_from(
                                expected.as_u64().expect("error.index must be integer")
                            )
                            .expect("error.index must fit in usize")
                        ),
                        error.index(),
                        "error.index mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "functionName" => {
                    assert_eq!(
                        Some(
                            expected
                                .as_str_lossy()
                                .expect("error.functionName must be string")
                                .as_ref()
                        ),
                        error.function_name(),
                        "error.functionName mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                "value" => {
                    assert_eq!(
                        expected.to_json(),
                        error.value_json(),
                        "error.value mismatch in {} ({expr}): {error:?}",
                        resource.display()
                    );
                }
                other => {
                    panic!(
                        "Unsupported error assertion field `{other}` in {} ({expr})",
                        resource.display()
                    );
                }
            }
        }
    }
}

fn run_fixture(
    tests_dir: &Path,
    resource: &Path,
    dataset_cache: &mut HashMap<(String, String), String>,
) {
    let mut fixture_ctx = Context::new();
    let content = fs::read_to_string(resource)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", resource.display()));
    let fixture_expr = Expression::parse(&content)
        .unwrap_or_else(|e| panic!("fixture parse failed for {}: {e}", resource.display()));
    let test = fixture_ctx
        .evaluate_empty(&fixture_expr)
        .unwrap_or_else(|e| panic!("fixture eval failed for {}: {e}", resource.display()));
    let cases: Vec<ValueRef<'_>> = if test.is_array() {
        test.members().collect()
    } else {
        vec![test]
    };

    let rel_str = resource
        .strip_prefix(tests_dir)
        .unwrap_or(resource)
        .to_string_lossy();
    let subdir = if rel_str.contains("customsuite") {
        "customsuite"
    } else {
        "testsuite"
    };

    let mut eval_ctx = Context::new();
    for case in cases {
        let expected_code = case
            .get("error")
            .and_then(|e| e.get("code"))
            .or_else(|| case.get("code"))
            .and_then(ValueRef::as_str);
        let timelimit = case.get("timelimit").and_then(ValueRef::as_u64).map(|ms| {
            let capped = if expected_code == Some("U1001")
                && rel_str
                    .replace('\\', "/")
                    .ends_with("tail-recursion/case006.json")
            {
                ms.min(50)
            } else {
                ms
            };
            Duration::from_millis(capped)
        });
        let depth = case
            .get("depth")
            .and_then(ValueRef::as_u64)
            .and_then(|n| usize::try_from(n).ok());

        let expr = if let Some(expr) = case.get("expr").and_then(ValueRef::as_wtf8) {
            expr.to_escaped_utf8().into_owned()
        } else if let Some(expr_file) = case.get("expr-file").and_then(ValueRef::as_str) {
            fs::read_to_string(resource.parent().unwrap().join(expr_file)).unwrap()
        } else {
            panic!("No expression in {}", resource.display())
        };

        let owned_data;
        let data_opt: Option<&str> =
            if let Some(dataset) = case.get("dataset").and_then(ValueRef::as_str) {
                let s = load_dataset(tests_dir, subdir, dataset, dataset_cache);
                if s.is_empty() {
                    None
                } else {
                    Some(s)
                }
            } else if let Some(serialized) = case.get("data").and_then(ValueRef::to_json) {
                owned_data = serialized;
                if owned_data.is_empty() {
                    None
                } else {
                    Some(owned_data.as_str())
                }
            } else {
                None
            };

        let expected_code = case
            .get("error")
            .and_then(|e| e.get("code"))
            .or_else(|| case.get("code"))
            .and_then(ValueRef::as_str);

        match Expression::parse(&expr) {
            Ok(expression) => {
                eval_ctx.clear();
                eval_ctx.set_max_depth(depth).set_time_limit(timelimit);
                if let Some(bindings) = case.get("bindings").filter(|b| b.is_object()) {
                    for (key, value) in bindings.entries() {
                        eval_ctx.bind(key, value);
                    }
                }

                let result = match data_opt {
                    Some(input) => eval_ctx.evaluate_json(&expression, input),
                    None => eval_ctx.evaluate_empty(&expression),
                };

                match result {
                    Ok(result) => {
                        assert!(
                            expected_code.is_none(),
                            "expected error {expected_code:?} in {} ({expr}), got {result:?}",
                            resource.display()
                        );

                        if case.get("undefinedResult").and_then(ValueRef::as_bool) == Some(true) {
                            assert!(
                                result.is_undefined(),
                                "expected undefined in {} ({expr}), got {result}",
                                resource.display()
                            );
                        } else if case.get("unordered").and_then(ValueRef::as_bool) == Some(true) {
                            let expected_result = case.get("result").expect("missing result");
                            assert!(
                                expected_result.is_array(),
                                "expected array in {} ({expr})",
                                resource.display()
                            );
                            assert!(
                                result.is_array(),
                                "got non-array in {} ({expr}): {result}",
                                resource.display()
                            );
                            for expected_member in expected_result.members() {
                                let found = result.members().any(|m| m == expected_member);
                                assert!(
                                    found,
                                    "missing member {expected_member} in {} ({expr})",
                                    resource.display()
                                );
                            }
                        } else if let Some(pattern) =
                            case.get("result_re").and_then(ValueRef::as_str)
                        {
                            let regex_pattern = regress::Regex::with_flags(pattern, "")
                                .expect("Should have a valid regex expression");
                            let text = result.as_str().expect("expected string result");
                            assert!(
                                regex_pattern.find(text).is_some(),
                                "Value: {result:?}, did not match expected result_re in {} ({expr})",
                                resource.display()
                            );
                        } else if let Some(expected_result) = case.get("result") {
                            assert_eq!(
                                expected_result,
                                result,
                                "mismatch in {} ({expr})",
                                resource.display()
                            );
                        } else {
                            assert!(
                                result.is_undefined(),
                                "expected undefined in {} ({expr}), got {result}",
                                resource.display()
                            );
                        }
                    }
                    Err(error) => {
                        assert_error(resource, case, &error, &expr);
                    }
                }
            }
            Err(error) => {
                assert_error(resource, case, &error, &expr);
            }
        }
    }
}

#[test]
fn run_all_fixtures() {
    let tests_dir =
        PathBuf::from(std::env::var("JSONATA_TESTS_DIR").unwrap_or_else(|_| "tests".to_string()));

    let mut all = Vec::new();
    collect_fixtures(&tests_dir.join("testsuite"), &mut all);
    collect_fixtures(&tests_dir.join("customsuite"), &mut all);

    let (slow, ordinary): (Vec<_>, Vec<_>) = all.into_iter().partition(|p| is_slow(p));
    assert!(
        ordinary.len() + slow.len() >= 800,
        "expected >= 800 fixtures, found {}",
        ordinary.len() + slow.len()
    );

    let mut dataset_cache = HashMap::new();
    for path in interleave_by_group(ordinary) {
        run_fixture(&tests_dir, &path, &mut dataset_cache);
    }

    std::thread::scope(|s| {
        let handles: Vec<_> = slow
            .iter()
            .map(|path| {
                let tests_dir = &tests_dir;
                s.spawn(move || {
                    let mut local_cache = HashMap::new();
                    run_fixture(tests_dir, path, &mut local_cache);
                })
            })
            .collect();
        for handle in handles {
            if let Err(payload) = handle.join() {
                std::panic::resume_unwind(payload);
            }
        }
    });
}
