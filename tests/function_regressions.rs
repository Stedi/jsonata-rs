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
