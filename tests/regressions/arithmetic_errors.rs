use bumpalo::Bump;
use jsonata_rs::{Error, JsonAta};

#[test]
fn arithmetic_validates_operands_before_undefined_propagation() {
    let arena = Bump::new();

    for (expr, expected_op) in [
        ("$x + true", "+"),
        ("$x - true", "-"),
        ("$x * 'a'", "*"),
        ("$x / true", "/"),
        ("$x % true", "%"),
    ] {
        let jsonata = JsonAta::new(expr, &arena).unwrap();
        let err = jsonata.evaluate(Some("{}"), None).unwrap_err();
        assert!(
            matches!(err, Error::T2002RightSideNotNumber(_, ref op) if op == expected_op),
            "expected T2002 for `{expr}`, got {err:?}",
        );
    }

    for (expr, expected_op) in [
        ("true + $x", "+"),
        ("true - $x", "-"),
        ("'a' * $x", "*"),
        ("true / $x", "/"),
        ("true % $x", "%"),
        ("true + false", "+"),
        ("true + (1 / 0)", "+"),
    ] {
        let jsonata = JsonAta::new(expr, &arena).unwrap();
        let err = jsonata.evaluate(Some("{}"), None).unwrap_err();
        assert!(
            matches!(err, Error::T2001LeftSideNotNumber(_, ref op) if op == expected_op),
            "expected T2001 for `{expr}`, got {err:?}",
        );
    }

    for expr in ["$x + (1 / 0)", "(1 / 0) + $x"] {
        let jsonata = JsonAta::new(expr, &arena).unwrap();
        let err = jsonata.evaluate(Some("{}"), None).unwrap_err();
        assert!(
            matches!(err, Error::D1001NumberOfOutRange(..)),
            "expected D1001 for `{expr}`, got {err:?}",
        );
    }

    for expr in ["$x + $error('boom')", "true + $error('boom')"] {
        let jsonata = JsonAta::new(expr, &arena).unwrap();
        let err = jsonata.evaluate(Some("{}"), None).unwrap_err();
        assert!(
            matches!(err, Error::D3137Error(..)),
            "expected D3137 for `{expr}`, got {err:?}",
        );
    }

    for expr in ["$x + $y", "1 + $x", "$x + 1"] {
        let jsonata = JsonAta::new(expr, &arena).unwrap();
        let val = jsonata.evaluate(Some("{}"), None).unwrap();
        assert!(
            val.is_undefined(),
            "expected undefined for `{expr}`, got {val:?}",
        );
    }
}
