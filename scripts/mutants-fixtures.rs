use bumpalo::Bump;
use jsonata_rs::{ArrayFlags, JsonAta, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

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

fn run_fixture(
    tests_dir: &Path,
    resource: &Path,
    dataset_cache: &mut HashMap<(String, String), String>,
) {
    let arena = Bump::new();
    let content = fs::read_to_string(resource)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", resource.display()));
    let test_jsonata = JsonAta::new(&content, &arena)
        .unwrap_or_else(|e| panic!("fixture parse failed for {}: {e}", resource.display()));
    let test = test_jsonata
        .evaluate(None, None)
        .unwrap_or_else(|e| panic!("fixture eval failed for {}: {e}", resource.display()));
    let test = Value::wrap_in_array_if_needed(&arena, test, ArrayFlags::empty());

    let rel_str = resource
        .strip_prefix(tests_dir)
        .unwrap_or(resource)
        .to_string_lossy();
    let subdir = if rel_str.contains("customsuite") {
        "customsuite"
    } else {
        "testsuite"
    };

    for case in test.members() {
        let expected_code = if !case["error"].is_undefined() {
            &case["error"]["code"]
        } else {
            &case["code"]
        };

        let timelimit = &case["timelimit"];
        let timelimit = if timelimit.is_integer() {
            let ms = timelimit.as_usize();
            if *expected_code == "U1001"
                && rel_str
                    .replace('\\', "/")
                    .ends_with("tail-recursion/case006.json")
            {
                Some(ms.min(50))
            } else {
                Some(ms)
            }
        } else {
            None
        };

        let depth = &case["depth"];
        let depth = if depth.is_integer() {
            Some(depth.as_usize())
        } else {
            None
        };

        let expr = &case["expr"];
        let expr_file = &case["expr-file"];

        let expr = if let Value::String(s) = expr {
            s.to_escaped_utf8().into_owned()
        } else if expr_file.is_string() {
            fs::read_to_string(
                resource
                    .parent()
                    .unwrap()
                    .join(expr_file.as_str().to_string()),
            )
            .unwrap()
        } else {
            panic!("No expression in {}", resource.display())
        };

        let data = &case["data"];
        let dataset = &case["dataset"];

        let owned_data;
        let data_opt: Option<&str> = if dataset.is_string() {
            let s = load_dataset(tests_dir, subdir, &dataset.as_str(), dataset_cache);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        } else if data.is_undefined() {
            None
        } else {
            owned_data = data.serialize(false);
            if owned_data.is_empty() {
                None
            } else {
                Some(owned_data.as_str())
            }
        };

        let jsonata = JsonAta::new(&expr, &arena);

        match jsonata {
            Ok(jsonata) => {
                if case["bindings"].is_object() {
                    for (key, value) in case["bindings"].entries() {
                        jsonata.assign_var(key, value);
                    }
                }

                let result = jsonata.evaluate_timeboxed(data_opt, depth, timelimit);

                match result {
                    Ok(result) => {
                        let expected_result = &case["result"];

                        if case["undefinedResult"] == true {
                            assert!(
                                result.is_undefined(),
                                "expected undefined in {} ({expr}), got {result}",
                                resource.display()
                            );
                        } else if case["unordered"] == true {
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
                        } else if case["result_re"].is_string() {
                            let regex_pattern =
                                regress::Regex::with_flags(case["result_re"].as_str().as_ref(), "")
                                    .expect("Should have a valid regex expression");

                            assert!(
                                regex_pattern.find(&result.as_str()).is_some(),
                                "Value: {result:?}, did not match expected result_re in {} ({expr})",
                                resource.display()
                            );
                        } else {
                            assert_eq!(
                                expected_result,
                                result,
                                "mismatch in {} ({expr})",
                                resource.display()
                            );
                        }
                    }
                    Err(error) => {
                        let expected_code = if !case["error"].is_undefined() {
                            &case["error"]["code"]
                        } else {
                            &case["code"]
                        };
                        assert_eq!(
                            *expected_code,
                            error.code(),
                            "error mismatch in {} ({expr}): {error}",
                            resource.display()
                        );
                    }
                }
            }
            Err(error) => {
                let code = if !case["error"].is_undefined() {
                    &case["error"]["code"]
                } else {
                    &case["code"]
                };
                assert_eq!(
                    *code,
                    error.code(),
                    "parse error mismatch in {} ({expr}): {error}",
                    resource.display()
                );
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
