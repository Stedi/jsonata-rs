use jsonata_rs::{Context, Expression};

#[test]
fn sort_large_array_does_not_stack_overflow() {
    let count = 20_000usize;
    let mut json = String::with_capacity(count * 6 + 2);
    json.push('[');
    for (i, n) in (0..count).rev().enumerate() {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&n.to_string());
    }
    json.push(']');

    let expr = Expression::parse("$sort($arr)").unwrap();
    let mut ctx = Context::new();
    ctx.bind_json("arr", &json).unwrap();
    let result = ctx.evaluate_empty(&expr).unwrap();

    assert_eq!(result.len(), count);
    assert_eq!(result.get_index(0).and_then(|v| v.as_f64()), Some(0.0));
    assert_eq!(
        result.get_index(count - 1).and_then(|v| v.as_f64()),
        Some((count - 1) as f64)
    );
}

#[test]
fn reverse_wraps_scalar_and_requires_argument() {
    let mut ctx = Context::new();
    for (expr_src, expected) in [
        ("$reverse(1)", "[1]"),
        (r#"$reverse("abc")"#, r#"["abc"]"#),
        (r#"$reverse({"a":1})"#, r#"[{"a":1}]"#),
        ("$reverse(null)", "[null]"),
        ("$reverse(true)", "[true]"),
        ("$reverse([])", "[]"),
        ("$reverse([1..3])", "[3,2,1]"),
    ] {
        let expr = Expression::parse(expr_src).unwrap();
        let out = ctx.evaluate_json(&expr, "{}").unwrap();
        assert_eq!(out.to_json().as_deref(), Some(expected), "for {expr_src}");
    }

    let undef = Expression::parse("$reverse(missing)").unwrap();
    assert!(ctx.evaluate_json(&undef, "{}").unwrap().is_undefined());

    let missing_arg = Expression::parse("$reverse()").unwrap();
    let err = ctx.evaluate_json(&missing_arg, "{}").unwrap_err();
    assert_eq!(err.code(), "T0410");
}

#[test]
fn builtin_argument_validation_and_implicit_context() {
    let mut ctx = Context::new();

    // $boolean() and $not() with 0 args inspect implicit context
    for (expr_src, input, expected) in [
        ("$boolean()", r#"{"k":1}"#, "true"),
        ("$boolean()", "{}", "false"),
        ("$count()", "[3,1,2]", "3"),
        ("$count()", r#"{"k":1}"#, "1"),
        ("items.$count()", r#"{"items":[{"x":1},{"x":2}]}"#, "[1,1]"),
        ("$not()", r#"{"k":1}"#, "false"),
        ("$not()", "{}", "true"),
        ("a.$boolean()", r#"{"a":{"k":1}}"#, "true"),
        ("a.$not()", r#"{"a":{"k":1}}"#, "false"),
    ] {
        let expr = Expression::parse(expr_src).unwrap();
        let out = ctx.evaluate_json(&expr, input).unwrap();
        assert_eq!(
            out.to_json().as_deref(),
            Some(expected),
            "for {expr_src} on {input}"
        );
    }

    // $lookup with undefined key returns undefined
    let lookup_undef = Expression::parse(r#"$lookup({"a": 1}, missing)"#).unwrap();
    assert!(ctx
        .evaluate_json(&lookup_undef, "{}")
        .unwrap()
        .is_undefined());

    // Required argument checks (T0410) and $merge element type check (T0412)
    for (expr_src, expected_code) in [
        ("$count(1, 2)", "T0410"),
        ("$lookup()", "T0410"),
        (r#"$lookup({"a": 1})"#, "T0410"),
        ("$merge()", "T0410"),
        ("$append()", "T0410"),
        ("$append(1)", "T0410"),
        ("$max()", "T0410"),
        ("$min()", "T0410"),
        (r#"$merge([{"a": 1}, 2])"#, "T0412"),
        ("$merge(123)", "T0412"),
    ] {
        let expr = Expression::parse(expr_src).unwrap();
        let err = ctx.evaluate_json(&expr, "{}").unwrap_err();
        assert_eq!(
            err.code(),
            expected_code,
            "expected {expected_code} for {expr_src}, got {err}"
        );
    }
}
