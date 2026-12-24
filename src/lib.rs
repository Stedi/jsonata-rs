#![cfg_attr(not(doctest), doc = include_str!("../README.md"))]
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use bumpalo::Bump;

mod arena;
mod bindings;
mod datetime;
mod errors;
mod evaluator;
mod parser;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod pool;
pub mod wtf8;

pub use errors::Error;
pub use evaluator::functions::FunctionContext;
pub use evaluator::value::{ValueEntries, ValueKind, ValueMembers, ValueRef};

pub(crate) use arena::Arena;
use bindings::StoredValue;
use evaluator::{
    frame::Frame,
    functions::{lookup_builtin, UserFn},
    projection::FieldMask,
    stream::StreamPlan,
    value::{ArrayFlags, DirectPlan, DirectResult, Value},
    Evaluator,
};
use parser::ast::Ast;
use wtf8::{Wtf8Buf, Wtf8Slice};

pub type Result<T> = std::result::Result<T, Error>;

fn wrap_root_input<'a>(arena: &'a Bump, input: &'a Value<'a>) -> &'a Value<'a> {
    if input.is_array() && !input.has_flags(ArrayFlags::WRAPPED) {
        Value::wrap_in_array(arena, input, ArrayFlags::WRAPPED)
    } else {
        input
    }
}

const PROJECTION_MIN_BYTES: usize = 256;

/// A compiled, thread-safe JSONata expression that can be evaluated repeatedly.
#[derive(Debug)]
pub struct Expression {
    ast: Ast,
    field_mask: OnceLock<Option<FieldMask>>,
    direct_plan: OnceLock<Option<DirectPlan>>,
    stream_plan: OnceLock<Option<StreamPlan>>,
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
            direct_plan: OnceLock::new(),
            stream_plan: OnceLock::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn ast(&self) -> &Ast {
        &self.ast
    }

    /// Formats the parsed AST as a human-readable debug representation.
    #[must_use]
    pub fn format_ast(&self) -> String {
        format!("{:#?}", self.ast)
    }

    /// Evaluates this expression against a JSON string and serializes the result to compact JSON.
    ///
    /// Returns `Ok(None)` when the expression evaluates to JSONata `undefined`.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `input` is invalid JSON or evaluation fails.
    pub fn evaluate_json(&self, input: &str) -> Result<Option<String>> {
        if let Some(plan) = self
            .direct_plan
            .get_or_init(|| DirectPlan::from_ast(&self.ast))
        {
            if let DirectResult::Evaluated(result) = plan.evaluate_json(input)? {
                return Ok(result);
            }
        }
        if let Some(plan) = self
            .stream_plan
            .get_or_init(|| StreamPlan::from_ast(&self.ast))
        {
            if let DirectResult::Evaluated(result) = plan.evaluate_json(input, false)? {
                return Ok(result);
            }
        }
        let mut ctx = Context::new();
        ctx.evaluate_json(self, input).map(ValueRef::to_json)
    }

    /// Evaluates this expression by streaming JSON from `reader` in bounded reusable chunks
    /// and writing compact JSON output directly to `writer`.
    ///
    /// Returns `Ok(true)` when a JSON value was written, or `Ok(false)` when the expression
    /// evaluated to JSONata `undefined` (nothing written to `writer`).
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if reading fails, the input is invalid JSON, evaluation fails,
    /// or writing to `writer` fails.
    pub fn evaluate_reader<R: std::io::Read, W: std::io::Write>(
        &self,
        reader: R,
        writer: W,
    ) -> Result<bool> {
        self.evaluate_reader_inner(reader, writer, false)
    }

    /// Evaluates this expression by streaming JSON from `reader` in bounded reusable chunks
    /// and writing pretty-printed JSON output directly to `writer`.
    ///
    /// Returns `Ok(true)` when a JSON value was written, or `Ok(false)` when the expression
    /// evaluated to JSONata `undefined` (nothing written to `writer`).
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if reading fails, the input is invalid JSON, evaluation fails,
    /// or writing to `writer` fails.
    pub fn evaluate_reader_pretty<R: std::io::Read, W: std::io::Write>(
        &self,
        reader: R,
        writer: W,
    ) -> Result<bool> {
        self.evaluate_reader_inner(reader, writer, true)
    }

    fn evaluate_reader_inner<R: std::io::Read, W: std::io::Write>(
        &self,
        mut reader: R,
        mut writer: W,
        pretty: bool,
    ) -> Result<bool> {
        let mut buffered = Vec::new();
        if let Some(plan) = self
            .stream_plan
            .get_or_init(|| StreamPlan::from_ast(&self.ast))
        {
            if let Some(wrote) =
                plan.evaluate_reader(&mut reader, &mut writer, pretty, &mut buffered)?
            {
                return Ok(wrote);
            }
        }
        reader
            .read_to_end(&mut buffered)
            .map_err(|e| Error::InvalidJson(format!("I/O error reading JSON: {e}")))?;
        let input = String::from_utf8(buffered)
            .map_err(|_| Error::InvalidJson("invalid UTF-8 in JSON input".to_string()))?;
        let output = if pretty {
            self.evaluate_json_pretty(&input)?
        } else {
            self.evaluate_json(&input)?
        };
        match output {
            Some(output) => {
                writer
                    .write_all(output.as_bytes())
                    .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Evaluates this expression against a JSON string and serializes the result to pretty JSON.
    ///
    /// Returns `Ok(None)` when the expression evaluates to JSONata `undefined`.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `input` is invalid JSON or evaluation fails.
    pub fn evaluate_json_pretty(&self, input: &str) -> Result<Option<String>> {
        if let Some(plan) = self
            .direct_plan
            .get_or_init(|| DirectPlan::from_ast(&self.ast))
        {
            if let DirectResult::Evaluated(result) = plan.evaluate_json(input)? {
                return Ok(result);
            }
        }
        if let Some(plan) = self
            .stream_plan
            .get_or_init(|| StreamPlan::from_ast(&self.ast))
        {
            if let DirectResult::Evaluated(result) = plan.evaluate_json(input, true)? {
                return Ok(result);
            }
        }
        let mut ctx = Context::new();
        ctx.evaluate_json(self, input).map(ValueRef::to_json_pretty)
    }

    /// Evaluates this expression with no input document and serializes the result to compact JSON.
    ///
    /// Returns `Ok(None)` when the expression evaluates to JSONata `undefined`.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails.
    pub fn evaluate_empty(&self) -> Result<Option<String>> {
        let mut ctx = Context::new();
        ctx.evaluate_empty(self).map(ValueRef::to_json)
    }
}

impl FromStr for Expression {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone)]
enum BoundValue {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(Wtf8Buf),
    Array(Vec<BoundValue>, ArrayFlags),
    Object(Vec<(String, BoundValue)>),
    Range(isize, isize),
}

impl BoundValue {
    fn from_value(value: &Value<'_>) -> Self {
        match value {
            Value::Undefined
            | Value::Lambda { .. }
            | Value::NativeFn { .. }
            | Value::Transformer { .. }
            | Value::Regex(..)
            | Value::RegexNext { .. } => Self::Undefined,
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => Self::Number(*n),
            Value::String(s) => {
                let mut buf = Wtf8Buf::with_capacity(s.len());
                buf.push_wtf8(s.as_wtf8());
                Self::String(buf)
            }
            Value::Array(items, flags) => {
                Self::Array(items.iter().map(|v| Self::from_value(v)).collect(), *flags)
            }
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (k.to_owned(), Self::from_value(v)))
                    .collect(),
            ),
            Value::Range(r) => Self::Range(r.start(), r.end()),
        }
    }

    fn contains_range(&self) -> bool {
        match self {
            Self::Range(_, _) => true,
            Self::Array(items, _) => items.iter().any(Self::contains_range),
            Self::Object(entries) => entries.iter().any(|(_, value)| value.contains_range()),
            Self::Undefined | Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) => {
                false
            }
        }
    }

    fn to_value<'a>(&self, arena: &'a Bump) -> &'a Value<'a> {
        match self {
            Self::Undefined => Value::undefined(),
            Self::Null => Value::null(arena),
            Self::Bool(b) => Value::bool(*b),
            Self::Number(n) => Value::number(arena, *n),
            Self::String(s) => Value::string_wtf8(arena, s.as_wtf8()),
            Self::Array(items, flags) => {
                let array = Value::array_with_capacity(arena, items.len(), *flags);
                for item in items {
                    array.push(item.to_value(arena));
                }
                array
            }
            Self::Object(entries) => {
                let object = Value::object_with_capacity(arena, entries.len());
                for (key, value) in entries {
                    object.insert(key, value.to_value(arena));
                }
                object
            }
            Self::Range(start, end) => Value::range(arena, *start, *end),
        }
    }
}

/// A value that can be bound to a JSONata variable via [`Context::bind`].
#[derive(Debug, Clone)]
pub struct Binding(BoundValue);

impl Binding {
    /// Creates a JSON `null` binding.
    #[must_use]
    pub const fn null() -> Self {
        Self(BoundValue::Null)
    }

    /// Creates a JSONata `undefined` binding.
    #[must_use]
    pub const fn undefined() -> Self {
        Self(BoundValue::Undefined)
    }
}

impl From<bool> for Binding {
    fn from(value: bool) -> Self {
        Self(BoundValue::Bool(value))
    }
}

impl From<i32> for Binding {
    fn from(value: i32) -> Self {
        Self(BoundValue::Number(f64::from(value)))
    }
}

impl From<u32> for Binding {
    fn from(value: u32) -> Self {
        Self(BoundValue::Number(f64::from(value)))
    }
}

impl TryFrom<i64> for Binding {
    type Error = Error;

    /// Converts `value` into a [`Binding`] if it can round-trip exactly through `f64`
    /// and [`ValueRef::as_i64`]. Cast explicitly (`value as f64`) when rounding is acceptable.
    fn try_from(value: i64) -> Result<Self> {
        const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
        let n = value as f64;
        if n < TWO_POW_63 && (n as i64) == value {
            Ok(Self(BoundValue::Number(n)))
        } else {
            Err(Error::InvalidBinding(format!(
                "integer {value} cannot round-trip through f64"
            )))
        }
    }
}

impl TryFrom<isize> for Binding {
    type Error = Error;

    /// Converts `value` into a [`Binding`] if it can round-trip exactly through `f64`.
    /// Cast explicitly (`value as f64`) when rounding is acceptable.
    fn try_from(value: isize) -> Result<Self> {
        Self::try_from(value as i64)
    }
}

impl TryFrom<u64> for Binding {
    type Error = Error;

    /// Converts `value` into a [`Binding`] if it can round-trip exactly through `f64`
    /// and [`ValueRef::as_u64`]. Cast explicitly (`value as f64`) when rounding is acceptable.
    fn try_from(value: u64) -> Result<Self> {
        const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
        let n = value as f64;
        if n < TWO_POW_64 && (n as u64) == value {
            Ok(Self(BoundValue::Number(n)))
        } else {
            Err(Error::InvalidBinding(format!(
                "integer {value} cannot round-trip through f64"
            )))
        }
    }
}

impl TryFrom<usize> for Binding {
    type Error = Error;

