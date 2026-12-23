#![cfg_attr(not(doctest), doc = include_str!("../README.md"))]
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::OnceLock;

use bumpalo::Bump;

mod datetime;
mod errors;
mod evaluator;
mod parser;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod pool;
mod wtf8;

pub use errors::Error;
pub use evaluator::functions::FunctionContext;
pub use evaluator::value::{ArrayFlags, ObjectIter, ObjectKeys, ObjectMap, ObjectValues, Value};
pub use wtf8::{CodePoint, Wtf8Buf, Wtf8Slice, Wtf8String};

use evaluator::{frame::Frame, functions::lookup_builtin, projection::FieldMask, Evaluator};
use parser::ast::Ast;

pub type Result<T> = std::result::Result<T, Error>;

fn wrap_root_input<'a>(arena: &'a Bump, input: &'a Value<'a>) -> &'a Value<'a> {
    if input.is_array() && !input.has_flags(ArrayFlags::WRAPPED) {
        Value::wrap_in_array(arena, input, ArrayFlags::WRAPPED)
    } else {
        input
    }
}

const PROJECTION_MIN_BYTES: usize = 256;

#[derive(Debug)]
pub struct Expression {
    ast: Ast,
    field_mask: OnceLock<Option<FieldMask>>,
}

impl Expression {
    /// Parses a JSONata expression into a reusable [`Expression`].
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `expr` fails to parse.
    pub fn parse(expr: &str) -> Result<Self> {
        Ok(Self {
            ast: parser::parse(expr)?,
            field_mask: OnceLock::new(),
        })
    }

    pub fn ast(&self) -> &Ast {
        &self.ast
    }

    /// Evaluates this expression against a pre-parsed `input` value.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails.
    pub fn evaluate<'a>(&self, arena: &'a Bump, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        self.evaluate_timeboxed(arena, input, None, None)
    }

    /// Evaluates this expression with optional recursion depth and time limits.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails or exceeds `max_depth` or `time_limit`.
    pub fn evaluate_timeboxed<'a>(
        &self,
        arena: &'a Bump,
        input: &'a Value<'a>,
        max_depth: Option<usize>,
        time_limit: Option<usize>,
    ) -> Result<&'a Value<'a>> {
        let input = wrap_root_input(arena, input);
        let evaluator = Evaluator::new(arena, input, max_depth, time_limit);
        let frame = Frame::new_in(arena);
        evaluator.evaluate(&self.ast, input, &frame)
    }

    /// Parses `input` as JSON into `arena` and evaluates this expression against it.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `input` is invalid JSON or evaluation fails.
    pub fn evaluate_json<'a>(&self, arena: &'a Bump, input: &str) -> Result<&'a Value<'a>> {
        let input = if input.len() >= PROJECTION_MIN_BYTES {
            let mask = self
                .field_mask
                .get_or_init(|| FieldMask::from_ast(&self.ast));
            Value::from_json_str_projected(arena, input, mask.as_ref())?
        } else {
            Value::from_json_str(arena, input)?
        };
        self.evaluate(arena, input)
    }

    pub fn bind<'a>(&'a self, arena: &'a Bump) -> JsonAta<'a> {
        JsonAta {
            ast: AstRef::Borrowed(&self.ast),
            field_mask: MaskRef::Borrowed(&self.field_mask),
            frame: Frame::new_in(arena),
            disable_projection: Cell::new(false),
            arena,
        }
    }
}

fn value_contains_function(value: &Value<'_>) -> bool {
    match value {
        Value::Lambda { .. } | Value::NativeFn { .. } | Value::Transformer { .. } => true,
        Value::Array(items, _) => items.iter().any(|v| value_contains_function(v)),
        Value::Object(map) => map.values().any(|v| value_contains_function(v)),
        _ => false,
    }
}

#[derive(Debug)]
enum MaskRef<'a> {
    Owned(OnceLock<Option<FieldMask>>),
    Borrowed(&'a OnceLock<Option<FieldMask>>),
}

impl MaskRef<'_> {
    fn get_or_init(&self, ast: &Ast) -> Option<&FieldMask> {
        let lock = match self {
            MaskRef::Owned(lock) => lock,
            MaskRef::Borrowed(lock) => lock,
        };
        lock.get_or_init(|| FieldMask::from_ast(ast)).as_ref()
    }
}

#[derive(Debug)]
enum AstRef<'a> {
    Owned(Box<Ast>),
    Borrowed(&'a Ast),
}

impl Deref for AstRef<'_> {
    type Target = Ast;

    fn deref(&self) -> &Self::Target {
        match self {
            AstRef::Owned(ast) => ast,
            AstRef::Borrowed(ast) => ast,
        }
    }
}

#[derive(Debug)]
pub struct JsonAta<'a> {
    ast: AstRef<'a>,
    field_mask: MaskRef<'a>,
    frame: Frame<'a>,
    disable_projection: Cell<bool>,
    arena: &'a Bump,
}

impl<'a> JsonAta<'a> {
    pub fn new(expr: &str, arena: &'a Bump) -> Result<JsonAta<'a>> {
        Ok(Self {
            ast: AstRef::Owned(Box::new(parser::parse(expr)?)),
            field_mask: MaskRef::Owned(OnceLock::new()),
            frame: Frame::new_in(arena),
            disable_projection: Cell::new(false),
            arena,
        })
    }

    pub fn ast(&self) -> &Ast {
        &self.ast
    }

    pub fn assign_var(&self, name: &str, value: &'a Value<'a>) {
        if lookup_builtin(name).is_some() || value_contains_function(value) {
            self.disable_projection.set(true);
        }
        self.frame.bind(name, value)
    }

    pub fn register_function(
        &self,
        name: &str,
        arity: usize,
        implementation: fn(FunctionContext<'a, '_>, &[&'a Value<'a>]) -> Result<&'a Value<'a>>,
    ) {
        if lookup_builtin(name).is_some() {
            return;
        }
        self.disable_projection.set(true);
        self.frame.bind(
            name,
            Value::nativefn(self.arena, name, arity, implementation),
        );
    }

    pub fn evaluate(
        &self,
        input: Option<&str>,
        bindings: Option<&HashMap<&str, &serde_json::Value>>,
    ) -> Result<&'a Value<'a>> {
        if let Some(bindings) = bindings {
            for (key, json_value) in bindings.iter() {
                let value = Value::from_serde_json(self.arena, json_value);
                self.assign_var(key, value);
            }
        };

        self.evaluate_timeboxed(input, None, None)
    }

    /// Evaluates this expression against a pre-parsed `input` value.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails.
    pub fn evaluate_value(&self, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        self.evaluate_value_timeboxed(input, None, None)
    }

    /// Evaluates this expression against a pre-parsed `input` value with optional limits.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails or exceeds `max_depth` or `time_limit`.
    pub fn evaluate_value_timeboxed(
        &self,
        input: &'a Value<'a>,
        max_depth: Option<usize>,
        time_limit: Option<usize>,
    ) -> Result<&'a Value<'a>> {
        let input = wrap_root_input(self.arena, input);
        let evaluator = Evaluator::new(self.arena, input, max_depth, time_limit);
        evaluator.evaluate(&self.ast, input, &self.frame)
    }

    pub fn evaluate_timeboxed(
        &self,
        input: Option<&str>,
        max_depth: Option<usize>,
        time_limit: Option<usize>,
    ) -> Result<&'a Value<'a>> {
        let input = match input {
            Some(input)
                if !self.disable_projection.get() && input.len() >= PROJECTION_MIN_BYTES =>
            {
                Value::from_json_str_projected(
                    self.arena,
                    input,
                    self.field_mask.get_or_init(&self.ast),
                )?
            }
            Some(input) => Value::from_json_str(self.arena, input)?,
            None => Value::undefined(),
        };

        self.evaluate_value_timeboxed(input, max_depth, time_limit)
    }
}

#[cfg(test)]
mod tests {
    use regress::Regex;

