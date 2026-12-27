use jsonata_rs::{Context, Error, Expression, Result};

#[test]
fn invalid_string_arguments_report_the_supplied_position() -> Result<()> {
    let mut ctx = Context::new();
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
        ("$contains('abc', 'a', 1)", 3),
        ("$match('abc', 'b')", 2),
        ("$match('abc', /a/, '1')", 3),
        ("$replace('abc', 'z', 3, 1)", 4),
        ("$split(missing, ',', false)", 3),
        ("$each()", 1),
    ] {
        let parsed = Expression::parse(expr)?;
        let result = ctx.evaluate_json(&parsed, "\"abc\"");
        assert!(
            matches!(result, Err(Error::T0410ArgumentNotValid(_, actual, _, _)) if actual == index),
            "{expr} expected T0410 at argument {index}, got {result:?}"
        );
    }
    Ok(())
}

#[test]
fn pattern_functions_validate_limits_after_resolving_the_input() -> Result<()> {
    let mut ctx = Context::new();
    for (expr, code) in [
        ("$replace('a', 'b', -0.5)", "D3011"),
        ("$split(',', -1)", "D3020"),
        ("$match(/a/, -1)", "D3040"),
        ("$replace('abc', /a/, /b/)", "D3012"),
        ("$replace('abc', 'b', /x/, 1)", "D3012"),
        ("$split('abc', /(?:)/)", "D1004"),
        ("$split('a b', /\\b/)", "D1004"),
        ("$split('abc', /(?:)/, 2)", "D1004"),
        (
            "$replace('abc', /b/, function($m) { $each($m, function($v, $k) { $k }) })",
            "D3012",
        ),
        ("$replace('abc', /b/, |$|{'x':1}|)", "D3012"),
        ("$replace('abc', /b/, |$|1|)", "T2011"),
    ] {
        let parsed = Expression::parse(expr)?;
        let result = ctx.evaluate_json(&parsed, "\"abc\"");
        assert!(
            matches!(&result, Err(e) if e.code() == code),
            "{expr}: {result:?}"
        );
    }

    let formatted = ctx.evaluate_empty(&Expression::parse("$replace('abc', /b/, $string)")?)?;
    let formatted = formatted.as_str().expect("expected string result");
    assert!(
        formatted.starts_with("a{") && formatted.ends_with("}c"),
        "expected object JSON inside replacement, got {formatted:?}"
    );
    Ok(())
}

#[test]
fn incompatible_context_is_distinct_from_invalid_arguments() -> Result<()> {
    let mut ctx = Context::new();
    for expr in [
        "$length()",
        "$trim()",
        "$substring(1)",
        "$pad(4, 'x')",
        "$contains('a')",
        "$match(/a/)",
    ] {
        let parsed = Expression::parse(expr)?;
        let result = ctx.evaluate_json(&parsed, "42");
        assert!(
            matches!(result, Err(Error::T0411IncompatibleContext(_, 1, _))),
            "{expr}: {result:?}"
        );
    }
    Ok(())
}
