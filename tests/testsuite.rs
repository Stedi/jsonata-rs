#![cfg(test)]

use bumpalo::Bump;
use jsonata_rs::{ArrayFlags, Error, JsonAta, Value};
use std::collections::HashMap;
use std::fs;
use std::path;
use std::sync::{Mutex, OnceLock};

include!(concat!(env!("OUT_DIR"), "/generated_tests.rs"));

const TAIL_RECURSION_TIMEOUT_FIXTURE: &str = "tail-recursion/case006.json";
const TAIL_RECURSION_TIMEOUT_CAP_MS: usize = 50;

fn load_dataset(subdir: &str, name: &str) -> String {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (subdir.to_string(), name.to_string());
    if let Some(cached) = cache.lock().unwrap().get(&key) {
        return cached.clone();
    }
    let dataset = format!("tests/{subdir}/datasets/{name}.json");
    let content = fs::read_to_string(&dataset).unwrap();
    cache.lock().unwrap().insert(key, content.clone());
    content
}

fn assert_error(case: &Value<'_>, error: &Error, expr: &str) {
    let expected_code = if case["error"]["code"].is_undefined() {
        &case["code"]
    } else {
        &case["error"]["code"]
    };
    assert_eq!(
        *expected_code,
        error.code(),
        "Unexpected error code for {expr}: {error}"
    );

    if !case["token"].is_undefined() {
        assert_eq!(
            Some(case["token"].as_str().as_ref()),
            error.token(),
            "Unexpected error token for {expr}: {error:?}"
        );
    }

    if case["error"].is_object() {
        for (key, expected) in case["error"].entries() {
            match key.as_str() {
                "code" => {
                    assert_eq!(
                        expected.as_str().as_ref(),
                        error.code(),
                        "Unexpected error.code for {expr}: {error:?}"
                    );
                }
                "token" => {
                    assert_eq!(
                        Some(expected.as_str().as_ref()),
                        error.token(),
                        "Unexpected error.token for {expr}: {error:?}"
                    );
                }
                "position" => {
                    assert_eq!(
                        Some(expected.as_usize()),
                        error.position(),
                        "Unexpected error.position for {expr}: {error:?}"
                    );
                }
                "message" => {
                    assert_eq!(
                        expected.as_str().as_ref(),
                        error.message(),
                        "Unexpected error.message for {expr}: {error:?}"
                    );
                }
                "index" => {
                    assert_eq!(
                        Some(expected.as_usize()),
                        error.index(),
                        "Unexpected error.index for {expr}: {error:?}"
                    );
                }
                "functionName" => {
                    assert_eq!(
                        Some(expected.as_str().as_ref()),
                        error.function_name(),
                        "Unexpected error.functionName for {expr}: {error:?}"
                    );
                }
                "value" => {
                    assert_eq!(
                        Some(expected.serialize(false)),
                        error.value_json(),
                        "Unexpected error.value for {expr}: {error:?}"
                    );
                }
                other => {
                    panic!("Unsupported error assertion field `{other}` in test case for {expr}");
                }
            }
        }
    }
}

fn test_case(resource: &str) {
    let arena = Bump::new();
    let test_jsonata = JsonAta::new(
        &fs::read_to_string(path::Path::new(resource)).unwrap(),
        &arena,
    )
    .unwrap();
    let test = test_jsonata.evaluate(None, None).unwrap();
    let test = Value::wrap_in_array_if_needed(&arena, test, ArrayFlags::empty());

    for case in test.members() {
        let expected_code = if case["error"]["code"].is_undefined() {
            &case["code"]
        } else {
            &case["error"]["code"]
        };

        let timelimit = &case["timelimit"];
        let timelimit = if timelimit.is_integer() {
            let ms = timelimit.as_usize();
            if resource
                .replace('\\', "/")
                .ends_with(TAIL_RECURSION_TIMEOUT_FIXTURE)
            {
                Some(ms.min(TAIL_RECURSION_TIMEOUT_CAP_MS))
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
                path::Path::new(resource)
                    .parent()
                    .unwrap()
                    .join(expr_file.as_str().to_string()),
            )
            .unwrap()
        } else {
            panic!("No expression")
        };

        let data = &case["data"];
        let dataset = &case["dataset"];

        let data = if dataset.is_string() {
            let subdir = if resource.contains("customsuite") {
                "customsuite"
            } else {
                "testsuite"
            };
            load_dataset(subdir, &dataset.as_str())
        } else if data.is_undefined() {
            String::new()
        } else {
            data.serialize(false)
        };

        let jsonata = JsonAta::new(&expr, &arena);

        match jsonata {
            Ok(jsonata) => {
                if case["bindings"].is_object() {
                    for (key, value) in case["bindings"].entries() {
                        jsonata.assign_var(key, value);
                    }
                }

                let data = if data.is_empty() {
                    None
                } else {
                    Some(data.as_str())
                };

                let result = jsonata.evaluate_timeboxed(data, depth, timelimit);

                match result {
                    Ok(result) => {
                        // A case that expects an error must not pass by evaluating to undefined.
                        assert!(
                            expected_code.is_undefined(),
                            "Expected error {expected_code} for {expr}, got {result:?}",
                        );
                        let expected_result = &case["result"];

                        if case["undefinedResult"] == true {
                            assert!(result.is_undefined());
                        } else if case["unordered"] == true {
                            assert!(expected_result.is_array());
                            assert!(result.is_array());
                            let mut unmatched: Vec<_> = result.members().collect();
                            assert_eq!(expected_result.len(), unmatched.len());
                            for expected_member in expected_result.members() {
                                let index = unmatched
                                    .iter()
                                    .position(|member| *member == expected_member)
                                    .expect("Missing expected array member");
                                unmatched.swap_remove(index);
                            }
                        } else if case["result_re"].is_string() {
                            // Ability to define a regular expression to match the result. This strategy is useful
                            // to validate the result of an expression that's not deterministic (like the $millis() function).
                            let regex_pattern =
                                regress::Regex::with_flags(case["result_re"].as_str().as_ref(), "")
                                    .expect("Should have a valid regex expression");

                            assert!(
                                regex_pattern.find(&result.as_str()).is_some(),
                                "Value: {result:?}, did not match expected result_re",
                            );
                        } else {
                            assert_eq!(expected_result, result, "Unexpected result for {expr}");
                        }
                    }
                    Err(error) => {
                        assert_error(case, &error, &expr);
                    }
                }
            }
            Err(error) => {
                assert_error(case, &error, &expr);
            }
        }
    }
}