    use super::*;

    #[test]
    fn register_function_simple() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$test()", &arena).unwrap();
        jsonata.register_function("test", 0, |ctx, _| Ok(Value::number(ctx.arena, 1)));

        let result = jsonata.evaluate(Some(r#""anything""#), None);

        assert_eq!(result.unwrap(), Value::number(&arena, 1));
    }

    #[test]
    fn register_function_override_now() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now()", &arena).unwrap();
        jsonata.register_function("now", 0, |ctx, _| {
            Ok(Value::string(ctx.arena, "time for tea"))
        });

        let result = jsonata.evaluate(None, None);

        assert_ne!(result.unwrap().as_str(), "time for tea");
    }

    #[test]
    fn register_function_map_squareroot() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$map([1,4,9,16], $squareroot)", &arena).unwrap();
        jsonata.register_function("squareroot", 1, |ctx, args| {
            let num = &args[0];
            Ok(Value::number(ctx.arena, (num.as_f64()).sqrt()))
        });

        let result = jsonata.evaluate(Some(r#""anything""#), None);

        assert_eq!(
            result
                .unwrap()
                .members()
                .map(|v| v.as_f64())
                .collect::<Vec<f64>>(),
            vec![1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn register_function_filter_even() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$filter([1,4,9,16], $even)", &arena).unwrap();
        jsonata.register_function("even", 1, |_ctx, args| {
            let num = &args[0];
            Ok(Value::bool((num.as_f64()) % 2.0 == 0.0))
        });

        let result = jsonata.evaluate(Some(r#""anything""#), None);

        assert_eq!(
            result
                .unwrap()
                .members()
                .map(|v| v.as_f64())
                .collect::<Vec<f64>>(),
            vec![4.0, 16.0]
        );
    }

    #[test]
    fn comparisons_validate_both_operands_before_propagating_undefined() -> Result<()> {
        let arena = Bump::new();
        for expr in ["false > $x", "$x <= false"] {
            let result = JsonAta::new(expr, &arena)?.evaluate(None, None);
            assert!(
                matches!(result, Err(Error::T2010BinaryOpTypes(..))),
                "{expr}"
            );
        }
        for expr in ["1 < $x", "$x >= 'abc'", "$x < $y"] {
            assert!(JsonAta::new(expr, &arena)?
                .evaluate(None, None)?
                .is_undefined());
        }
        Ok(())
    }

    #[test]
    fn evaluate_with_bindings_simple() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$a + $b", &arena).unwrap();

        let a = &serde_json::Value::Number(serde_json::Number::from(1));
        let b = &serde_json::Value::Number(serde_json::Number::from(2));

        let mut bindings = HashMap::new();
        bindings.insert("a", a);
        bindings.insert("b", b);

        let result = jsonata.evaluate(None, Some(&bindings));

        assert_eq!(result.unwrap().as_f64(), 3.0);
    }

    #[test]
    fn evaluate_with_bindings_nested() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$foo[0].a + $foo[1].b", &arena).unwrap();

        let foo_string = r#"
            [
                {
                    "a": 1
                },
                {
                    "b": 2
                }
            ]
        "#;

        let foo: serde_json::Value = serde_json::from_str(foo_string).unwrap();

        let mut bindings = HashMap::new();
        bindings.insert("foo", &foo);

        let result = jsonata.evaluate(None, Some(&bindings));

        assert_eq!(result.unwrap().as_f64(), 3.0);
    }

    #[test]
    fn number_rejects_non_finite_string_conversions() -> Result<()> {
        let arena = Bump::new();
        for expr in [
            "$number('10e500')",
            "$number('-1e500')",
            "$number('NaN')",
            "$number('Infinity')",
        ] {
            let result = JsonAta::new(expr, &arena)?.evaluate(None, None);
            assert!(
                matches!(result, Err(Error::D3030NonNumericCast(..))),
                "{expr}"
            );
        }
        Ok(())
    }

    #[test]
    fn root_input_var_is_not_overridden_by_user_binding() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$$.a", &arena).unwrap();

        let override_val = Value::object_with_capacity(&arena, 1);
        override_val.insert("a", Value::number(&arena, 2));
        jsonata.assign_var("$", override_val);

        let result = jsonata.evaluate(Some(r#"{"a": 1}"#), None).unwrap();
        assert_eq!(result.as_f64(), 1.0);

        let binding: serde_json::Value = serde_json::from_str(r#"{"a": 3}"#).unwrap();
        let mut bindings = HashMap::new();
        bindings.insert("$", &binding);
        let result = jsonata
            .evaluate(Some(r#"{"a": 1}"#), Some(&bindings))
            .unwrap();
        assert_eq!(result.as_f64(), 1.0);
    }

    #[test]
    fn evaluate_with_random() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$random()", &arena).unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        assert!(result.as_f64() >= 0.0);
        assert!(result.as_f64() < 1.0);
    }

    #[test]
    fn test_now_default_utc() {
        let arena = Bump::new();
        let before = datetime::now_millis();
        let jsonata = JsonAta::new("$now()", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let after = datetime::now_millis();
        let result_str = result.as_str();

        let utc_iso = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(
            utc_iso.find(&result_str).is_some(),
            "Expected UTC ISO 8601 timestamp, got: {result_str}"
        );
        let parsed_millis = datetime::to_millis(&result_str, None)
            .expect("Should parse valid ISO 8601 timestamp")
            .expect("Should produce timestamp millis");
        assert!(
            (before..=after).contains(&parsed_millis),
            "Expected {parsed_millis} within {before}..={after}"
        );
    }

    #[test]
    fn test_now_with_valid_timezone_and_format() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P] [z]', '-0500')",
            &arena,
        )
        .unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();

        println!("test_now_with_valid_timezone_and_format {}", result_str);

        // Adjust the regex to allow both lowercase and uppercase AM/PM
        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(AM|PM|am|pm) GMT-05:00$").unwrap();

        // Check if the pattern exists within the result_str
        let is_match = expected_format.find_iter(&result_str).next().is_some();
        assert!(
            is_match,
            "Expected custom formatted time with timezone, got: {}",
            result_str
        );
    }

    #[test]
    fn test_now_with_valid_format_but_no_timezone() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P]')", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();

        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(AM|PM|am|pm)$").unwrap();

        // Allow both AM/PM and am/pm in the regex
        let is_match = expected_format.find_iter(&result_str).next().is_some();
        assert!(
            is_match,
            "Expected custom formatted time without timezone, got: {}",
            result_str
        );
    }

    #[test]
    fn test_now_with_invalid_timezone() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('', 'invalid')", &arena).unwrap();
        let result = jsonata.evaluate(None, None);

        // Ensure that the evaluation results in an error
        assert!(
            result.is_err(),
            "Expected a runtime error for invalid timezone"
        );

        // Get the error and check if it's the correct one
        if let Err(err) = result {
            // We expect a T0410ArgumentNotValid error
            assert_eq!(
                err.to_string(),
                "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
            );
        }
    }

    #[test]
    fn test_now_with_valid_timezone_but_no_format() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('', '-0500')", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();

        println!("test_now_with_valid_timezone_but_no_format {}", result_str);

        // Should return empty string for valid timezone but empty format
        assert!(
            result_str.is_empty(),
            "Expected empty string for valid timezone but no format"
        );
    }