    /// Converts `value` into a [`Binding`] if it can round-trip exactly through `f64`.
    /// Cast explicitly (`value as f64`) when rounding is acceptable.
    fn try_from(value: usize) -> Result<Self> {
        Self::try_from(value as u64)
    }
}

impl From<f64> for Binding {
    fn from(value: f64) -> Self {
        Self(BoundValue::Number(value))
    }
}

impl From<&str> for Binding {
    fn from(value: &str) -> Self {
        Self(BoundValue::String(Wtf8Buf::from(value)))
    }
}

impl From<String> for Binding {
    fn from(value: String) -> Self {
        Self(BoundValue::String(Wtf8Buf::from(value.as_str())))
    }
}

impl From<Wtf8Slice<'_>> for Binding {
    fn from(value: Wtf8Slice<'_>) -> Self {
        let mut buf = Wtf8Buf::with_capacity(value.len());
        buf.push_wtf8(value);
        Self(BoundValue::String(buf))
    }
}

impl From<Wtf8Buf> for Binding {
    fn from(value: Wtf8Buf) -> Self {
        Self(BoundValue::String(value))
    }
}

impl From<ValueRef<'_>> for Binding {
    fn from(value: ValueRef<'_>) -> Self {
        Self(BoundValue::from_value(value.0))
    }
}

enum Entry {
    Data(StoredValue),
    Dynamic(BoundValue),
    Function {
        arity: usize,
        implementation: Box<UserFn>,
    },
}

/// Reusable evaluation context holding variable bindings, custom functions, limits,
/// and internal arena storage.
///
/// Variables and custom functions share a namespace. Binding or registering
/// the same name replaces its previous value. Data is stored once per binding
/// and remains available across evaluations and [`Context::reset`].
pub struct Context {
    arena: Arena,
    bindings: Vec<(String, Entry)>,
    max_depth: Option<usize>,
    time_limit: Option<Duration>,
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bindings: Vec<&str> = self.bindings.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Context")
            .field("bindings", &bindings)
            .field("max_depth", &self.max_depth)
            .field("time_limit", &self.time_limit)
            .finish_non_exhaustive()
    }
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    /// Creates an empty evaluation context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            arena: Arena::new(),
            bindings: Vec::new(),
            max_depth: None,
            time_limit: None,
        }
    }

    fn set_binding(&mut self, name: String, value: Entry) {
        if let Some((_, existing)) = self.bindings.iter_mut().find(|(k, _)| *k == name) {
            *existing = value;
        } else {
            self.bindings.push((name, value));
        }
    }

    /// Parses `json` and binds it to variable `$name` for subsequent evaluations.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidJson`] if `json` is not valid JSON.
    pub fn bind_json(&mut self, name: impl Into<String>, json: &str) -> Result<&mut Self> {
        let value = StoredValue::from_json(json)?;
        self.set_binding(name.into(), Entry::Data(value));
        Ok(self)
    }

    /// Binds a value to variable `$name` for subsequent evaluations.
    ///
    /// Accepts lossless Rust primitives (`bool`, `i32`, `u32`, `f64`, `&str`, `String`),
    /// WTF-8 strings, [`ValueRef`] handles, and [`Binding::null`] / [`Binding::undefined`].
    /// Wide integers (`i64`, `u64`, `isize`, `usize`) use checked [`Binding::try_from`]
    /// so values that cannot round-trip through `f64` are rejected unless explicitly cast.
    /// A [`ValueRef`] is copied, preserving sequences and replacing any
    /// functions (including nested ones) with undefined.
    pub fn bind(&mut self, name: impl Into<String>, value: impl Into<Binding>) -> &mut Self {
        let bound = value.into().0;
        let entry = if bound.contains_range() {
            Entry::Dynamic(bound)
        } else {
            Entry::Data(StoredValue::new(&bound))
        };
        self.set_binding(name.into(), entry);
        self
    }

    /// Registers a custom Rust function or closure as `$name` with the declared `arity`.
    ///
    /// Built-in JSONata functions cannot be overridden; attempts to register a built-in name are ignored.
    pub fn register_function<F>(
        &mut self,
        name: impl Into<String>,
        arity: usize,
        implementation: F,
    ) -> &mut Self
    where
        F: for<'a, 'e> Fn(&FunctionContext<'a, 'e>, &[ValueRef<'a>]) -> Result<ValueRef<'a>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if lookup_builtin(&name).is_some() {
            return self;
        }
        self.set_binding(
            name,
            Entry::Function {
                arity,
                implementation: Box::new(implementation),
            },
        );
        self
    }

    /// Sets the maximum evaluator recursion depth for subsequent evaluations.
    pub fn set_max_depth(&mut self, max_depth: Option<usize>) -> &mut Self {
        self.max_depth = max_depth;
        self
    }

    /// Sets the evaluation time limit for subsequent evaluations.
    pub fn set_time_limit(&mut self, time_limit: Option<Duration>) -> &mut Self {
        self.time_limit = time_limit;
        self
    }

    /// Clears all bindings, custom functions, and limits, and resets internal arena storage.
    pub fn clear(&mut self) -> &mut Self {
        self.bindings.clear();
        self.max_depth = None;
        self.time_limit = None;
        self.arena.reset();
        self
    }

    fn can_project(&self) -> bool {
        self.bindings.iter().all(|(name, entry)| {
            matches!(entry, Entry::Data(_) | Entry::Dynamic(_)) && lookup_builtin(name).is_none()
        })
    }

    fn evaluate_parsed<'a>(
        &'a self,
        expr: &Expression,
        input: &'a Value<'a>,
    ) -> Result<ValueRef<'a>> {
        let input = wrap_root_input(&self.arena, input);
        let evaluator = Evaluator::new(&self.arena, input, self.max_depth, self.time_limit);
        let frame = Frame::new_in(&self.arena);
        for (name, entry) in &self.bindings {
            let value = match entry {
                Entry::Data(value) => value.get(),
                Entry::Dynamic(value) => value.to_value(&self.arena),
                Entry::Function {
                    arity,
                    implementation,
                } => Value::nativefn_user(&self.arena, name, *arity, implementation.as_ref()),
            };
            frame.bind(name, value);
        }
        evaluator.evaluate(&expr.ast, input, &frame).map(ValueRef)
    }

    /// Resets internal arena storage while preserving bindings, custom functions, and limits.
    ///
    /// Call this between batches of [`Context::parse_json`] and [`Context::evaluate`] once
    /// previously returned [`ValueRef`] handles are no longer in use.
    pub fn reset(&mut self) -> &mut Self {
        self.arena.reset();
        self
    }

    /// Parses `input` as JSON into this context's arena for reuse across multiple evaluations.
    ///
    /// Unlike [`Context::evaluate_json`], this does not reset the arena so the returned
    /// [`ValueRef`] can be passed repeatedly to [`Context::evaluate`]. Call [`Context::reset`]
    /// after dropping the handle to reclaim arena memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidJson`] if `input` is not valid JSON.
    pub fn parse_json<'a>(&'a self, input: &str) -> Result<ValueRef<'a>> {
        Value::from_json_str(&self.arena, input).map(ValueRef)
    }

    /// Evaluates `expr` against a pre-parsed [`ValueRef`] without resetting the arena.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails or limits are exceeded.
    pub fn evaluate<'a>(&'a self, expr: &Expression, input: ValueRef<'a>) -> Result<ValueRef<'a>> {
        self.evaluate_parsed(expr, input.0)
    }

    fn can_stream(&self) -> bool {
        self.bindings.is_empty() && self.max_depth.is_none() && self.time_limit.is_none()
    }

    /// Parses `input` as JSON and evaluates `expr` against it.
    ///
    /// Resets the internal arena before evaluating, reusing previously allocated capacity.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if `input` is invalid JSON, evaluation fails, or limits are exceeded.
    pub fn evaluate_json<'a>(&'a mut self, expr: &Expression, input: &str) -> Result<ValueRef<'a>> {
        self.arena.reset();
        if self.can_stream() {
            if let Some(plan) = expr
                .stream_plan
                .get_or_init(|| StreamPlan::from_ast(&expr.ast))
            {
                if let Some(val) = plan.evaluate_into_arena(&self.arena, input)? {
                    return Ok(ValueRef(val));
                }
            }
        }
        let parsed = if self.can_project() && input.len() >= PROJECTION_MIN_BYTES {
            let mask = expr
                .field_mask
                .get_or_init(|| FieldMask::from_ast(&expr.ast));
            Value::from_json_str_projected(&self.arena, input, mask.as_ref())?
        } else {
            Value::from_json_str(&self.arena, input)?
        };
        self.evaluate_parsed(expr, parsed)
    }

    /// Evaluates `expr` with no input document (`undefined` input).
    ///
    /// Resets the internal arena before evaluating, reusing previously allocated capacity.
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] if evaluation fails or limits are exceeded.
    pub fn evaluate_empty<'a>(&'a mut self, expr: &Expression) -> Result<ValueRef<'a>> {
        self.arena.reset();
        self.evaluate_parsed(expr, Value::undefined())
    }
}

#[cfg(test)]
mod tests {
    use regress::Regex;

    use super::*;

    #[test]
    fn nested_undefined_serializes_as_valid_json() -> Result<()> {
        let mut ctx = Context::new();
        ctx.register_function("build", 0, |f, _| {
            let u = f.undefined();
            Ok(f.object([
                ("first", u),
                ("array", f.array([u, f.number(1), u, f.number(3), u])),
                ("middle", u),
                ("empty", f.object([("u", u)])),
                ("last", u),
            ]))
        });
        let result = ctx.evaluate_empty(&Expression::parse("$build()")?)?;
        let expected = r#"{"array":[null,1,null,3,null],"empty":{}}"#;
        assert_eq!(result.to_json().as_deref(), Some(expected));
        let pretty = result.to_json_pretty().unwrap();
        let parser = Context::new();
        assert_eq!(parser.parse_json(&pretty)?, parser.parse_json(expected)?);
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$string($build())")?)?,
            expected
        );
        assert_eq!(Value::undefined().serialize(false), "");

