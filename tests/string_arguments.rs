use bumpalo::Bump;
use jsonata_rs::{Error, JsonAta, Result};

#[test]
fn invalid_string_arguments_report_the_supplied_position() -> Result<()> {
    let arena = Bump::new();
    for (expr, index) in [
        ("$pad('x', 3, 5)", 3),
        ("$pad('long', 1, false)", 3),
        ("$pad(42, 3)", 2),
        ("$pad('x')", 2),
        ("$substring('abc', 1, 1, 2)", 4),
        ("$substring('abc', '1')", 2),
        ("$substringBefore('abc', 1)", 2),
        ("$lowercase(1)", 1),
        ("$uppercase('a', 'b')", 2),
        ("$trim(null)", 1),
        ("$string(missing, 'yes')", 2),
        ("$join()", 1),
        ("$join('abc', 1)", 2),
        ("$each()", 1),
    ] {
        let result = JsonAta::new(expr, &arena)?.evaluate(Some("\"abc\""), None);
        assert!(
            matches!(result, Err(Error::T0410ArgumentNotValid(_, actual, _)) if actual == index),
            "{expr} expected T0410 at argument {index}, got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn incompatible_context_is_distinct_from_invalid_arguments() -> Result<()> {
    let arena = Bump::new();
    for expr in ["$length()", "$trim()", "$substring(1)", "$pad(4, 'x')"] {
        let result = JsonAta::new(expr, &arena)?.evaluate(Some("42"), None);
        assert!(
            matches!(result, Err(Error::T0411IncompatibleContext(_, 1, _))),
            "{expr}: {result:?}"
        );
    }
    Ok(())
}