    #[test]
    fn test_now_with_too_many_arguments() {
        let arena = Bump::new();

        // Call $now() with more than two arguments (this should cause an error due to max_args! constraint)
        let jsonata = JsonAta::new("$now('', '-0500', 'extra')", &arena).unwrap();
        let result = jsonata.evaluate(None, None);

        // Ensure that an error is returned for too many arguments
        assert!(
            result.is_err(),
            "Expected an error due to too many arguments, but got a result"
        );

        if let Err(e) = result {
            // You can also add an assertion to ensure the correct error type is returned
            assert!(
                matches!(e, Error::T0410ArgumentNotValid { .. }),
                "Expected TooManyArguments error, but got: {:?}",
                e
            );
        }
    }

    #[test]
    fn test_now_with_edge_case_timezones() {
        let arena = Bump::new();

        // Extreme positive timezone
        let jsonata = JsonAta::new("$now('[H01]:[m01] [z]', '+1440')", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();
        println!("test_now_with_extreme_positive_timezone {:?}", result_str);
        assert!(result_str.contains("GMT+14:40"), "Expected GMT+14:40");

        // Edge case: minimal valid timezone
        let jsonata_minimal = JsonAta::new("$now('[H01]:[m01] [z]', '-0000')", &arena).unwrap();
        let result_minimal = jsonata_minimal.evaluate(None, None).unwrap();
        let result_str_minimal = result_minimal.as_str();
        println!("test_now_with_minimal_timezone {:?}", result_str_minimal);

        // Corrected the assertion to check for "GMT+00:00"
        assert!(
            result_str_minimal.contains("GMT+00:00"),
            "Expected GMT+00:00"
        );
    }

    #[test]
    fn test_custom_format_with_components() {
        let arena = Bump::new();

        // 12-hour format with AM/PM and timezone
        let jsonata = JsonAta::new(
            "$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P] [z]', '-0500')",
            &arena,
        )
        .unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();

        println!("Formatted date: {}", result_str);

        // Create the regex with regress::Regex
        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(am|pm|AM|PM) GMT-05:00$").unwrap();

        // Check if the pattern exists within result_str using find_iter
        let is_match = expected_format.find_iter(&result_str).next().is_some();
        assert!(
            is_match,
            "Expected 12-hour format with timezone, got: {}",
            result_str
        );
    }

    #[test]
    fn test_now_with_invalid_timezone_should_fail() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('', 'invalid')", &arena).unwrap();
        let result = jsonata.evaluate(None, None);

        assert!(
            result.is_err(),
            "Expected a runtime error for invalid timezone"
        );

        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
        );
    }

    #[test]
    fn test_now_invalid_timezone_with_format() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('[h]:[m]:[s]', 'xx')", &arena).unwrap();
        let result = jsonata.evaluate(None, None);

