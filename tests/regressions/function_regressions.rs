use bumpalo::Bump;
use jsonata_rs::{ArrayFlags, JsonAta, Value};

#[test]
fn boolean_of_value_range() {
    let arena = Bump::new();

    for (start, end, expected) in [(0, 0, false), (1, 1, true), (0, 1, true), (-1, 0, true)] {
        let jsonata = JsonAta::new("$boolean($r)", &arena).unwrap();
        jsonata.assign_var("r", Value::range(&arena, start, end));
        let result = jsonata.evaluate(None, None).unwrap();
        assert_eq!(
            result.as_bool(),
            expected,
            "expected $boolean({start}..{end}) == {expected}"
        );
    }
}

#[test]
fn sort_large_array_does_not_stack_overflow() {
    let arena = Bump::new();
    let count = 20_000usize;
    let arr = Value::array_with_capacity(&arena, count, ArrayFlags::empty());
    for n in (0..count).rev() {
        arr.push(Value::number(&arena, n as f64));
    }

    let jsonata = JsonAta::new("$sort($arr)", &arena).unwrap();
    jsonata.assign_var("arr", arr);
    let result = jsonata.evaluate(None, None).unwrap();

    assert_eq!(result.len(), count);
    assert_eq!(result.get_member(0).as_f64(), 0.0);
    assert_eq!(result.get_member(count - 1).as_f64(), (count - 1) as f64);
}

#[test]
fn range_values_work_with_reduce_zip_sort_and_single() {
    let arena = Bump::new();

    let reduce = JsonAta::new("$reduce($r, function($a, $b) { $a + $b })", &arena).unwrap();
    reduce.assign_var("r", Value::range(&arena, 1, 4));
    assert_eq!(reduce.evaluate(None, None).unwrap().as_f64(), 10.0);

    let zip = JsonAta::new("$zip($r, [\"a\", \"b\"])", &arena).unwrap();
    zip.assign_var("r", Value::range(&arena, 1, 3));
    let zipped = zip.evaluate(None, None).unwrap();
    assert_eq!(zipped.len(), 2);
    assert_eq!(zipped.get_member(0).get_member(0).as_f64(), 1.0);
    assert_eq!(zipped.get_member(0).get_member(1).as_str(), "a");
    assert_eq!(zipped.get_member(1).get_member(0).as_f64(), 2.0);
    assert_eq!(zipped.get_member(1).get_member(1).as_str(), "b");

    let sort = JsonAta::new("$sort($r, function($a, $b) { $a < $b })", &arena).unwrap();
    sort.assign_var("r", Value::range(&arena, 1, 3));
    let sorted = sort.evaluate(None, None).unwrap();
    assert_eq!(sorted.len(), 3);
    assert_eq!(sorted.get_member(0).as_f64(), 3.0);
    assert_eq!(sorted.get_member(2).as_f64(), 1.0);

    let single = JsonAta::new("$single($r, function($x) { $x = 2 })", &arena).unwrap();
    single.assign_var("r", Value::range(&arena, 1, 3));
    assert_eq!(single.evaluate(None, None).unwrap().as_f64(), 2.0);
}

#[test]
fn reverse_wraps_scalar_and_requires_argument() {
    let arena = Bump::new();
    for (expr_src, expected) in [
        ("$reverse(1)", "[1]"),
        (r#"$reverse("abc")"#, r#"["abc"]"#),
        (r#"$reverse({"a":1})"#, r#"[{"a":1}]"#),
        ("$reverse(null)", "[null]"),
        ("$reverse(true)", "[true]"),
        ("$reverse([])", "[]"),
        ("$reverse([1..3])", "[3,2,1]"),
    ] {
        let jsonata = JsonAta::new(expr_src, &arena).unwrap();
        let out = jsonata.evaluate(Some("{}"), None).unwrap();
        assert_eq!(out.serialize(false), expected, "for {expr_src}");
    }

    let undef = JsonAta::new("$reverse(missing)", &arena).unwrap();
    assert!(undef.evaluate(Some("{}"), None).unwrap().is_undefined());

    let missing_arg = JsonAta::new("$reverse()", &arena).unwrap();
    let err = missing_arg.evaluate(Some("{}"), None).unwrap_err();
    assert_eq!(err.code(), "T0410");
}

#[test]
fn builtin_argument_validation_context_and_range_support() {
    let arena = Bump::new();

    // $count and $append handle Value::Range directly without miscounting or panicking
    let count_range = JsonAta::new("$count($r)", &arena).unwrap();
    count_range.assign_var("r", Value::range(&arena, 1, 5));
    assert_eq!(count_range.evaluate(None, None).unwrap().as_f64(), 5.0);

    let append_range = JsonAta::new("$append($r, 9)", &arena).unwrap();
    append_range.assign_var("r", Value::range(&arena, 1, 3));
    assert_eq!(
        append_range.evaluate(None, None).unwrap().serialize(false),
        "[1,2,3,9]"
    );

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
        let expr = JsonAta::new(expr_src, &arena).unwrap();
        let out = expr.evaluate(Some(input), None).unwrap();
        assert_eq!(out.serialize(false), expected, "for {expr_src} on {input}");
    }

    // $lookup with undefined key returns undefined
    let lookup_undef = JsonAta::new(r#"$lookup({"a": 1}, missing)"#, &arena).unwrap();
    assert!(lookup_undef
        .evaluate(Some("{}"), None)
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
        let expr = JsonAta::new(expr_src, &arena).unwrap();
        let err = expr.evaluate(Some("{}"), None).unwrap_err();
        assert_eq!(
            err.code(),
            expected_code,
            "expected {expected_code} for {expr_src}, got {err}"
        );
    }
}