        let mut source = Context::new();
        let matched = source.evaluate_empty(&Expression::parse(r#"(/a/)("aba")"#)?)?;
        ctx.bind("matched", matched);
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$matched")?)?
                .to_json()
                .as_deref(),
            Some(r#"{"match":"a","start":0,"end":1,"groups":[]}"#)
        );
        Ok(())
    }

    #[test]
    fn rebinding_preserves_sequence_focus_and_plain_arrays() -> Result<()> {
        let mut ctx = Context::new();
        let eval = Expression::parse(r#"$eval("a[0]", $items)"#)?;
        for (path, expected) in [("items[a>0]", "[1,2]"), ("items", "1")] {
            let mut source = Context::new();
            let items = source
                .evaluate_json(&Expression::parse(path)?, r#"{"items":[{"a":1},{"a":2}]}"#)?;
            ctx.bind("items", items);
            drop(source);
            assert_eq!(
                ctx.evaluate_empty(&eval)?.to_json().as_deref(),
                Some(expected)
            );
        }
        Ok(())
    }

    #[test]
    fn bindings_share_storage_across_evaluations_and_reset() -> Result<()> {
        let mut ctx = Context::new();
        ctx.bind_json("data", r#"{"items":[1,2,3]}"#)?;
        let expr = Expression::parse("$data.items")?;
        let doc = ctx.parse_json("{}")?;
        let first = ctx.evaluate(&expr, doc)?;
        let second = ctx.evaluate(&expr, doc)?;
        assert!(std::ptr::eq(first.0, second.0));
        let ptr = std::ptr::from_ref(first.0).cast::<()>();
        ctx.reset();
        for i in 0..32 {
            ctx.bind(format!("v{i}"), i);
        }
        let mut moved = Box::new(ctx);
        let after_reset = moved.evaluate_json(&expr, "{}")?;
        assert_eq!(std::ptr::from_ref(after_reset.0).cast::<()>(), ptr);
        assert_eq!(after_reset.to_json().as_deref(), Some("[1,2,3]"));
        moved.bind_json("data", r#"{"items":[4]}"#)?;
        assert_eq!(
            moved.evaluate_empty(&expr)?.to_json().as_deref(),
            Some("[4]")
        );
        Ok(())
    }

    #[test]
    fn bound_ranges_keep_projection_and_reclaim_arena_storage() -> Result<()> {
        let source = Bump::new();
        let top = ValueRef(Value::range(&source, 1, 100));
        let nested_array = Value::array(&source, ArrayFlags::empty());
        nested_array.push(Value::range(&source, 1, 100));
        let nested_object = Value::object(&source);
        nested_object.insert("r", Value::range(&source, 1, 100));
        let plain = Value::object(&source);
        let plain_arr = Value::array(&source, ArrayFlags::empty());
        plain_arr.push(Value::number(&source, 1));
        plain_arr.push(Value::number(&source, 2));
        plain.insert("a", plain_arr);

        let mut ctx = Context::new();
        ctx.bind("top", top)
            .bind("nested_array", ValueRef(nested_array))
            .bind("nested_object", ValueRef(nested_object))
            .bind("plain", ValueRef(plain));
        drop(source);

        assert!(ctx.can_project());

        // Non-range values still share persistent storage across evaluations.
        let plain_expr = Expression::parse("$plain")?;
        let doc = ctx.parse_json("{}")?;
        let first_plain = ctx.evaluate(&plain_expr, doc)?;
        let second_plain = ctx.evaluate(&plain_expr, doc)?;
        assert!(std::ptr::eq(first_plain.0, second_plain.0));

        // Top-level and nested ranges materialize into the evaluation arena on
        // each evaluation so Range::nth allocations are reclaimed on reset.
        let cases = [
            ("$top", "$sum($top)", 5050_i64),
            ("$nested_array", "$sum($nested_array[0])", 5050_i64),
            ("$nested_object", "$sum($nested_object.r)", 5050_i64),
        ];
        for (ref_src, sum_src, expected) in cases {
            let ref_expr = Expression::parse(ref_src)?;
            let sum_expr = Expression::parse(sum_src)?;
            ctx.reset();
            let doc = ctx.parse_json("{}")?;
            let first = ctx.evaluate(&ref_expr, doc)?;
            let second = ctx.evaluate(&ref_expr, doc)?;
            assert!(!std::ptr::eq(first.0, second.0), "{ref_src}");

            assert_eq!(ctx.evaluate_json(&sum_expr, "{}")?, expected);
            let available_before_reset = ctx.arena.chunk_capacity();
            ctx.reset();
            assert!(
                ctx.arena.chunk_capacity() > available_before_reset,
                "{sum_src}"
            );
            assert_eq!(ctx.evaluate_json(&sum_expr, "{}")?, expected);
            let steady_bytes = ctx.arena.allocated_bytes();
            for _ in 0..8 {
                assert_eq!(ctx.evaluate_json(&sum_expr, "{}")?, expected);
            }
            assert!(
                ctx.arena.allocated_bytes() <= steady_bytes,
                "{sum_src}: arena grew from {steady_bytes} to {}",
                ctx.arena.allocated_bytes()
            );
        }

        // Invalid JSON passed to bind_json returns InvalidJson cleanly.
        assert!(matches!(
            ctx.bind_json("bad", "{invalid"),
            Err(Error::InvalidJson(_))
        ));
        Ok(())
    }

    #[test]
    fn last_binding_wins_across_functions_and_values() -> Result<()> {
        let mut ctx = Context::new();
        let variable = Expression::parse("$x")?;
        let call = Expression::parse("$x()")?;
        ctx.register_function("x", 0, |f, _| Ok(f.number(2)))
            .bind("x", 5);
        assert_eq!(ctx.evaluate_empty(&variable)?, 5_i64);
        assert!(ctx.evaluate_empty(&call).is_err());
        assert!(ctx.can_project());
        ctx.register_function("x", 0, |f, _| Ok(f.number(3)));
        assert!(!ctx.can_project());
        assert!(ctx.bind_json("x", "{").is_err());
        assert_eq!(ctx.evaluate_empty(&call)?, 3_i64);
        ctx.bind_json("x", "7")?;
        assert_eq!(ctx.evaluate_empty(&variable)?, 7_i64);
        ctx.register_function("x", 0, |f, _| Ok(f.number(4)))
            .bind("x", Binding::undefined());
        assert!(ctx.evaluate_empty(&variable)?.is_undefined());
        Ok(())
    }

    #[test]
    fn value_ref_partial_equality_and_checked_truthiness() -> Result<()> {
        let mut ctx = Context::new();
        for src in ["function($x){$x}", "$sum", "0/0", "[0/0]"] {
            let value = ctx.evaluate_empty(&Expression::parse(src)?)?;
            let copy = value;
            assert_ne!(value, copy);
        }
        for src in ["1/0", "[1, 1/0]", "[0, [-1/0]]"] {
            let value = ctx.evaluate_empty(&Expression::parse(src)?)?;
            assert_eq!(value.is_truthy().unwrap_err().code(), "D1001");
        }
        assert!(!ctx
            .evaluate_empty(&Expression::parse("$missing")?)?
            .is_truthy()?);
        Ok(())
    }

    #[test]
    fn register_function_simple() {
        let expr = Expression::parse("$test()").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("test", 0, |ctx, _| Ok(ctx.number(1)));

        let result = ctx.evaluate_json(&expr, r#""anything""#).unwrap();
        assert_eq!(result, 1_i64);
    }

    #[test]
    fn register_function_capturing_closures() -> Result<()> {
        let prefix = String::from("item:");
        let lookup = std::collections::HashMap::from([("a", 10_i64), ("b", 25_i64)]);

        let mut ctx = Context::new();
        ctx.register_function("tag", 1, move |ctx, args| {
            let s = args.first().and_then(|v| v.as_str()).unwrap_or("");
            Ok(ctx.string(&format!("{prefix}{s}")))
        })
        .register_function("price", 1, move |ctx, args| {
            let key = args.first().and_then(|v| v.as_str()).unwrap_or("");
            match lookup.get(key) {
                Some(&val) => Ok(ctx.number(val as f64)),
                None => Ok(ctx.undefined()),
            }
        });

        let direct = Expression::parse(r#"[$tag("x"), $price("a"), $price("missing")]"#)?;
        assert_eq!(
            ctx.evaluate_empty(&direct)?.to_json().as_deref(),
            Some(r#"["item:x",10]"#)
        );

        let mapped = Expression::parse(r#"$map(["a", "b"], $tag)"#)?;
        assert_eq!(
            ctx.evaluate_empty(&mapped)?.to_json().as_deref(),
            Some(r#"["item:a","item:b"]"#)
        );

        let mapped_lookup = Expression::parse(r#"$sum($map(["a", "b"], $price))"#)?;
        assert_eq!(ctx.evaluate_empty(&mapped_lookup)?, 35_i64);
        Ok(())
    }

    #[test]
    fn register_function_override_now() {
        let expr = Expression::parse("$now()").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("now", 0, |ctx, _| Ok(ctx.string("time for tea")));

        let result = ctx.evaluate_empty(&expr).unwrap();
        assert_ne!(result.as_str(), Some("time for tea"));
    }

    #[test]
    fn register_function_map_squareroot() {
        let expr = Expression::parse("$map([1,4,9,16], $squareroot)").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("squareroot", 1, |ctx, args| {
            let num = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
            Ok(ctx.number(num.sqrt()))
        });

        let result = ctx.evaluate_json(&expr, r#""anything""#).unwrap();
        assert_eq!(
            result
                .members()
                .filter_map(ValueRef::as_f64)
                .collect::<Vec<f64>>(),
            vec![1.0, 2.0, 3.0, 4.0]
        );
    }

    #[test]
    fn register_function_filter_even() {
        let expr = Expression::parse("$filter([1,4,9,16], $even)").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("even", 1, |ctx, args| {
            let num = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
            Ok(ctx.bool(num % 2.0 == 0.0))
        });

        let result = ctx.evaluate_json(&expr, r#""anything""#).unwrap();
        assert_eq!(
            result
                .members()
                .filter_map(ValueRef::as_f64)
                .collect::<Vec<f64>>(),
            vec![4.0, 16.0]
        );
    }

    #[test]
    fn function_context_constructors_and_metadata() {
        let expr = Expression::parse("   $build(1, 2)").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("build", 2, |ctx, args| {
            assert_eq!(ctx.name(), "build");
            assert_eq!(ctx.char_index(), 10);
            assert!(format!("{ctx:?}").contains("build"));
            let input_val = ctx.input().get("k").unwrap_or_else(|| ctx.undefined());
            let arr = ctx.array([args[0], args[1], ctx.null(), ctx.bool(true)]);
            Ok(ctx.object([
                ("in", input_val),
                ("arr", arr),
                ("msg", ctx.string("ok")),
                ("u", ctx.undefined()),
            ]))
        });

        let result = ctx.evaluate_json(&expr, r#"{"k": 9}"#).unwrap();
        assert_eq!(result.get("in").unwrap(), 9_i64);
        assert_eq!(result.get("msg").unwrap(), "ok");
        assert!(result.get("u").unwrap().is_undefined());
        let arr = result.get("arr").unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(arr.get_index(0).unwrap(), 1_i64);
        assert_eq!(arr.get_index(1).unwrap(), 2_i64);
        assert!(arr.get_index(2).unwrap().is_null());
        assert_eq!(arr.get_index(3).unwrap(), true);

        // Replacing an already-registered custom function updates it in place.
        ctx.register_function("build", 0, |ctx, _| Ok(ctx.number(99)));
        let expr2 = Expression::parse("$build()").unwrap();
        assert_eq!(ctx.evaluate_empty(&expr2).unwrap(), 99_i64);

        // ctx.input() unwraps root JSON arrays cleanly.
        ctx.register_function("first_elem", 0, |ctx, _| {
            Ok(ctx.input().get_index(0).unwrap_or_else(|| ctx.undefined()))
        });
        let arr_expr = Expression::parse("$first_elem()").unwrap();
        assert_eq!(ctx.evaluate_json(&arr_expr, "[10, 20]").unwrap(), 10_i64);
    }

    #[test]
    fn comparisons_validate_both_operands_before_propagating_undefined() -> Result<()> {
        let mut ctx = Context::new();
        for expr in ["false > $x", "$x <= false"] {
            let parsed = Expression::parse(expr)?;
            let result = ctx.evaluate_empty(&parsed);
            assert!(
                matches!(result, Err(Error::T2010BinaryOpTypes(..))),
                "{expr}"
            );
        }
        for expr in ["1 < $x", "$x >= 'abc'", "$x < $y"] {
            let parsed = Expression::parse(expr)?;
            assert!(ctx.evaluate_empty(&parsed)?.is_undefined());
        }
        Ok(())
    }

    #[test]
    fn evaluate_with_bindings_simple() -> Result<()> {
        let expr = Expression::parse("$a + $b")?;
        let mut ctx = Context::new();
        ctx.bind_json("a", "1")?.bind_json("b", "2")?;

        let result = ctx.evaluate_empty(&expr)?;
        assert_eq!(result.as_f64(), Some(3.0));
        Ok(())
    }

    #[test]
    fn evaluate_with_bindings_nested() -> Result<()> {
        let expr = Expression::parse(
            r#"[$foo[0].a + $foo[1].b, $foo[2].flag, $foo[2].empty, $foo[2].text]"#,
        )?;
        let mut ctx = Context::new();
        ctx.bind_json(
            "foo",
            r#"[{"a": 1}, {"b": 2}, {"flag": true, "empty": null, "text": "ok"}]"#,
        )?;

        let result = ctx.evaluate_empty(&expr)?;
        assert_eq!(result.to_json().as_deref(), Some(r#"[3,true,null,"ok"]"#));
        Ok(())
    }

    #[test]
    fn bind_json_bind_and_clear() -> Result<()> {
        let mut ctx1 = Context::new();
        let range_expr = Expression::parse("[1..3]")?;
        let range_val = ctx1.evaluate_empty(&range_expr)?;

        let mut ctx2 = Context::default();
        ctx2.bind_json("a", "10")?
            .bind("a", 20_i32)
            .bind_json("obj", r#"{"b":true,"n":null,"s":"hi","arr":[1,2]}"#)?
            .bind("r", range_val);
        assert!(format!("{ctx2:?}").contains("obj"));

        let expr =
            Expression::parse(r#"[$a, $sum($r), $obj.b, $obj.n, $obj.s, $count($obj.arr)]"#)?;
        let out = ctx2.evaluate_empty(&expr)?;
        assert_eq!(out.to_json().as_deref(), Some(r#"[20,6,true,null,"hi",2]"#));

        // Invalid JSON is rejected immediately by bind_json.
        let invalid_json_err = ctx2.bind_json("bad", "not json").unwrap_err();
        assert!(matches!(invalid_json_err, Error::InvalidJson(_)));
        assert!(invalid_json_err
            .to_string()
            .starts_with("Invalid JSON input:"));

        // Non-JSON ValueRef (function) binds safely as undefined.
        let fn_expr = Expression::parse("function($x){$x}")?;
        let fn_val = ctx1.evaluate_empty(&fn_expr)?;
        assert!(fn_val.is_function());
        ctx2.bind("fn_binding", fn_val);
        let check_fn = Expression::parse("$fn_binding")?;
        assert!(ctx2.evaluate_empty(&check_fn)?.is_undefined());

        // clear() resets bindings, functions, and limits.
        ctx2.set_max_depth(Some(1))
            .set_time_limit(Some(Duration::ZERO))
            .register_function("f", 0, |ctx, _| Ok(ctx.number(1)));
        ctx2.clear();
        let check_a = Expression::parse("$a")?;
        assert!(ctx2.evaluate_empty(&check_a)?.is_undefined());
        let check_add = Expression::parse("1 + 2")?;
        assert_eq!(ctx2.evaluate_empty(&check_add)?, 3_i64);
        Ok(())
    }

    #[test]
    fn bind_primitives_null_undefined_and_wtf8() -> Result<()> {
        let mut wtf8_buf = Wtf8Buf::new();
        wtf8_buf.push_code_point(wtf8::CodePoint::from_u16(0xD800));
        let mut wtf8_buf_for_slice = Wtf8Buf::new();
        wtf8_buf_for_slice.push_code_point(wtf8::CodePoint::from_u16(0xDC00));

        let mut ctx = Context::new();
        ctx.bind("null_v", Binding::null())
            .bind("undef_v", Binding::undefined())
            .bind("bool_t", true)
            .bind("bool_f", false)
            .bind("i32_v", -32_i32)
            .bind("i64_v", Binding::try_from(-64_i64)?)
            .bind("isize_v", Binding::try_from(-15_isize)?)
            .bind("u32_v", 32_u32)
            .bind("u64_v", Binding::try_from(64_u64)?)
            .bind("usize_v", Binding::try_from(15_usize)?)
            .bind("f64_v", 2.5_f64)
            .bind("str_v", "hello")
            .bind("string_v", String::from("world"))
            .bind("wtf8_buf", wtf8_buf)
            .bind("wtf8_slice", wtf8_buf_for_slice.as_wtf8());

        let expr = Expression::parse(
            "[$null_v, $bool_t, $bool_f, $i32_v, $i64_v, $isize_v, $u32_v, $u64_v, $usize_v, $f64_v, $str_v, $string_v]",
        )?;
        assert_eq!(
            ctx.evaluate_empty(&expr)?.to_json().as_deref(),
            Some(r#"[null,true,false,-32,-64,-15,32,64,15,2.5,"hello","world"]"#)
        );

        assert!(ctx
            .evaluate_empty(&Expression::parse("$undef_v")?)?
            .is_undefined());

        // WTF-8 bindings preserve lone surrogates and merge adjacent lead + trail surrogates.
        let merged = ctx.evaluate_empty(&Expression::parse("$wtf8_buf & $wtf8_slice")?)?;
        assert_eq!(merged.as_str(), Some("\u{10000}"));

        // Checked wide integer bindings accept exact round-trip values and reject lossy ones.
        let exact_u64 = 9_007_199_254_740_992_u64;
        let max_exact_u64 = 18_446_744_073_709_549_568_u64; // 2^64 - 2048
        let max_exact_i64 = 9_223_372_036_854_774_784_i64; // 2^63 - 1024
        ctx.bind("exact_u64", Binding::try_from(exact_u64)?)
            .bind("max_exact_u64", Binding::try_from(max_exact_u64)?)
            .bind("min_i64", Binding::try_from(i64::MIN)?)
            .bind("max_exact_i64", Binding::try_from(max_exact_i64)?);
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$exact_u64")?)?
                .as_u64(),
            Some(exact_u64)
        );
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$max_exact_u64")?)?
                .as_u64(),
            Some(max_exact_u64)
        );
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$min_i64")?)?
                .as_i64(),
            Some(i64::MIN)
        );
        assert_eq!(
            ctx.evaluate_empty(&Expression::parse("$max_exact_i64")?)?
                .as_i64(),
            Some(max_exact_i64)
        );

        let err_u64 = Binding::try_from(9_007_199_254_740_993_u64).unwrap_err();
        assert_eq!(err_u64.code(), "InvalidBinding");
        assert!(err_u64.message().contains("9007199254740993"));
        assert!(err_u64.to_string().starts_with("Invalid binding value:"));
        assert!(matches!(
            Binding::try_from(u64::MAX),
            Err(Error::InvalidBinding(_))
        ));
        assert!(matches!(
            Binding::try_from(9_007_199_254_740_993_i64),
            Err(Error::InvalidBinding(_))
        ));
        assert!(matches!(
            Binding::try_from(-9_007_199_254_740_993_i64),
            Err(Error::InvalidBinding(_))
        ));
        assert!(matches!(
            Binding::try_from(i64::MIN + 1),
            Err(Error::InvalidBinding(_))
        ));
        assert!(matches!(
            Binding::try_from(i64::MAX),
            Err(Error::InvalidBinding(_))
        ));
        #[cfg(target_pointer_width = "64")]
        {
            assert!(matches!(
                Binding::try_from(9_007_199_254_740_993_usize),
                Err(Error::InvalidBinding(_))
            ));
            assert!(matches!(
                Binding::try_from(usize::MAX),
                Err(Error::InvalidBinding(_))
            ));
            assert!(matches!(
                Binding::try_from(9_007_199_254_740_993_isize),
                Err(Error::InvalidBinding(_))
            ));
            assert!(matches!(
                Binding::try_from(isize::MAX),
                Err(Error::InvalidBinding(_))
            ));
        }

        // Complete lone surrogates sliced from a WTF-8 buffer still work in both bindings
        // and custom FunctionContext::string_wtf8, while splitting a code point returns None.
        let mut with_surrogate = Wtf8Buf::from("a");
        with_surrogate.push_code_point(wtf8::CodePoint::from_u16(0xD800));
        with_surrogate.push_str("b");
        let lone_slice = with_surrogate.as_wtf8().slice(1..4).unwrap();
        assert!(Wtf8Slice::from_str("é").slice(0..1).is_none());

        let mut sctx = Context::new();
        sctx.bind("surr", lone_slice)
            .register_function("mk_surr", 0, move |f, _| {
                Ok(f.string_wtf8(with_surrogate.as_wtf8().slice(1..4).unwrap()))
            });
        let bound_val = sctx.evaluate_empty(&Expression::parse("$surr")?)?;
        assert_eq!(bound_val.to_json().as_deref(), Some("\"\\ud800\""));
        let mut streamed = Vec::new();
        assert!(bound_val.write_json(&mut streamed).unwrap());
        assert_eq!(streamed, br#""\ud800""#);
        let fn_val = sctx.evaluate_empty(&Expression::parse("$mk_surr()")?)?;
        assert_eq!(fn_val.to_json().as_deref(), Some("\"\\ud800\""));
        Ok(())
    }

    #[test]
    fn expression_from_str_parses_and_reports_errors() -> Result<()> {
        let expr: Expression = "1 + 2".parse()?;
        assert_eq!(expr.evaluate_empty()?.as_deref(), Some("3"));
        assert!("(".parse::<Expression>().is_err());
        Ok(())
    }

    #[test]
    fn number_rejects_non_finite_string_conversions() -> Result<()> {
        let mut ctx = Context::new();
        for expr in [
            "$number('10e500')",
            "$number('-1e500')",
            "$number('NaN')",
            "$number('Infinity')",
        ] {
            let parsed = Expression::parse(expr)?;
            let result = ctx.evaluate_empty(&parsed);
            assert!(
                matches!(result, Err(Error::D3030NonNumericCast(..))),
                "{expr}"
            );
        }
        Ok(())
    }

    #[test]
    fn root_input_var_is_not_overridden_by_user_binding() {
        let expr = Expression::parse("$$.a").unwrap();
        let mut ctx = Context::new();

        ctx.bind_json("$", r#"{"a": 2}"#).unwrap();
        let result = ctx.evaluate_json(&expr, r#"{"a": 1}"#).unwrap();
        assert_eq!(result.as_f64(), Some(1.0));
    }

    #[test]
    fn evaluate_with_random() {
        let expr = Expression::parse("$random()").unwrap();
        let mut ctx = Context::new();

        let result = ctx.evaluate_empty(&expr).unwrap().as_f64().unwrap();
        assert!((0.0..1.0).contains(&result));
    }

    #[test]
    fn test_now_default_utc() {
        let before = datetime::now_millis();
        let expr = Expression::parse("$now()").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let after = datetime::now_millis();
        let result_str = result.as_str().unwrap();

        let utc_iso = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        assert!(
            utc_iso.find(result_str).is_some(),
            "Expected UTC ISO 8601 timestamp, got: {result_str}"
        );
        let parsed_millis = datetime::to_millis(result_str, None)
            .expect("Should parse valid ISO 8601 timestamp")
            .expect("Should produce timestamp millis");
        assert!(
            (before..=after).contains(&parsed_millis),
            "Expected {parsed_millis} within {before}..={after}"
        );
    }

    #[test]
    fn test_now_with_valid_timezone_and_format() {
        let expr =
            Expression::parse("$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P] [z]', '-0500')").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let result_str = result.as_str().unwrap();

        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(AM|PM|am|pm) GMT-05:00$").unwrap();
        assert!(
            expected_format.find_iter(result_str).next().is_some(),
            "Expected custom formatted time with timezone, got: {result_str}"
        );
    }

    #[test]
    fn test_now_with_valid_format_but_no_timezone() {
        let expr = Expression::parse("$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P]')").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let result_str = result.as_str().unwrap();

        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(AM|PM|am|pm)$").unwrap();
        assert!(
            expected_format.find_iter(result_str).next().is_some(),
            "Expected custom formatted time without timezone, got: {result_str}"
        );
    }

    #[test]
    fn test_now_with_invalid_timezone() {
        let expr = Expression::parse("$now('', 'invalid')").unwrap();
        let err = expr.evaluate_empty().unwrap_err();
        assert_eq!(
            err.to_string(),
            "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
        );
    }

    #[test]
    fn test_now_with_valid_timezone_but_no_format() {
        let expr = Expression::parse("$now('', '-0500')").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        assert_eq!(result.as_str(), Some(""));
    }

    #[test]
    fn test_now_with_too_many_arguments() {
        let expr = Expression::parse("$now('', '-0500', 'extra')").unwrap();
        let err = expr.evaluate_empty().unwrap_err();
        assert!(
            matches!(err, Error::T0410ArgumentNotValid { .. }),
            "Expected T0410 error, got: {err:?}"
        );
    }

    #[test]
    fn test_now_with_edge_case_timezones() {
        let mut ctx = Context::new();
        let expr = Expression::parse("$now('[H01]:[m01] [z]', '+1440')").unwrap();
        let result = ctx.evaluate_empty(&expr).unwrap();
        assert!(
            result.as_str().unwrap().contains("GMT+14:40"),
            "Expected GMT+14:40"
        );

        let expr_minimal = Expression::parse("$now('[H01]:[m01] [z]', '-0000')").unwrap();
        let result_minimal = ctx.evaluate_empty(&expr_minimal).unwrap();
        assert!(
            result_minimal.as_str().unwrap().contains("GMT+00:00"),
            "Expected GMT+00:00"
        );
    }

    #[test]
    fn test_custom_format_with_components() {
        let expr =
            Expression::parse("$now('[M01]/[D01]/[Y0001] [h#1]:[m01][P] [z]', '-0500')").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let result_str = result.as_str().unwrap();

        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{1,2}:\d{2}(am|pm|AM|PM) GMT-05:00$").unwrap();
        assert!(
            expected_format.find_iter(result_str).next().is_some(),
            "Expected 12-hour format with timezone, got: {result_str}"
        );
    }

    #[test]
    fn test_now_with_invalid_timezone_should_fail() {
        let expr = Expression::parse("$now('', 'invalid')").unwrap();
        let error = expr.evaluate_empty().unwrap_err();
        assert_eq!(
            error.to_string(),
            "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
        );
    }

    #[test]
    fn test_now_invalid_timezone_with_format() {
        let expr = Expression::parse("$now('[h]:[m]:[s]', 'xx')").unwrap();
        let err = expr.evaluate_empty().unwrap_err();
        assert_eq!(
            err.to_string(),
            "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
        );
    }

    #[test]
    fn test_now_invalid_format_with_timezone() {
        let expr = Expression::parse("$now('[h01]:[m01]:[s01]', 'xx')").unwrap();
        let err = expr.evaluate_empty().unwrap_err();
        assert_eq!(
            err.to_string(),
            "T0410 @ 5: Argument 2 of function \"now\" does not match function signature"
        );
    }

    #[test]
    fn test_now_non_string_and_undefined_args() {
        let mut ctx = Context::new();

        for (expr, arg_index) in [
            ("$now(123)", 1),
            ("$now(true)", 1),
            ("$now(null)", 1),
            ("$now('[H]', 123)", 2),
            ("$now(missing, 123)", 2),
        ] {
            let err = Expression::parse(expr)
                .unwrap()
                .evaluate_json("{}")
                .unwrap_err();
            assert!(
                matches!(err, Error::T0410ArgumentNotValid(_, idx, ref name, _) if idx == arg_index && name == "now"),
                "Expected T0410 for arg {arg_index} on {expr}, got: {err:?}"
            );
        }

        let utc_missing = ctx
            .evaluate_json(&Expression::parse("$now(missing)").unwrap(), "{}")
            .unwrap();
        let utc_missing_str = utc_missing.as_str().unwrap();
        assert!(utc_missing_str.ends_with('Z'), "got {utc_missing_str}");
        assert!(datetime::to_millis(utc_missing_str, None)
            .unwrap()
            .is_some());

        let tz_only = ctx
            .evaluate_json(&Expression::parse("$now(missing, '+0100')").unwrap(), "{}")
            .unwrap();
        let tz_only_str = tz_only.as_str().unwrap();
        assert!(tz_only_str.ends_with("+01:00"), "got {tz_only_str}");
        assert!(datetime::to_millis(tz_only_str, None).unwrap().is_some());

        let hour_only = ctx
            .evaluate_json(&Expression::parse("$now('[H]', missing)").unwrap(), "{}")
            .unwrap();
        let hour: u32 = hour_only.as_str().unwrap().parse().unwrap();
        assert!(hour < 24);

        let empty_pic = ctx
            .evaluate_json(&Expression::parse("$now('')").unwrap(), "{}")
            .unwrap();
        assert_eq!(empty_pic.as_str(), Some(""));

        let empty_pic_tz = ctx
            .evaluate_json(&Expression::parse("$now('', '+0100')").unwrap(), "{}")
            .unwrap();
        assert_eq!(empty_pic_tz.as_str(), Some(""));
    }

    #[test]
    fn test_from_millis_with_custom_format() {
        let expr = Expression::parse(
            "$fromMillis(1726148700000, '[M01]/[D01]/[Y0001] [H01]:[m01]:[s01] [z]')",
        )
        .unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let result_str = result.as_str().unwrap();

        let expected_format =
            Regex::new(r"^\d{2}/\d{2}/\d{4} \d{2}:\d{2}:\d{2} GMT\+\d{2}:\d{2}$").unwrap();
        assert!(
            expected_format.find_iter(result_str).next().is_some(),
            "Expected custom formatted date with timezone, got: {result_str}"
        );
    }

    #[test]
    fn test_to_millis_with_custom_format() {
        let expr = Expression::parse(
            "$toMillis('13/09/2024 13:45:00', '[D01]/[M01]/[Y0001] [H01]:[m01]:[s01]')",
        )
        .unwrap();
        let mut ctx = Context::new();
        let value = ctx.evaluate_empty(&expr).unwrap();
        assert!(value.is_number());
        assert_eq!(value.as_f64(), Some(1_726_235_100_000.0));
    }

    #[test]
    fn sum_and_join_require_an_argument_but_accept_undefined() -> Result<()> {
        let mut ctx = Context::new();
        for expr in ["$sum()", "$join()"] {
            let parsed = Expression::parse(expr)?;
            let result = ctx.evaluate_empty(&parsed);
            assert!(
                matches!(result, Err(Error::T0410ArgumentNotValid(_, 1, _, _))),
                "{expr}"
            );
        }
        for expr in ["$sum(missing)", "$join(missing)"] {
            let parsed = Expression::parse(expr)?;
            assert!(ctx.evaluate_empty(&parsed)?.is_undefined());
        }
        Ok(())
    }

    #[test]
    fn evaluate_with_reduce() {
        let expr = Expression::parse("$reduce([1..5], function($i, $j){$i * $j})").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(120.0));
    }

    #[test]
    fn evaluate_with_reduce_sum() {
        let expr = Expression::parse("$reduce([1..5], function($i, $j){$i + $j})").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(15.0));
    }

    #[test]
    fn evaluate_with_reduce_custom_initial_value() {
        let expr = Expression::parse("$reduce([1..5], function($i, $j){$i * $j}, 10)").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(1200.0));
    }

    #[test]
    fn evaluate_with_reduce_empty_array() {
        let expr = Expression::parse("$reduce([], function($i, $j){$i + $j})").unwrap();
        let mut ctx = Context::new();
        assert!(ctx.evaluate_empty(&expr).unwrap().is_undefined());
    }

    #[test]
    fn evaluate_with_reduce_single_element() {
        let expr = Expression::parse("$reduce([42], function($i, $j){$i + $j})").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(42.0));
    }

    #[test]
    fn evaluate_with_reduce_subtraction() {
        let expr = Expression::parse("$reduce([10, 3, 2], function($i, $j){$i - $j})").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(5.0));
    }

    #[test]
    fn evaluate_with_reduce_initial_value_greater() {
        let expr = Expression::parse("$reduce([1..3], function($i, $j){$i - $j}, 10)").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(4.0));
    }

    #[test]
    fn test_match_regex_with_jsonata() {
        let mut ctx = Context::new();
        let expr = Expression::parse(r#"$match("123456789", /^[0-9]{9}$/)"#).unwrap();
        let result = ctx.evaluate_empty(&expr).unwrap();
        assert_eq!(
            result.to_json().as_deref(),
            Some(r#"{"match":"123456789","index":0,"groups":[]}"#)
        );

        let expr_invalid = Expression::parse(r#"$match("12345-6789", /^[0-9]{9}$/)"#).unwrap();
        let result_invalid = ctx.evaluate_empty(&expr_invalid).unwrap();
        assert!(result_invalid.is_undefined());
    }

    #[test]
    fn length_distinguishes_incompatible_context_from_invalid_arguments() -> Result<()> {
        let length = Expression::parse("$length()")?;
        for input in ["23", "{}"] {
            assert!(matches!(
                length.evaluate_json(input),
                Err(error) if error.code() == "T0411"
            ));
        }
        let explicit = Expression::parse("$length(23)")?;
        assert!(matches!(
            explicit.evaluate_json("\"abc\""),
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
            let err = Expression::parse(expr)
                .unwrap()
                .evaluate_empty()
                .unwrap_err();
            assert_eq!(err.code(), "T0410", "Expected type error from {expr}");
        }

        let from_millis_pic = Expression::parse("$fromMillis('foo')").unwrap();
        assert_eq!(from_millis_pic.evaluate_empty().unwrap(), None);
        assert_eq!(
            from_millis_pic.evaluate_json("{}").unwrap_err().code(),
            "T0411"
        );

        let err = Expression::parse("$now('[Y0001]', 'badtz')")
            .unwrap()
            .evaluate_empty()
            .unwrap_err();
        assert!(
            matches!(err, Error::T0410ArgumentNotValid(5, 2, ref name, _) if name == "now"),
            "Expected T0410 arg 2 at pos 5 for $now bad timezone, got {err:?}"
        );

        let err = Expression::parse(
            "$toMillis('2024-06-15 00:00am', '[Y0001]-[M01]-[D01] [h01]:[m01][P]')",
        )
        .unwrap()
        .evaluate_empty()
        .unwrap_err();
        assert_eq!(err.code(), "D3136");
    }

    #[test]
    fn number_rounds_prefixed_integers_and_rejects_overflow() {
        let mut ctx = Context::new();
        let mut number = |s: &str| {
            let Ok(expr) = Expression::parse(&format!("$number('{s}')")) else {
                return Err("parse".to_string());
            };
            ctx.evaluate_empty(&expr)
                .map(|v| v.as_f64().unwrap_or(f64::NAN))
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
        let expr = Expression::parse("$millis()").unwrap();
        let mut ctx = Context::new();
        assert!(ctx.evaluate_empty(&expr).unwrap().is_number());
    }

    #[test]
    fn timestamp_cached_per_evaluation_not_across_evaluations() {
        let within =
            Expression::parse("[$millis(), $now(), ($pause(); $millis()), $now()]").unwrap();
        let mut ctx = Context::new();
        ctx.register_function("pause", 0, |f, _| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(f.undefined())
        });
        let result = ctx.evaluate_empty(&within).unwrap();
        let members: Vec<ValueRef<'_>> = result.members().collect();
        assert_eq!(members[0], members[2]);
        assert_eq!(members[1], members[3]);

        let pre_read =
            Expression::parse("($after := $pause(); [$after, $millis(), $now()])").unwrap();
        let mut pre_ctx = Context::new();
        pre_ctx.register_function("pause", 0, |f, _| {
            let start = datetime::now_millis();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while datetime::now_millis() <= start && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Ok(f.number(datetime::now_millis() as f64))
        });
        let before_eval = datetime::now_millis() as f64;
        let pre_result = pre_ctx.evaluate_empty(&pre_read).unwrap();
        let pre_members: Vec<ValueRef<'_>> = pre_result.members().collect();
        let after_pause = pre_members[0].as_f64().unwrap();
        let eval_millis = pre_members[1].as_f64().unwrap();
        assert!(
            eval_millis >= before_eval && eval_millis < after_pause,
            "Expected eval timestamp ({eval_millis}) in [{before_eval}, {after_pause})"
        );
        assert_eq!(
            pre_members[2].as_str().unwrap(),
            datetime::format_date(eval_millis, None, Some(0)).unwrap()
        );

        let expr = Expression::parse("$millis()").unwrap();
        let mut single_ctx = Context::new();
        let first = single_ctx.evaluate_empty(&expr).unwrap().as_f64().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut second = first;
        while second <= first && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
            second = single_ctx.evaluate_empty(&expr).unwrap().as_f64().unwrap();
        }
        assert!(
            second > first,
            "Expected second evaluation timestamp ({second}) > first ({first})"
        );
    }

    #[test]
    fn test_from_millis_formats_date() {
        let before = datetime::now_millis();
        let expr = Expression::parse("$fromMillis($millis(),'[Y01][M01][D01]')").unwrap();
        let mut ctx = Context::new();
        let result = ctx.evaluate_empty(&expr).unwrap();
        let after = datetime::now_millis();

        let expected_before =
            datetime::format_date(before as f64, Some("[Y01][M01][D01]"), Some(0)).unwrap();
        let expected_after =
            datetime::format_date(after as f64, Some("[Y01][M01][D01]"), Some(0)).unwrap();

        let actual = result.as_str().unwrap();
        assert!(
            actual == expected_before || actual == expected_after,
            "Expected {expected_before} or {expected_after}, got {actual}"
        );
    }

    #[test]
    fn builtin_can_be_shadowed_by_local_binding() {
        let expr = Expression::parse("($sum := function($x) { $x + 1 }; $sum(5))").unwrap();
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr).unwrap().as_f64(), Some(6.0));
    }

    #[test]
    fn function_chaining_composes_functions() -> Result<()> {
        let expr = Expression::parse(r#"($trim ~> $uppercase)("  hello  ")"#)?;
        let mut ctx = Context::new();
        assert_eq!(ctx.evaluate_empty(&expr)?.as_str(), Some("HELLO"));
        Ok(())
    }

    #[test]
    fn evaluate_timeboxed_enforces_depth_and_time_limits() -> Result<()> {
        let expr = Expression::parse("($f := function($n) { $n = 0 ? 0 : $f($n - 1) }; $f(10))")?;
        let mut ctx = Context::new();
        ctx.set_max_depth(Some(3));
        assert!(matches!(
            ctx.evaluate_empty(&expr),
            Err(Error::U1001StackOverflow)
        ));

        ctx.set_max_depth(None).set_time_limit(Some(Duration::ZERO));
        assert!(matches!(
            ctx.evaluate_empty(&expr),
            Err(Error::U1001Timeout)
        ));
        Ok(())
    }

    #[test]
    fn invoking_builtin_or_bound_function_without_dollar_suggests_dollar() -> Result<()> {
        let builtin_err = Expression::parse(r#"uppercase("hi")"#)?.evaluate_empty();
        assert!(matches!(
            builtin_err,
            Err(Error::T1005InvokedNonFunctionSuggest(_, ref name)) if name == "uppercase"
        ));

        let bound_err =
            Expression::parse("($myfn := function($x) { $x }; myfn(1))")?.evaluate_empty();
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
    fn expression_is_send_and_sync_and_context_is_send() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_send<T: Send>() {}
        assert_send_sync::<Expression>();
        assert_send::<Context>();
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn expression_evaluates_concurrently() {
        let expr = std::sync::Arc::new(Expression::parse("$sum(items.(price * qty))").unwrap());
        let handles = [1, 2].map(|scale| {
            let expr = std::sync::Arc::clone(&expr);
            std::thread::spawn(move || {
                let mut ctx = Context::new();
                let json =
                    format!(r#"{{"items":[{{"price":{scale},"qty":3}},{{"price":2,"qty":5}}]}}"#);
                ctx.evaluate_json(&expr, &json).unwrap().as_f64().unwrap()
            })
        });

        let results: Vec<f64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results, vec![13.0, 16.0]);
    }

    #[test]
    fn context_reuses_arena_across_evaluations() {
        let sum_expr = Expression::parse("$sum(nums)").unwrap();
        let max_expr = Expression::parse("$max(nums)").unwrap();

        let mut ctx = Context::new();
        for offset in [0, 10, 20] {
            let json = format!(
                r#"{{"nums":[{},{},{}]}}"#,
                1 + offset,
                2 + offset,
                3 + offset
            );
            assert_eq!(
                ctx.evaluate_json(&sum_expr, &json).unwrap().as_f64(),
                Some((6 + 3 * offset) as f64)
            );
            assert_eq!(
                ctx.evaluate_json(&max_expr, &json).unwrap().as_f64(),
                Some((3 + offset) as f64)
            );
        }
    }

    #[test]
    fn context_supports_vars_and_custom_functions() {
        let expr = Expression::parse("$double(x) + $bonus").unwrap();
        let mut ctx = Context::new();
        ctx.bind("bonus", 5)
            .register_function("double", 1, |ctx, args| {
                let n = args.first().and_then(|v| v.as_f64()).unwrap_or(0.0);
                Ok(ctx.number(n * 2.0))
            });

        assert_eq!(
            ctx.evaluate_json(&expr, r#"{"x": 7}"#).unwrap().as_f64(),
            Some(19.0)
        );
    }

    #[test]
    fn expression_ast_and_format_ast_expose_parsed_tree() -> Result<()> {
        let expr = Expression::parse("a.b")?;
        assert!(matches!(
            expr.ast().kind,
            parser::ast::AstKind::Path(ref steps) if steps.len() == 2
        ));
        let formatted = expr.format_ast();
        assert!(formatted.contains("Path"));
        assert!(formatted.contains("\"a\""));
        assert!(formatted.contains("\"b\""));
        Ok(())
    }

    #[test]
    fn expression_one_shot_helpers() -> Result<()> {
        let expr = Expression::parse(r#"{"a": x}"#)?;
        assert_eq!(
            expr.evaluate_json(r#"{"x": 1}"#)?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(
            expr.evaluate_json_pretty(r#"{"x": 1}"#)?.as_deref(),
            Some("{\n  \"a\": 1\n}")
        );

        let missing = Expression::parse("missing")?;
        assert_eq!(missing.evaluate_json("{}")?, None);
        assert_eq!(missing.evaluate_json_pretty("{}")?, None);
        assert_eq!(missing.evaluate_empty()?, None);

        let add = Expression::parse("1 + 2")?;
        assert_eq!(add.evaluate_empty()?.as_deref(), Some("3"));
        Ok(())
    }

    #[test]
    fn parse_json_evaluate_reuses_parsed_value_and_reset_reclaims_arena() -> Result<()> {
        let e1 = Expression::parse("a + $bonus")?;
        let e2 = Expression::parse("b & '!'")?;
        let mut ctx = Context::new();
        ctx.bind_json("bonus", "5")?;

        let doc = ctx.parse_json(r#"{"a": 10, "b": "hi"}"#)?;
        assert_eq!(ctx.evaluate(&e1, doc)?.as_f64(), Some(15.0));
        assert_eq!(ctx.evaluate(&e2, doc)?.as_str(), Some("hi!"));
        assert!(matches!(ctx.parse_json("bad"), Err(Error::InvalidJson(_))));

        ctx.reset();
        let reused = ctx.parse_json(r#"{"a": 1, "pad": "0123456789abcdef0123456789abcdef"}"#)?;
        assert_eq!(ctx.evaluate(&e1, reused)?.as_f64(), Some(6.0));
        let baseline = ctx.arena.allocated_bytes();
        assert!(baseline > 0);
        for _ in 0..200 {
            ctx.reset();
            let d = ctx.parse_json(r#"{"a": 1, "pad": "0123456789abcdef0123456789abcdef"}"#)?;
            assert_eq!(ctx.evaluate(&e1, d)?.as_f64(), Some(6.0));
        }
        assert!(ctx.arena.allocated_bytes() <= baseline * 4);
        Ok(())
    }

    #[test]
    fn value_ref_accessors_iterators_and_cross_context_equality() -> Result<()> {
        let expr = Expression::parse(
            r#"{"b": true, "n": 42, "neg": -7, "f": 1.5, "s": "hi", "nu": null, "arr": [10, 20], "r": [1..3], "obj": {"k1": 1, "k2": 2}}"#,
        )?;
        let mut ctx1 = Context::new();
        let mut ctx2 = Context::new();
        let v1 = ctx1.evaluate_empty(&expr)?;
        let v2 = ctx2.evaluate_empty(&expr)?;
        assert_eq!(v1, v2);

        assert!(format!("{v1:?}").contains("42"));
        assert!(format!("{v1}").contains("42"));

        // Predicates and typed getters.
        assert!(v1.is_object());
        assert!(!v1.is_array());
        assert!(v1.is_truthy()?);
        assert_eq!(v1.len(), 9);
        assert!(!v1.is_empty());
        assert_eq!(v1.as_bool(), None);
        assert_eq!(v1.as_f64(), None);
        assert_eq!(v1.as_u64(), None);
        assert_eq!(v1.as_i64(), None);
        assert_eq!(v1.as_str(), None);
        assert_eq!(v1.get_index(0), None);
        assert_eq!(v1.get("missing"), None);

        let b = v1.get("b").unwrap();
        assert!(b.is_bool() && b.is_truthy()? && b.as_bool() == Some(true));
        assert_eq!(b, true);
        assert_ne!(b, false);
        assert_ne!(b, v1);
        assert_eq!(b.len(), 0);
        assert!(b.is_empty());
        assert_eq!(b.get("x"), None);
        assert_eq!(b.members().len(), 0);
        assert_eq!(b.members().size_hint(), (0, Some(0)));
        assert_eq!(b.members().next(), None);
        assert_eq!(b.members().next_back(), None);
        assert_eq!(b.entries().len(), 0);
        assert_eq!(b.entries().size_hint(), (0, Some(0)));
        assert_eq!(b.entries().next(), None);
        assert_eq!(b.entries().next_back(), None);

        let n = v1.get("n").unwrap();
        assert!(n.is_number() && n.is_integer());
        assert_eq!(n.as_f64(), Some(42.0));
        assert_eq!(n.as_u64(), Some(42));
        assert_eq!(n.as_i64(), Some(42));
        assert_eq!(n, 42_u64);
        assert_ne!(n, 41_u64);
        assert_eq!(n, 42_i64);
        assert_ne!(n, 41_i64);

        let neg = v1.get("neg").unwrap();
        assert_eq!(neg.as_u64(), None);
        assert_eq!(neg.as_i64(), Some(-7));

        let frac = v1.get("f").unwrap();
        assert!(frac.is_number() && !frac.is_integer());
        assert_eq!(frac.as_u64(), None);
        assert_eq!(frac.as_i64(), None);

        let s = v1.get("s").unwrap();
        assert!(s.is_string() && s.as_str() == Some("hi"));
        assert_eq!(s, "hi");
        assert_ne!(s, "bye");

        let nu = v1.get("nu").unwrap();
        assert!(nu.is_null() && !nu.is_truthy()?);

        // Array and range iterators (forward, backward, exact size, Debug).
        let arr = v1.get("arr").unwrap();
        assert!(arr.is_array() && arr.len() == 2 && !arr.is_empty());
        assert_eq!(arr.get_index(0).unwrap(), 10_u64);
        assert_eq!(arr.get_index(2), None);
        let mut arr_iter = arr.members();
        assert!(format!("{arr_iter:?}").contains("ValueMembers"));
        assert_eq!(arr_iter.len(), 2);
        assert_eq!(arr_iter.size_hint(), (2, Some(2)));
        assert_eq!(arr_iter.next_back().unwrap(), 20_u64);
        assert_eq!(arr_iter.len(), 1);
        assert_eq!(arr_iter.next().unwrap(), 10_u64);
        assert_eq!(arr_iter.next(), None);

        let range = v1.get("r").unwrap();
        assert!(range.is_array() && range.len() == 3);
        assert_eq!(range.get_index(1).unwrap(), 2_i64);
        assert_eq!(range.get_index(3), None);
        let rev_range: Vec<i64> = range.members().rev().filter_map(ValueRef::as_i64).collect();
        assert_eq!(rev_range, vec![3, 2, 1]);

        // Object entries iterator (forward, backward, exact size, Debug).
        let obj = v1.get("obj").unwrap();
        let mut entries = obj.entries();
        assert!(format!("{entries:?}").contains("ValueEntries"));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries.size_hint(), (2, Some(2)));
        let (k2, val2) = entries.next_back().unwrap();
        assert_eq!(k2, "k2");
        assert_eq!(val2, 2_i64);
        let (k1, val1) = entries.next().unwrap();
        assert_eq!(k1, "k1");
        assert_eq!(val1, 1_i64);
        assert_eq!(entries.next(), None);
        Ok(())
    }

    #[test]
    fn function_and_trampoline_calls_overflow_stack_arg_buffer() {
        let mut ctx = Context::new();
        let direct =
            Expression::parse("(function($a,$b,$c,$d,$e,$f,$g,$h,$i){$a + $i})(1,2,3,4,5,6,7,8,9)")
                .unwrap();
        assert_eq!(ctx.evaluate_empty(&direct).unwrap().as_f64(), Some(10.0));

        let tail = Expression::parse(
            "($f := function($n,$a,$b,$c,$d,$e,$g,$h,$i){$n=0 ? $i : $f($n-1,$a,$b,$c,$d,$e,$g,$h,$i+1)}; $f(3,0,0,0,0,0,0,0,0))",
        )
        .unwrap();
        ctx.set_time_limit(Some(Duration::from_millis(500)));
        assert_eq!(ctx.evaluate_empty(&tail).unwrap().as_f64(), Some(3.0));
    }

    #[test]
    fn filter_index_and_path_keep_array_flags() {
        let mut ctx = Context::new();
        let filter =
            Expression::parse("$filter([10, 20, 30], function($v, $i) { $i = 1 })").unwrap();
        assert_eq!(
            ctx.evaluate_empty(&filter).unwrap().to_json().as_deref(),
            Some("20")
        );

        let nested = Expression::parse("a.(b[])").unwrap();
        assert_eq!(
            ctx.evaluate_json(&nested, r#"{"a":{"b":1}}"#)
                .unwrap()
                .to_json()
                .as_deref(),
            Some("1")
        );

        let arr = Expression::parse("a[]").unwrap();
        assert_eq!(
            ctx.evaluate_json(&arr, r#"{"a":[1,2]}"#)
                .unwrap()
                .to_json()
                .as_deref(),
            Some("[1,2]")
        );

        let indexed = Expression::parse("a.(b[0][])").unwrap();
        assert_eq!(
            ctx.evaluate_json(&indexed, r#"{"a":{"b":[1]}}"#)
                .unwrap()
                .to_json()
                .as_deref(),
            Some("1")
        );

        let empty_sort = Expression::parse("a^($)[]").unwrap();
        assert!(ctx.evaluate_json(&empty_sort, "{}").unwrap().is_undefined());
    }

    #[test]
    fn path_sort_does_not_mutate_input_and_step_preserves_empty_or_flattens_singleton_sequence(
    ) -> Result<()> {
        let mut ctx = Context::new();
        let sort_expr = Expression::parse(r#"{"sorted": a^($), "orig": a}"#)?;
        let sort_res = ctx.evaluate_json(&sort_expr, r#"{"a":[3,1,2]}"#)?;
        assert_eq!(
            sort_res.get("sorted").unwrap().to_json().as_deref(),
            Some("[1,2,3]")
        );
        assert_eq!(
            sort_res.get("orig").unwrap().to_json().as_deref(),
            Some("[3,1,2]")
        );

        let empty_member = Expression::parse("items.a")?;
        assert_eq!(
            ctx.evaluate_json(&empty_member, r#"{"items":[{"a":[]},{"b":1}]}"#)?
                .to_json()
                .as_deref(),
            Some("[]")
        );

        let singleton_seq = Expression::parse("items.(a[])")?;
        assert_eq!(
            ctx.evaluate_json(&singleton_seq, r#"{"items":[{"a":1},{"b":2}]}"#)?
                .to_json()
                .as_deref(),
            Some("1")
        );
        Ok(())
    }

    #[test]
    fn fast_path_group_object_preserves_two_pass_semantics() {
        let eval = |expr: &str, input: &str| Expression::parse(expr).unwrap().evaluate_json(input);

        // Binding in value must not leak to a later key in the same object.
        assert_eq!(
            eval(r#"{"a": $x := "b", $x: 2}"#, "{}").unwrap().as_deref(),
            Some(r#"{"a":"b"}"#)
        );
        // Binding in a later key must be visible to an earlier value.
        let mut ctx = Context::new();
        let bound_expr = Expression::parse(r#"{"a": $x, $x := "b": 2}"#).unwrap();
        let bound_from_key = ctx.evaluate_json(&bound_expr, "{}").unwrap();
        assert_eq!(bound_from_key.get("a").unwrap().as_str(), Some("b"));
        assert_eq!(bound_from_key.get("b").unwrap().as_f64(), Some(2.0));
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
            eval(r#"{k: 1}"#, r#"{"k":"foo"}"#).unwrap().as_deref(),
            Some(r#"{"foo":1}"#)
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
            .as_deref(),
            Some("9")
        );
        // Non-plain literal keys with predicates must bypass literal-key fast path.
        assert_eq!(
            eval(r#"{"a"[false]: 1}"#, "{}").unwrap().as_deref(),
            Some("{}")
        );
        assert_eq!(
            eval(r#"a{"a"[false]: $}"#, r#"{"a":[1,2]}"#)
                .unwrap()
                .as_deref(),
            Some("{}")
        );
    }

    #[test]
    fn fast_path_literal_comparisons_and_errors() {
        let eval = |expr: &str| Expression::parse(expr).unwrap().evaluate_json("{}");

        assert_eq!(eval(r#""a" < "a""#).unwrap().as_deref(), Some("false"));
        assert_eq!(eval(r#""a" <= "b""#).unwrap().as_deref(), Some("true"));
        assert_eq!(eval(r#""b" > "a""#).unwrap().as_deref(), Some("true"));
        assert_eq!(eval(r#""a" > "a""#).unwrap().as_deref(), Some("false"));
        assert_eq!(eval(r#""b" >= "a""#).unwrap().as_deref(), Some("true"));

        // T2009 formatting must match the slow path (Value::Display uses Debug formatting).
        let mismatch = |res: Result<Option<String>>| match res {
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
        assert_eq!(eval("1 = 1[false]").unwrap().as_deref(), Some("false"));
        assert_eq!(eval("1 < 2[false]").unwrap(), None);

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
        let eval = |expr: &str, input: &str| Expression::parse(expr).unwrap().evaluate_json(input);

        // Empty array must not eagerly validate a variable predicate.
        let arena = Arena::new();
        let ast = parser::parse("[][$x]").unwrap();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        frame.bind("x", Value::number(&arena, f64::INFINITY));
        assert!(evaluator
            .evaluate(&ast, Value::undefined(), &frame)
            .unwrap()
            .is_undefined());

        // Variable predicates, bare $, tuple streams, and non-plain numeric predicates.
        assert_eq!(eval("[10, 20][0[false]]", "{}").unwrap(), None);
        assert_eq!(
            eval("[true, false][$]", "{}").unwrap().as_deref(),
            Some("true")
        );
        assert_eq!(
            eval("a@$v[$v].$v", r#"{"a":[true,false,true]}"#)
                .unwrap()
                .as_deref(),
            Some("[true,true]")
        );
        assert_eq!(
            eval("($i := 1; [10, 20, 30][$i])", "{}")
                .unwrap()
                .as_deref(),
            Some("20")
        );
        assert_eq!(
            eval("($idx := [0, 2]; [10, 20, 30][$idx])", "{}")
                .unwrap()
                .as_deref(),
            Some("[10,30]")
        );
        assert_eq!(
            eval(r#"[{"k":"a"},{"k":""}][k]"#, "{}").unwrap().as_deref(),
            Some(r#"{"k":"a"}"#)
        );
        assert_eq!(eval("[1..5][1 + 1]", "{}").unwrap().as_deref(), Some("3"));
        assert_eq!(
            eval("a@$v[1 + 1].$v", r#"{"a":[10,20,30]}"#)
                .unwrap()
                .as_deref(),
            Some("30")
        );
        assert_eq!(
            eval(r#"a@$v["hi"].$v"#, r#"{"a":[1,2]}"#)
                .unwrap()
                .as_deref(),
            Some("[1,2]")
        );
        assert_eq!(eval(r#"a@$v[""].$v"#, r#"{"a":[1,2]}"#).unwrap(), None);

        // Path fast-path guards: limits and array-to-sort transition.
        let depth_limited = Expression::parse("a.b").unwrap();
        let mut ctx = Context::new();
        ctx.set_max_depth(Some(1));
        assert!(matches!(
            ctx.evaluate_json(&depth_limited, r#"{"a":{"b":1}}"#),
            Err(Error::U1001StackOverflow)
        ));
        assert_eq!(eval("a^($)", r#"{"a":[]}"#).unwrap(), None);
        assert_eq!(eval("a^($)", r#"{"a":[1]}"#).unwrap().as_deref(), Some("1"));
    }

    #[test]
    fn projection_skips_unreferenced_fields_above_threshold() -> Result<()> {
        let big_doc = format!(r#"{{"a": 42, "junk": "{}"}}"#, "x".repeat(4096));

        let expr = Expression::parse("a")?;
        let mut ctx = Context::new();
        ctx.bind_json("plain", "1")?;
        assert!(ctx.can_project());
        assert_eq!(ctx.evaluate_json(&expr, &big_doc)?.as_f64(), Some(42.0));
        assert!(
            ctx.arena.allocated_bytes() < 2048,
            "expected Context::evaluate_json to skip unreferenced junk, allocated {}",
            ctx.arena.allocated_bytes()
        );

        // Registering a custom function or shadowing a builtin disables projection.
        ctx.register_function("custom", 0, |ctx, _| Ok(ctx.undefined()));
        assert!(!ctx.can_project());
        ctx.clear();
        assert!(ctx.can_project());
        ctx.bind_json("count", "1")?;
        assert!(!ctx.can_project());
        Ok(())
    }

    #[test]
    fn lone_surrogates_preserve_identity_serialization_and_url_encoding() -> Result<()> {
        let eval_json =
            |expr: &str| -> Result<Option<String>> { Expression::parse(expr)?.evaluate_empty() };

        // Lone surrogates remain distinct from each other and from U+FFFD.
        assert_eq!(
            eval_json(r#"'\uD800' = '\uDC00'"#)?.as_deref(),
            Some("false")
        );
        assert_eq!(
            eval_json(r#"'\uD800' = '\uFFFD'"#)?.as_deref(),
            Some("false")
        );
        assert_eq!(
            eval_json(r#"'\uD800' = '\uD800'"#)?.as_deref(),
            Some("true")
        );
        assert_eq!(
            eval_json(r#"'\uD800' < '\uDC00'"#)?.as_deref(),
            Some("true")
        );

        // Concatenation merges adjacent lead + trail surrogates into a supplementary scalar.
        assert_eq!(
            eval_json(r#"('\uD800' & '\uDC00') = '\uD800\uDC00'"#)?.as_deref(),
            Some("true")
        );
        assert_eq!(
            eval_json(r#"$length('\uD800' & '\uDC00')"#)?.as_deref(),
            Some("1")
        );
        assert_eq!(
            eval_json(r#"$length('\uDC00' & '\uD800')"#)?.as_deref(),
            Some("2")
        );

        // JSON serialization escapes lone surrogates as \uXXXX.
        assert_eq!(
            eval_json(r#"$pad('x', 5, '\uD800')"#)?.as_deref(),
            Some(r#""x\ud800\ud800\ud800\ud800""#)
        );
        assert_eq!(
            eval_json(r#"$substring('a😀b\uD800c', -3)"#)?.as_deref(),
            Some(r#""b\ud800c""#)
        );
        assert_eq!(
            eval_json(r#"$substring('\uDC00\uD800a', 0, 2)"#)?.as_deref(),
            Some(r#""\udc00\ud800""#)
        );
        assert_eq!(
            eval_json(r#"$pad('\uD800', 2, '\uDC00')"#)?.as_deref(),
            Some("\"\u{10000}\"")
        );

        // String builtins preserve lone surrogates losslessly.
        assert_eq!(
            eval_json(r#"$uppercase('a\uD800b')"#)?.as_deref(),
            Some(r#""A\ud800B""#)
        );
        assert_eq!(
            eval_json(r#"$lowercase('A\uDC00B')"#)?.as_deref(),
            Some(r#""a\udc00b""#)
        );
        assert_eq!(
            eval_json(r#"$trim('  \uD800  \uDC00  ')"#)?.as_deref(),
            Some(r#""\ud800 \udc00""#)
        );
        assert_eq!(
            eval_json(r#"$join(['\uD800', '\uDC00'])"#)?.as_deref(),
            Some("\"\u{10000}\"")
        );
        assert_eq!(
            eval_json(r#"$substringBefore('a\uD800b', '\uD800')"#)?.as_deref(),
            Some(r#""a""#)
        );
        assert_eq!(
            eval_json(r#"$substringAfter('a\uD800b', '\uD800')"#)?.as_deref(),
            Some(r#""b""#)
        );
        assert_eq!(
            eval_json(r#"$contains('a\uD800b', '\uD800')"#)?.as_deref(),
            Some("true")
        );
        assert_eq!(
            eval_json(r#"$contains('a\uD800b', '\uDC00')"#)?.as_deref(),
            Some("false")
        );
        assert_eq!(
            eval_json(r#"$replace('a\uD800b', '\uD800', '\uDC00')"#)?.as_deref(),
            Some(r#""a\udc00b""#)
        );
        assert_eq!(
            eval_json(r#"$split('a\uD800b', '\uD800')"#)?.as_deref(),
            Some(r#"["a","b"]"#)
        );
        assert_eq!(
            eval_json(r#"$split('\uD800\uDC00\uD800', '')"#)?.as_deref(),
            Some("[\"\u{10000}\",\"\\ud800\"]")
        );
        assert_eq!(
            eval_json(r#"$decodeUrl('\uD800%20\uDC00')"#)?.as_deref(),
            Some(r#""\ud800 \udc00""#)
        );

        // $encodeUrl / $encodeUrlComponent reject lone surrogates with D3140,
        // while validly encoding U+FFFD (replacement character) to %EF%BF%BD.
        assert_eq!(
            eval_json(r#"$encodeUrl('\uFFFD')"#)?.as_deref(),
            Some(r#""%EF%BF%BD""#)
        );
        assert_eq!(
            eval_json(r#"$encodeUrlComponent('\uFFFD')"#)?.as_deref(),
            Some(r#""%EF%BF%BD""#)
        );
        assert_eq!(
            eval_json(r#"$encodeUrl('\uD800')"#).unwrap_err().code(),
            "D3140"
        );
        assert_eq!(
            eval_json(r#"$encodeUrlComponent('\uDC00')"#)
                .unwrap_err()
                .code(),
            "D3140"
        );
        assert_eq!(
            eval_json(r#"$eval("$encodeUrl('\uD800')")"#)
                .unwrap_err()
                .code(),
            "D3121"
        );

        // ValueRef WTF-8 accessors, cross-context equality, bind_value round-trip,
        // and FunctionContext::string_wtf8.
        let high_expr = Expression::parse(r#"'\uD800'"#)?;
        let low_expr = Expression::parse(r#"'\uDC00'"#)?;
        let mut ctx1 = Context::new();
        let mut ctx2 = Context::new();
        let high = ctx1.evaluate_empty(&high_expr)?;
        let low = ctx2.evaluate_empty(&low_expr)?;

        assert_ne!(high, low);
        assert_eq!(high.as_str(), None);
        assert_eq!(high.as_str_lossy().as_deref(), Some("\u{FFFD}"));
        assert_eq!(
            high.as_wtf8().map(|s| s.to_escaped_utf8().into_owned()),
            Some("\\uD800".to_string())
        );

        let num_expr = Expression::parse("1")?;
        let num = ctx2.evaluate_empty(&num_expr)?;
        assert_eq!(num.as_wtf8(), None);
        assert_eq!(num.as_str_lossy(), None);

        // bind preserves lone surrogates losslessly across contexts.
        ctx2.bind("lead", high);
        let merge_expr = Expression::parse(r#"$lead & '\uDC00'"#)?;
        assert_eq!(
            ctx2.evaluate_empty(&merge_expr)?.as_str(),
            Some("\u{10000}")
        );

        // FunctionContext::string_wtf8 returns a WTF-8 string preserving lone surrogates.
        ctx2.register_function("echo_wtf8", 1, |ctx, args| {
            let slice = args[0].as_wtf8().expect("wtf8 arg");
            Ok(ctx.string_wtf8(slice))
        });
        let echo_expr = Expression::parse(r#"$echo_wtf8('\uD800') & '\uDC00'"#)?;
        assert_eq!(ctx2.evaluate_empty(&echo_expr)?.as_str(), Some("\u{10000}"));
        Ok(())
    }

    #[test]
    fn context_can_stream_checks_all_guards() -> Result<()> {
        let mut ctx = Context::new();
        assert!(ctx.can_stream());

        let mut with_binding = Context::new();
        with_binding.bind_json("x", "1")?;
        assert!(!with_binding.can_stream());

        let mut with_depth = Context::new();
        with_depth.set_max_depth(Some(32));
        assert!(!with_depth.can_stream());

        let mut with_limit = Context::new();
        with_limit.set_time_limit(Some(std::time::Duration::from_secs(5)));
        assert!(!with_limit.can_stream());

        // Verify Context::evaluate_json respects time limits instead of bypassing via StreamPlan.
        let mut big = String::with_capacity(300_000);
        big.push('[');
        for i in 0..8000 {
            if i > 0 {
                big.push(',');
            }
            big.push_str(r#"{"v":1,"pad":"xxxxxxxxxxxxxxxxxxxx"}"#);
        }
        big.push(']');
        let expr = Expression::parse("$sum(v)")?;
        assert_eq!(ctx.evaluate_json(&expr, &big)?.as_f64(), Some(8000.0));

        let mut zero_limit = Context::new();
        zero_limit.set_time_limit(Some(std::time::Duration::ZERO));
        assert!(zero_limit.evaluate_json(&expr, &big).is_err());
        Ok(())
    }
}