        assert!(
            result.is_err(),
            "Expected a runtime error for invalid timezone"
        );
        if let Err(err) = result {
            assert_eq!(
                err.to_string(),
                "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
            );
        }
    }

    #[test]
    fn test_now_invalid_format_with_timezone() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$now('[h01]:[m01]:[s01]', 'xx')", &arena).unwrap();
        let result = jsonata.evaluate(None, None);

        assert!(
            result.is_err(),
            "Expected a runtime error for invalid format"
        );
        if let Err(err) = result {
            assert_eq!(
                err.to_string(),
                "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
            );
        }
    }

    #[test]
    fn test_now_non_string_and_undefined_args() {
        let arena = Bump::new();

        for (expr, arg_index) in [
            ("$now(123)", 1),
            ("$now(true)", 1),
            ("$now(null)", 1),
            ("$now('[H]', 123)", 2),
            ("$now(missing, 123)", 2),
        ] {
            let err = JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some("{}"), None)
                .unwrap_err();
            assert!(
                matches!(err, Error::T0410ArgumentNotValid(_, idx, ref name, _) if idx == arg_index && name == "now"),
                "Expected T0410 for arg {arg_index} on {expr}, got: {err:?}"
            );
        }

        let utc_missing = JsonAta::new("$now(missing)", &arena)
            .unwrap()
            .evaluate(Some("{}"), None)
            .unwrap();
        let utc_missing_str = utc_missing.as_str();
        assert!(utc_missing_str.ends_with('Z'), "got {utc_missing_str}");
        assert!(datetime::to_millis(&utc_missing_str, None)
            .unwrap()
            .is_some());

        let tz_only = JsonAta::new("$now(missing, '+0100')", &arena)
            .unwrap()
            .evaluate(Some("{}"), None)
            .unwrap();
        let tz_only_str = tz_only.as_str();
        assert!(tz_only_str.ends_with("+01:00"), "got {tz_only_str}");
        assert!(datetime::to_millis(&tz_only_str, None).unwrap().is_some());

        let hour_only = JsonAta::new("$now('[H]', missing)", &arena)
            .unwrap()
            .evaluate(Some("{}"), None)
            .unwrap();
        let hour: u32 = hour_only.as_str().parse().unwrap();
        assert!(hour < 24);

        let empty_pic = JsonAta::new("$now('')", &arena)
            .unwrap()
            .evaluate(Some("{}"), None)
            .unwrap();
        assert_eq!(empty_pic.as_str(), "");

        let empty_pic_tz = JsonAta::new("$now('', '+0100')", &arena)
            .unwrap()
            .evaluate(Some("{}"), None)
            .unwrap();
        assert_eq!(empty_pic_tz.as_str(), "");
    }

    #[test]
    fn test_from_millis_with_custom_format() {
        let arena = Bump::new();

        // Create an instance of JsonAta with a custom format for the date
        let jsonata = JsonAta::new(
            "$fromMillis(1726148700000, '[M01]/[D01]/[Y0001] [H01]:[m01]:[s01] [z]')",
            &arena,
        )
        .unwrap();

        // Evaluate the expression and unwrap the result
        let result = jsonata.evaluate(None, None).unwrap();
        let result_str = result.as_str();

        println!("Formatted date: {}", result_str);

        // Define the expected format using regress::Regex
        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{2}:\d{2}:\d{2} GMT\+\d{2}:\d{2}$").unwrap();

        // Simulate `is_match` by checking if there's at least one match in the string
        let is_match = expected_format.find_iter(&result_str).next().is_some();
        assert!(
            is_match,
            "Expected custom formatted date with timezone, got: {}",
            result_str
        );
    }

    #[test]
    fn test_to_millis_with_custom_format() {
        let arena = Bump::new();

        // Create an instance of JsonAta with a custom format to convert to millis
        let jsonata = JsonAta::new(
            "$toMillis('13/09/2024 13:45:00', '[D01]/[M01]/[Y0001] [H01]:[m01]:[s01]')",
            &arena,
        )
        .unwrap();

        // Evaluate the expression and unwrap the result
        let result = jsonata.evaluate(None, None);

        match result {
            Ok(value) => {
                if value.is_number() {
                    let millis = value.as_f64();

                    // Check if the milliseconds value matches the expected timestamp
                    assert_eq!(
                        millis, 1726235100000.0,
                        "Expected milliseconds for the given date"
                    );
                } else {
                    println!("Result is not a number: {:?}", value);
                    panic!("Expected a number, but got something else.");
                }
            }
            Err(err) => {
                println!("Evaluation error: {:?}", err);
                panic!("Failed to evaluate the expression.");
            }
        }
    }

    #[test]
    fn sum_and_join_require_an_argument_but_accept_undefined() -> Result<()> {
        let arena = Bump::new();
        for expr in ["$sum()", "$join()"] {
            let result = JsonAta::new(expr, &arena)?.evaluate(None, None);
            assert!(
                matches!(result, Err(Error::T0410ArgumentNotValid(_, 1, _, _))),
                "{expr}"
            );
        }
        for expr in ["$sum(missing)", "$join(missing)"] {
            assert!(JsonAta::new(expr, &arena)?
                .evaluate(None, None)?
                .is_undefined());
        }
        Ok(())
    }

    #[test]
    fn evaluate_with_reduce() {
        let arena = Bump::new(); // Initialize the memory arena
        let jsonata = JsonAta::new(
            "$reduce([1..5], function($i, $j){$i * $j})", // Example expression
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap(); // Evaluate the expression

        // Assert that the result is the expected product of 1 * 2 * 3 * 4 * 5 = 120
        assert_eq!(result.as_f64(), 120.0);
    }

    #[test]
    fn evaluate_with_reduce_sum() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([1..5], function($i, $j){$i + $j})", // Adding 1 to 5
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Assert that the result is 15 (1 + 2 + 3 + 4 + 5 = 15)
        assert_eq!(result.as_f64(), 15.0);
    }

    #[test]
    fn evaluate_with_reduce_custom_initial_value() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([1..5], function($i, $j){$i * $j}, 10)", // Multiply with initial value 10
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Assert that the result is 1200 (10 * 1 * 2 * 3 * 4 * 5 = 1200)
        assert_eq!(result.as_f64(), 1200.0);
    }

    #[test]
    fn evaluate_with_reduce_empty_array() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([], function($i, $j){$i + $j})", // Reducing an empty array
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Since the array is empty, the result should be `undefined`
        assert!(result.is_undefined());
    }

    #[test]
    fn evaluate_with_reduce_single_element() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([42], function($i, $j){$i + $j})", // Single element array
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Assert that the result is 42 (only one element, so it returns that element)
        assert_eq!(result.as_f64(), 42.0);
    }

    #[test]
    fn evaluate_with_reduce_subtraction() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([10, 3, 2], function($i, $j){$i - $j})", // Subtracting elements
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Assert that the result is 5 (10 - 3 - 2 = 5)
        assert_eq!(result.as_f64(), 5.0);
    }

    #[test]
    fn evaluate_with_reduce_initial_value_greater() {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "$reduce([1..3], function($i, $j){$i - $j}, 10)", // Initial value is greater than array elements
            &arena,
        )
        .unwrap();

        let result = jsonata.evaluate(None, None).unwrap();

        // Assert that the result is 4 (10 - 1 - 2 - 3 = 4)
        assert_eq!(result.as_f64(), 4.0);
    }

    #[test]
    fn test_match_regex_with_jsonata() {
        let arena = Bump::new();

        let jsonata = JsonAta::new(r#"$match("123456789", /^[0-9]{9}$/)"#, &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();

        let match_value: &Value = arena.alloc(Value::string(&arena, "123456789"));
        let index_value: &Value = arena.alloc(Value::number(&arena, 0.0));
        let groups_array: &Value = &*arena.alloc(Value::Array(
            bumpalo::collections::Vec::new_in(&arena),
            ArrayFlags::empty(),
        ));

        let match_obj = Value::object_with_capacity(&arena, 3);
        match_obj.insert("match", match_value);
        match_obj.insert("index", index_value);
        match_obj.insert("groups", groups_array);

        assert_eq!(result, match_obj);

        let jsonata_invalid =
            JsonAta::new(r#"$match("12345-6789", /^[0-9]{9}$/)"#, &arena).unwrap();
        let result_invalid = jsonata_invalid.evaluate(None, None).unwrap();

        assert!(result_invalid.is_undefined());
    }

    #[test]
    fn length_distinguishes_incompatible_context_from_invalid_arguments() -> Result<()> {
        let arena = Bump::new();
        let length = JsonAta::new("$length()", &arena)?;
        for input in ["23", "{}"] {
            assert!(matches!(
                length.evaluate(Some(input), None),
                Err(error) if error.code() == "T0411"
            ));
        }
        let explicit = JsonAta::new("$length(23)", &arena)?;
        assert!(matches!(
            explicit.evaluate(Some("\"abc\""), None),
            Err(Error::T0410ArgumentNotValid(_, 1, _, _))
        ));
        Ok(())
    }

    #[test]
    fn evaluate_expect_type_errors() {
        for expr in [
            "$fromMillis(true)",
            "$fromMillis(1, 1)",
            "$fromMillis(1, '', 1)",
            "$toMillis(1)",
            "$toMillis('1970-01-01T00:00:00.000Z', 1)",
        ] {
            let arena = Bump::new();
            let jsonata = JsonAta::new(expr, &arena).unwrap();
            let err = jsonata.evaluate(None, None).unwrap_err();

            assert_eq!(err.code(), "T0410", "Expected type error from {expr}");
        }

        let arena = Bump::new();
        let from_millis_pic = JsonAta::new("$fromMillis('foo')", &arena).unwrap();
        assert!(from_millis_pic.evaluate(None, None).unwrap().is_undefined());
        assert_eq!(
            from_millis_pic
                .evaluate(Some("{}"), None)
                .unwrap_err()
                .code(),
            "T0411"
        );

        let arena = Bump::new();
        let bad_tz = JsonAta::new("$now('[Y0001]', 'badtz')", &arena).unwrap();
        let err = bad_tz.evaluate(None, None).unwrap_err();
        assert!(
            matches!(err, Error::T0410ArgumentNotValid(5, 2, ref name, _) if name == "now"),
            "Expected T0410 arg 2 at pos 5 for $now bad timezone, got {err:?}"
        );

        let zero_hour = JsonAta::new(
            "$toMillis('2024-06-15 00:00am', '[Y0001]-[M01]-[D01] [h01]:[m01][P]')",
            &arena,
        )
        .unwrap();
        let err = zero_hour.evaluate(None, None).unwrap_err();
        assert_eq!(err.code(), "D3136");
    }

    #[test]
    fn number_rounds_prefixed_integers_and_rejects_overflow() {
        let number = |s: &str| {
            let arena = Bump::new();
            let jsonata = JsonAta::new(&format!("$number('{s}')"), &arena).unwrap();
            jsonata
                .evaluate(None, None)
                .map(|v| v.as_f64())
                .map_err(|e| e.code().to_string())
        };
        let zeros = |n: usize| "0".repeat(n);

        // The last hex digit is beyond the u128. An exact tie rounds to even.
        let halfway = "0x10000000000000800000000000000000";
        let lower = 2f64.powi(128);
        assert_eq!(number(&format!("{halfway}0")), Ok(lower));
        assert_eq!(number(&format!("{halfway}1")), Ok(lower.next_up()));

        // Values up to f64::MAX, the largest below 2^1024, still parse.
        assert_eq!(number(&format!("0x1{}", zeros(255))), Ok(2f64.powi(1020)));
        assert_eq!(number(&format!("0o1{}", zeros(341))), Ok(2f64.powi(1023)));
        assert_eq!(number(&format!("0b1{}", zeros(1023))), Ok(2f64.powi(1023)));
        assert_eq!(
            number(&format!("0xfffffffffffff8{}", zeros(242))),
            Ok(f64::MAX)
        );
        assert_eq!(
            number(&format!("0b{}{}", "1".repeat(53), zeros(971))),
            Ok(f64::MAX)
        );
        // f64::MAX plus just under half an ulp rounds down to f64::MAX.
        assert_eq!(
            number(&format!("0xfffffffffffffb{}", "f".repeat(242))),
            Ok(f64::MAX)
        );

        // 2^1024 and anything that rounds up to it overflow to infinity.
        for s in [
            format!("0x1{}", zeros(256)),
            format!("0X{}", "f".repeat(256)),
            format!("0xfffffffffffffc{}", zeros(242)),
            format!("0o2{}", zeros(341)),
            format!("0O{}", "7".repeat(342)),
            format!("0b1{}", zeros(1024)),
            format!("0B{}", "1".repeat(1024)),
            format!("0x1{}", zeros(1000)),
        ] {
            assert_eq!(number(&s), Err("D3030".to_string()), "$number('{s}')");
        }
    }

    #[test]
    fn evaluate_millis_returns_number() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("$millis()", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();

        assert!(result.is_number());
    }

    #[test]
    fn timestamp_cached_per_evaluation_not_across_evaluations() {
        let arena = Bump::new();
        let within =
            JsonAta::new("[$millis(), $now(), ($pause(); $millis()), $now()]", &arena).unwrap();
        within.register_function("pause", 0, |_, _| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(Value::undefined())
        });
        let result = within.evaluate(None, None).unwrap();
        let members: Vec<&Value<'_>> = result.members().collect();
        assert_eq!(members[0], members[2]);
        assert_eq!(members[1], members[3]);

        let pre_read =
            JsonAta::new("($after := $pause(); [$after, $millis(), $now()])", &arena).unwrap();
        pre_read.register_function("pause", 0, |ctx, _| {
            let start = datetime::now_millis();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while datetime::now_millis() <= start && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(Value::number(ctx.arena, datetime::now_millis() as f64))
        });
        let before_eval = datetime::now_millis() as f64;
        let pre_result = pre_read.evaluate(None, None).unwrap();
        let pre_members: Vec<&Value<'_>> = pre_result.members().collect();
        let after_pause = pre_members[0].as_f64();
        let eval_millis = pre_members[1].as_f64();
        assert!(
            eval_millis >= before_eval && eval_millis < after_pause,
            "Expected eval timestamp ({eval_millis}) in [{before_eval}, {after_pause})"
        );
        assert_eq!(
            pre_members[2].as_str().as_ref(),
            datetime::format_date(eval_millis, None, Some(0)).unwrap()
        );

        let jsonata = JsonAta::new("$millis()", &arena).unwrap();
        let first = jsonata.evaluate(None, None).unwrap().as_f64();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut second = first;
        while second <= first && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            second = jsonata.evaluate(None, None).unwrap().as_f64();
        }
        assert!(
            second > first,
            "Expected second evaluation timestamp ({second}) > first ({first})"
        );
    }

    #[test]
    fn test_from_millis_formats_date() {
        let arena = Bump::new();
        let before = datetime::now_millis();
        let jsonata = JsonAta::new("$fromMillis($millis(),'[Y01][M01][D01]')", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        let after = datetime::now_millis();

        let expected_before =
            datetime::format_date(before as f64, Some("[Y01][M01][D01]"), Some(0)).unwrap();
        let expected_after =
            datetime::format_date(after as f64, Some("[Y01][M01][D01]"), Some(0)).unwrap();

        let actual = result.as_str();
        assert!(
            actual == expected_before || actual == expected_after,
            "Expected {expected_before} or {expected_after}, got {actual}"
        );
    }

    #[test]
    fn builtin_can_be_shadowed_by_local_binding() {
        let arena = Bump::new();
        let jsonata = JsonAta::new("($sum := function($x) { $x + 1 }; $sum(5))", &arena).unwrap();
        let result = jsonata.evaluate(None, None).unwrap();
        assert_eq!(result.as_f64(), 6.0);
    }

    #[test]
    fn function_chaining_composes_functions() -> Result<()> {
        let arena = Bump::new();
        let jsonata = JsonAta::new(r#"($trim ~> $uppercase)("  hello  ")"#, &arena)?;
        let result = jsonata.evaluate(None, None)?;
        assert_eq!(result.as_str(), "HELLO");
        Ok(())
    }

    #[test]
    fn evaluate_timeboxed_enforces_depth_and_time_limits() -> Result<()> {
        let arena = Bump::new();
        let jsonata = JsonAta::new(
            "($f := function($n) { $n = 0 ? 0 : $f($n - 1) }; $f(10))",
            &arena,
        )?;
        let depth_err = jsonata.evaluate_timeboxed(None, Some(3), None);
        assert!(matches!(depth_err, Err(Error::U1001StackOverflow)));

        let timeout_err = jsonata.evaluate_timeboxed(None, None, Some(0));
        assert!(matches!(timeout_err, Err(Error::U1001Timeout)));
        Ok(())
    }

    #[test]
    fn invoking_builtin_or_bound_function_without_dollar_suggests_dollar() -> Result<()> {
        let arena = Bump::new();
        let builtin_err = JsonAta::new(r#"uppercase("hi")"#, &arena)?.evaluate(None, None);
        assert!(matches!(
            builtin_err,
            Err(Error::T1005InvokedNonFunctionSuggest(_, ref name)) if name == "uppercase"
        ));

        let bound_err =
            JsonAta::new("($myfn := function($x) { $x }; myfn(1))", &arena)?.evaluate(None, None);
        assert!(matches!(
            bound_err,
            Err(Error::T1005InvokedNonFunctionSuggest(_, ref name)) if name == "myfn"
        ));
        Ok(())
    }

    #[test]
    fn value_from_json_str_rejects_invalid_and_trailing_json() {
        let arena = Bump::new();
        assert!(matches!(
            Value::from_json_str(&arena, "not json"),
            Err(Error::InvalidJson(_))
        ));
        assert!(matches!(
            Value::from_json_str(&arena, r#"{"a": 1} trailing"#),
            Err(Error::InvalidJson(_))
        ));
    }

    #[test]
    fn expression_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Expression>();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn expression_evaluates_concurrently() {
        let expr = std::sync::Arc::new(Expression::parse("$sum(items.(price * qty))").unwrap());
        let handles = [1, 2].map(|scale| {
            let expr = std::sync::Arc::clone(&expr);
            std::thread::spawn(move || {
                let arena = Bump::new();
                let json =
                    format!(r#"{{"items":[{{"price":{scale},"qty":3}},{{"price":2,"qty":5}}]}}"#);
                expr.evaluate_json(&arena, &json).unwrap().as_f64()
            })
        });

        let results: Vec<f64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results, vec![13.0, 16.0]);
    }

    #[test]
    fn expression_reuses_preparsed_value_and_reset_arena() {
        let sum_expr = Expression::parse("$sum(nums)").unwrap();
        let max_expr = Expression::parse("$max(nums)").unwrap();

        let mut arena = Bump::new();
        for offset in [0, 10, 20] {
            arena.reset();
            let json = format!(
                r#"{{"nums":[{},{},{}]}}"#,
                1 + offset,
                2 + offset,
                3 + offset
            );
            let value = Value::from_json_str(&arena, &json).unwrap();
            assert_eq!(
                sum_expr.evaluate(&arena, value).unwrap().as_f64(),
                (6 + 3 * offset) as f64
            );
            assert_eq!(
                max_expr.evaluate(&arena, value).unwrap().as_f64(),
                (3 + offset) as f64
            );
        }
    }

    #[test]
    fn expression_bind_supports_vars_and_custom_functions() {
        let expr = Expression::parse("$double(x) + $bonus").unwrap();
        let arena = Bump::new();
        let bound = expr.bind(&arena);
        bound.assign_var("bonus", Value::number(&arena, 5));
        bound.register_function("double", 1, |ctx, args| {
            Ok(Value::number(ctx.arena, args[0].as_f64() * 2.0))
        });

        let input = Value::from_json_str(&arena, r#"{"x": 7}"#).unwrap();
        assert_eq!(bound.evaluate_value(input).unwrap().as_f64(), 19.0);
    }

    #[test]
    fn expression_ast_exposes_parsed_tree() -> Result<()> {
        let expr = Expression::parse("a.b")?;
        assert!(matches!(
            expr.ast().kind,
            parser::ast::AstKind::Path(ref steps) if steps.len() == 2
        ));
        Ok(())
    }

    #[test]
    fn function_and_trampoline_calls_overflow_stack_arg_buffer() {
        let arena = Bump::new();
        let direct = JsonAta::new(
            "(function($a,$b,$c,$d,$e,$f,$g,$h,$i){$a + $i})(1,2,3,4,5,6,7,8,9)",
            &arena,
        )
        .unwrap();
        assert_eq!(direct.evaluate(None, None).unwrap().as_f64(), 10.0);

        let tail = JsonAta::new(
            "($f := function($n,$a,$b,$c,$d,$e,$g,$h,$i){$n=0 ? $i : $f($n-1,$a,$b,$c,$d,$e,$g,$h,$i+1)}; $f(3,0,0,0,0,0,0,0,0))",
            &arena,
        )
        .unwrap();
        assert_eq!(
            tail.evaluate_timeboxed(None, None, Some(500))
                .unwrap()
                .as_f64(),
            3.0
        );
    }

    #[test]
    fn filter_index_and_path_keep_array_flags() {
        let arena = Bump::new();
        let filter =
            JsonAta::new("$filter([10, 20, 30], function($v, $i) { $i = 1 })", &arena).unwrap();
        assert_eq!(filter.evaluate(None, None).unwrap().serialize(false), "20");

        let nested = JsonAta::new("a.(b[])", &arena).unwrap();
        assert_eq!(
            nested
                .evaluate(Some(r#"{"a":{"b":1}}"#), None)
                .unwrap()
                .serialize(false),
            "1"
        );

        let arr = JsonAta::new("a[]", &arena).unwrap();
        assert_eq!(
            arr.evaluate(Some(r#"{"a":[1,2]}"#), None)
                .unwrap()
                .serialize(false),
            "[1,2]"
        );

        let indexed = JsonAta::new("a.(b[0][])", &arena).unwrap();
        assert_eq!(
            indexed
                .evaluate(Some(r#"{"a":{"b":[1]}}"#), None)
                .unwrap()
                .serialize(false),
            "1"
        );

        let empty_sort = JsonAta::new("a^($)[]", &arena).unwrap();
        assert!(empty_sort
            .evaluate(Some("{}"), None)
            .unwrap()
            .is_undefined());
    }

    #[test]
    fn path_sort_does_not_mutate_input_and_step_preserves_empty_or_flattens_singleton_sequence(
    ) -> Result<()> {
        let arena = Bump::new();
        let sort_expr = JsonAta::new(r#"{"sorted": a^($), "orig": a}"#, &arena)?;
        let sort_res = sort_expr.evaluate(Some(r#"{"a":[3,1,2]}"#), None)?;
        assert_eq!(sort_res.get_entry("sorted").serialize(false), "[1,2,3]");
        assert_eq!(sort_res.get_entry("orig").serialize(false), "[3,1,2]");

        let empty_member = JsonAta::new("items.a", &arena)?;
        assert_eq!(
            empty_member
                .evaluate(Some(r#"{"items":[{"a":[]},{"b":1}]}"#), None)?
                .serialize(false),
            "[]"
        );

        let singleton_seq = JsonAta::new("items.(a[])", &arena)?;
        assert_eq!(
            singleton_seq
                .evaluate(Some(r#"{"items":[{"a":1},{"b":2}]}"#), None)?
                .serialize(false),
            "1"
        );
        Ok(())
    }

    #[test]
    fn fast_path_group_object_preserves_two_pass_semantics() {
        let arena = Bump::new();
        let eval = |expr: &str, input: &str| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some(input), None)
        };

        // Binding in value must not leak to a later key in the same object.
        assert_eq!(
            eval(r#"{"a": $x := "b", $x: 2}"#, "{}")
                .unwrap()
                .serialize(false),
            r#"{"a":"b"}"#
        );
        // Binding in a later key must be visible to an earlier value.
        let bound_from_key = eval(r#"{"a": $x, $x := "b": 2}"#, "{}").unwrap();
        assert_eq!(bound_from_key.get_entry("a").as_str().as_ref(), "b");
        assert_eq!(bound_from_key.get_entry("b").as_f64(), 2.0);
        // Key errors take precedence over value errors.
        assert!(matches!(
            eval(r#"{"a": 1 + "x", "a": 2}"#, "{}"),
            Err(Error::D1009MultipleKeys(_, _))
        ));
        assert!(matches!(
            eval(r#"{"a": 1 + "x", 123: 2}"#, "{}"),
            Err(Error::T1003NonStringKey(_, _))
        ));
        // Fast-path dynamic key, duplicate key, and >8-key fallback.
        assert_eq!(
            eval(r#"{k: 1}"#, r#"{"k":"foo"}"#)
                .unwrap()
                .serialize(false),
            r#"{"foo":1}"#
        );
        assert!(matches!(
            eval(r#"{"a": 1, "a": 2}"#, "{}"),
            Err(Error::D1009MultipleKeys(_, _))
        ));
        assert_eq!(
            eval(
                r#"{"k1":1,"k2":2,"k3":3,"k4":4,"k5":5,"k6":6,"k7":7,"k8":8,"k9":9}.k9"#,
                "{}"
            )
            .unwrap()
            .as_f64(),
            9.0
        );
        // Non-plain literal keys with predicates must bypass literal-key fast path.
        assert_eq!(
            eval(r#"{"a"[false]: 1}"#, "{}").unwrap().serialize(false),
            "{}"
        );
        assert_eq!(
            eval(r#"a{"a"[false]: $}"#, r#"{"a":[1,2]}"#)
                .unwrap()
                .serialize(false),
            "{}"
        );
    }

    #[test]
    fn fast_path_literal_comparisons_and_errors() {
        let arena = Bump::new();
        let eval = |expr: &str| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some("{}"), None)
        };

        assert!(!eval(r#""a" < "a""#).unwrap().as_bool());
        assert!(eval(r#""a" <= "b""#).unwrap().as_bool());
        assert!(eval(r#""b" > "a""#).unwrap().as_bool());
        assert!(!eval(r#""a" > "a""#).unwrap().as_bool());
        assert!(eval(r#""b" >= "a""#).unwrap().as_bool());

        // T2009 formatting must match the slow path (Value::Display uses Debug formatting).
        let mismatch = |res: Result<&Value>| match res {
            Err(Error::T2009BinaryOpMismatch(_, l, r, op)) => (l, r, op),
            other => panic!("expected T2009, got {other:?}"),
        };
        assert_eq!(
            mismatch(eval(r#"1 < "a""#)),
            mismatch(eval(r#"($s := "a"; 1 < $s)"#))
        );
        assert_eq!(
            mismatch(eval(r#""a" < 1"#)),
            mismatch(eval(r#"($n := 1; "a" < $n)"#))
        );

        // Non-plain RHS literals must bypass literal fast paths.
        assert!(!eval("1 = 1[false]").unwrap().as_bool());
        assert!(eval("1 < 2[false]").unwrap().is_undefined());

        // Undefined LHS must still evaluate RHS expressions for errors.
        assert!(matches!(
            eval(r#"missing < (1 + "x")"#),
            Err(Error::T2002RightSideNotNumber(_, _))
        ));
        assert!(matches!(
            eval(r#"missing = (1 + "x")"#),
            Err(Error::T2002RightSideNotNumber(_, _))
        ));
    }

    #[test]
    fn fast_path_filter_and_path_edge_cases() {
        let arena = Bump::new();
        let eval = |expr: &str, input: &str| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some(input), None)
        };

        // Empty array must not eagerly validate a variable predicate.
        let empty_var = JsonAta::new("[][$x]", &arena).unwrap();
        empty_var.assign_var("x", Value::number(&arena, f64::INFINITY));
        assert!(empty_var.evaluate(Some("{}"), None).unwrap().is_undefined());

        // Variable predicates, bare $, tuple streams, and non-plain numeric predicates.
        assert!(eval("[10, 20][0[false]]", "{}").unwrap().is_undefined());
        assert!(eval("[true, false][$]", "{}").unwrap().as_bool());
        assert_eq!(
            eval("a@$v[$v].$v", r#"{"a":[true,false,true]}"#)
                .unwrap()
                .serialize(false),
            "[true,true]"
        );
        assert_eq!(
            eval("($i := 1; [10, 20, 30][$i])", "{}").unwrap().as_f64(),
            20.0
        );
        assert_eq!(
            eval("($idx := [0, 2]; [10, 20, 30][$idx])", "{}")
                .unwrap()
                .serialize(false),
            "[10,30]"
        );
        assert_eq!(
            eval(r#"[{"k":"a"},{"k":""}][k]"#, "{}")
                .unwrap()
                .serialize(false),
            r#"{"k":"a"}"#
        );
        assert_eq!(eval("[1..5][1 + 1]", "{}").unwrap().as_f64(), 3.0);
        assert_eq!(
            eval("a@$v[1 + 1].$v", r#"{"a":[10,20,30]}"#)
                .unwrap()
                .as_f64(),
            30.0
        );
        assert_eq!(
            eval(r#"a@$v["hi"].$v"#, r#"{"a":[1,2]}"#)
                .unwrap()
                .serialize(false),
            "[1,2]"
        );
        assert!(eval(r#"a@$v[""].$v"#, r#"{"a":[1,2]}"#)
            .unwrap()
            .is_undefined());

        // Path fast-path guards: limits and array-to-sort transition.
        let depth_limited = JsonAta::new("a.b", &arena).unwrap();
        assert!(matches!(
            depth_limited.evaluate_timeboxed(Some(r#"{"a":{"b":1}}"#), Some(1), None),
            Err(Error::U1001StackOverflow)
        ));
        assert!(eval("a^($)", r#"{"a":[]}"#).unwrap().is_undefined());
        assert_eq!(eval("a^($)", r#"{"a":[1]}"#).unwrap().as_f64(), 1.0);
    }

    #[test]
    fn projection_skips_unreferenced_fields_above_threshold() -> Result<()> {
        let big_doc = format!(r#"{{"a": 42, "junk": "{}"}}"#, "x".repeat(4096));

        let arena_expr = Bump::new();
        let expr = Expression::parse("a")?;
        assert_eq!(expr.evaluate_json(&arena_expr, &big_doc)?.as_f64(), 42.0);
        assert!(
            arena_expr.allocated_bytes() < 2048,
            "expected Expression::evaluate_json to skip unreferenced junk, allocated {}",
            arena_expr.allocated_bytes()
        );

        let arena_jsonata = Bump::new();
        let jsonata = JsonAta::new("a", &arena_jsonata)?;
        jsonata.assign_var("plain", Value::number(&arena_jsonata, 1));
        assert!(!jsonata.disable_projection.get());
        assert_eq!(jsonata.evaluate(Some(&big_doc), None)?.as_f64(), 42.0);
        assert!(
            arena_jsonata.allocated_bytes() < 2048,
            "expected JsonAta::evaluate to skip unreferenced junk, allocated {}",
            arena_jsonata.allocated_bytes()
        );

        let arena_bound = Bump::new();
        let bound = expr.bind(&arena_bound);
        assert_eq!(bound.evaluate(Some(&big_doc), None)?.as_f64(), 42.0);
        assert!(
            arena_bound.allocated_bytes() < 2048,
            "expected Expression::bind to skip unreferenced junk, allocated {}",
            arena_bound.allocated_bytes()
        );

        assert!(!value_contains_function(Value::number(&arena_bound, 1)));
        Ok(())
    }

    #[test]
    fn lone_surrogates_preserve_identity_serialization_and_url_encoding() -> Result<()> {
        let arena = Bump::new();
        let eval =
            |expr: &str| -> Result<&Value<'_>> { JsonAta::new(expr, &arena)?.evaluate(None, None) };

        // Lone surrogates remain distinct from each other and from U+FFFD.
        assert_eq!(eval(r#"'\uD800' = '\uDC00'"#)?, &Value::Bool(false));
        assert_eq!(eval(r#"'\uD800' = '\uFFFD'"#)?, &Value::Bool(false));
        assert_eq!(eval(r#"'\uD800' = '\uD800'"#)?, &Value::Bool(true));
        assert_eq!(eval(r#"'\uD800' < '\uDC00'"#)?, &Value::Bool(true));

        // Concatenation merges adjacent lead + trail surrogates into a supplementary scalar.
        assert_eq!(
            eval(r#"('\uD800' & '\uDC00') = '\uD800\uDC00'"#)?,
            &Value::Bool(true)
        );
        assert_eq!(eval(r#"$length('\uD800' & '\uDC00')"#)?.as_f64(), 1.0);
        assert_eq!(eval(r#"$length('\uDC00' & '\uD800')"#)?.as_f64(), 2.0);

        // JSON serialization escapes lone surrogates as \uXXXX.
        assert_eq!(
            eval(r#"$pad('x', 5, '\uD800')"#)?.serialize(false),
            r#""x\ud800\ud800\ud800\ud800""#
        );
        assert_eq!(
            eval(r#"$substring('a😀b\uD800c', -3)"#)?.serialize(false),
            r#""b\ud800c""#
        );
        assert_eq!(
            eval(r#"$substring('\uDC00\uD800a', 0, 2)"#)?.serialize(false),
            r#""\udc00\ud800""#
        );
        assert_eq!(
            eval(r#"$pad('\uD800', 2, '\uDC00')"#)?.serialize(false),
            "\"\u{10000}\""
        );

        // String builtins preserve lone surrogates losslessly.
        assert_eq!(
            eval(r#"$uppercase('a\uD800b')"#)?.serialize(false),
            r#""A\ud800B""#
        );
        assert_eq!(
            eval(r#"$lowercase('A\uDC00B')"#)?.serialize(false),
            r#""a\udc00b""#
        );
        assert_eq!(
            eval(r#"$trim('  \uD800  \uDC00  ')"#)?.serialize(false),
            r#""\ud800 \udc00""#
        );
        assert_eq!(
            eval(r#"$join(['\uD800', '\uDC00'])"#)?.serialize(false),
            "\"\u{10000}\""
        );
        assert_eq!(
            eval(r#"$substringBefore('a\uD800b', '\uD800')"#)?.as_str(),
            "a"
        );
        assert_eq!(
            eval(r#"$substringAfter('a\uD800b', '\uD800')"#)?.as_str(),
            "b"
        );
        assert_eq!(
            eval(r#"$contains('a\uD800b', '\uD800')"#)?,
            &Value::Bool(true)
        );
        assert_eq!(
            eval(r#"$contains('a\uD800b', '\uDC00')"#)?,
            &Value::Bool(false)
        );
        assert_eq!(
            eval(r#"$replace('a\uD800b', '\uD800', '\uDC00')"#)?.serialize(false),
            r#""a\udc00b""#
        );
        assert_eq!(
            eval(r#"$split('a\uD800b', '\uD800')"#)?.serialize(false),
            r#"["a","b"]"#
        );
        assert_eq!(
            eval(r#"$split('\uD800\uDC00\uD800', '')"#)?.serialize(false),
            "[\"\u{10000}\",\"\\ud800\"]"
        );
        assert_eq!(
            eval(r#"$decodeUrl('\uD800%20\uDC00')"#)?.serialize(false),
            r#""\ud800 \udc00""#
        );

        // $encodeUrl / $encodeUrlComponent reject lone surrogates with D3140,
        // while validly encoding U+FFFD (replacement character) to %EF%BF%BD.
        assert_eq!(eval(r#"$encodeUrl('\uFFFD')"#)?.as_str(), "%EF%BF%BD");
        assert_eq!(
            eval(r#"$encodeUrlComponent('\uFFFD')"#)?.as_str(),
            "%EF%BF%BD"
        );
        assert_eq!(eval(r#"$encodeUrl('\uD800')"#).unwrap_err().code(), "D3140");
        assert_eq!(
            eval(r#"$encodeUrlComponent('\uDC00')"#).unwrap_err().code(),
            "D3140"
        );
        assert_eq!(
            eval(r#"$eval("$encodeUrl('\uD800')")"#).unwrap_err().code(),
            "D3121"
        );
        Ok(())
    }
}
