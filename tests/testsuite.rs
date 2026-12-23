#![cfg(test)]

use jsonata_rs::{Context, Error, Expression, ValueRef};
use std::collections::HashMap;
use std::fs;
use std::path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

include!(concat!(env!("OUT_DIR"), "/generated_tests.rs"));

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

fn assert_error(case: ValueRef<'_>, error: &Error, expr: &str) {
    let expected_code = case
        .get("error")
        .and_then(|e| e.get("code"))
        .or_else(|| case.get("code"))
        .and_then(ValueRef::as_str);
    assert_eq!(
        expected_code,
        Some(error.code()),
        "Unexpected error code for {expr}: {error}"
    );

    if let Some(token) = case.get("token") {
        assert_eq!(
            Some(token.as_str_lossy().expect("token must be string").as_ref()),
            error.token(),
            "Unexpected error token for {expr}: {error:?}"
        );
    }

    if let Some(err_obj) = case.get("error").filter(|e| e.is_object()) {
        for (key, expected) in err_obj.entries() {
            match key {
                "code" => {
                    assert_eq!(
                        expected.as_str(),
                        Some(error.code()),
                        "Unexpected error.code for {expr}: {error:?}"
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
                        "Unexpected error.token for {expr}: {error:?}"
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
                        "Unexpected error.position for {expr}: {error:?}"
                    );
                }
                "message" => {
                    assert_eq!(
                        expected
                            .as_str_lossy()
                            .expect("error.message must be string")
                            .as_ref(),
                        error.message(),
                        "Unexpected error.message for {expr}: {error:?}"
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
                        "Unexpected error.index for {expr}: {error:?}"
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
                        "Unexpected error.functionName for {expr}: {error:?}"
                    );
                }
                "value" => {
                    assert_eq!(
                        expected.to_json(),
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
    let mut fixture_ctx = Context::new();
    let fixture_expr =
        Expression::parse(&fs::read_to_string(path::Path::new(resource)).unwrap()).unwrap();
    let test = fixture_ctx.evaluate_empty(&fixture_expr).unwrap();
    let cases: Vec<ValueRef<'_>> = if test.is_array() {
        test.members().collect()
    } else {
        vec![test]
    };

    let mut eval_ctx = Context::new();
    for case in cases {
        let timelimit = case
            .get("timelimit")
            .and_then(ValueRef::as_u64)
            .map(Duration::from_millis);
        let depth = case
            .get("depth")
            .and_then(ValueRef::as_u64)
            .and_then(|n| usize::try_from(n).ok());

        let expr = if let Some(expr) = case.get("expr").and_then(ValueRef::as_wtf8) {
            expr.to_escaped_utf8().into_owned()
        } else if let Some(expr_file) = case.get("expr-file").and_then(ValueRef::as_str) {
            fs::read_to_string(path::Path::new(resource).parent().unwrap().join(expr_file)).unwrap()
        } else {
            panic!("No expression")
        };

        let data = if let Some(dataset) = case.get("dataset").and_then(ValueRef::as_str) {
            let subdir = if resource.contains("customsuite") {
                "customsuite"
            } else {
                "testsuite"
            };
            load_dataset(subdir, dataset)
        } else {
            case.get("data")
                .and_then(ValueRef::to_json)
                .unwrap_or_default()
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

                let result = if data.is_empty() {
                    eval_ctx.evaluate_empty(&expression)
                } else {
                    eval_ctx.evaluate_json(&expression, &data)
                };

                match result {
                    Ok(result) => {
                        // A case that expects an error must not pass by evaluating to undefined.
                        assert!(
                            expected_code.is_none(),
                            "Expected error {expected_code:?} for {expr}, got {result:?}",
                        );

                        if case.get("undefinedResult").and_then(ValueRef::as_bool) == Some(true) {
                            assert!(
                                result.is_undefined(),
                                "Expected undefined for {expr}, got {result:?}"
                            );
                        } else if case.get("unordered").and_then(ValueRef::as_bool) == Some(true) {
                            let expected_result = case.get("result").expect("missing result");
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
                        } else if let Some(pattern) =
                            case.get("result_re").and_then(ValueRef::as_str)
                        {
                            // Ability to define a regular expression to match the result. This strategy is useful
                            // to validate the result of an expression that's not deterministic (like the $millis() function).
                            let regex_pattern = regress::Regex::with_flags(pattern, "")
                                .expect("Should have a valid regex expression");
                            let text = result.as_str().expect("Expected string result");
                            assert!(
                                regex_pattern.find(text).is_some(),
                                "Value: {result:?}, did not match expected result_re",
                            );
                        } else if let Some(expected_result) = case.get("result") {
                            assert_eq!(expected_result, result, "Mismatch for {expr}");
                        } else {
                            assert!(
                                result.is_undefined(),
                                "Expected undefined for {expr}, got {result:?}"
                            );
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
