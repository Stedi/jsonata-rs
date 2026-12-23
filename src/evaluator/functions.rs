use base64::Engine;
use hashbrown::HashSet;
use rand::RngExt;
use uuid::Uuid;

use crate::datetime;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;

use crate::{CodePoint, Error, Result, Wtf8Buf, Wtf8Slice, Wtf8String};

use super::frame::Frame;
use super::value::serialize::{DumpFormatter, PrettyFormatter, Serializer};
use super::value::{ArrayFlags, Value};
use super::Evaluator;

mod arguments;
mod matcher;
use arguments::Pattern;

macro_rules! min_args {
    ($context:ident, $args:ident, $min:literal) => {
        if $args.len() < $min {
            return Err(Error::T0410ArgumentNotValid(
                $context.char_index,
                $min,
                $context.name.to_string(),
                None,
            ));
        }
    };
}

macro_rules! max_args {
    ($context:ident, $args:ident, $max:literal) => {
        if $args.len() > $max {
            let value = $args
                .get($max)
                .copied()
                .filter(|v| !v.is_undefined())
                .map(|v| v.serialize(false));
            return Err(Error::T0410ArgumentNotValid(
                $context.char_index,
                $max + 1,
                $context.name.to_string(),
                value,
            ));
        }
    };
}

macro_rules! bad_arg {
    ($context:ident, $index:literal) => {
        return Err(Error::T0410ArgumentNotValid(
            $context.char_index,
            $index,
            $context.name.to_string(),
            None,
        ))
    };
}

macro_rules! assert_arg {
    ($condition: expr, $context:ident, $index:literal) => {
        if !($condition) {
            bad_arg!($context, $index);
        }
    };
}

/// The string argument at a 1-based index, or `None` when it's omitted or undefined.
macro_rules! optional_string_arg {
    ($context:ident, $args:ident, $index:literal) => {
        match $args.get($index - 1) {
            Some(arg) if !arg.is_undefined() => {
                assert_arg!(arg.is_string(), $context, $index);
                Some(arg.as_str())
            }
            _ => None,
        }
    };
}

macro_rules! assert_array_of_type {
    ($condition:expr, $context:ident, $index:literal, $t:literal) => {
        if !($condition) {
            return Err(Error::T0412ArgumentMustBeArrayOfType(
                $context.char_index,
                $index,
                $context.name.to_string(),
                $t.to_string(),
            ));
        };
    };
}

mod format_number;
mod integer_picture;

pub use format_number::fn_format_number;
pub use integer_picture::{fn_format_integer, fn_parse_integer};

#[derive(Clone)]
pub struct FunctionContext<'a, 'e> {
    pub name: &'a str,
    pub char_index: usize,
    pub input: &'a Value<'a>,
    pub frame: Frame<'a>,
    pub evaluator: &'e Evaluator<'a>,
    pub arena: &'a Bump,
}

pub(crate) type NativeFn<'a> =
    fn(FunctionContext<'a, '_>, &[&'a Value<'a>]) -> Result<&'a Value<'a>>;

pub(crate) fn lookup_builtin<'a>(name: &str) -> Option<(&'static str, usize, NativeFn<'a>)> {
    Some(match name {
        "abs" => ("abs", 1, fn_abs),
        "append" => ("append", 2, fn_append),
        "assert" => ("assert", 2, fn_assert),
        "average" => ("average", 1, fn_average),
        "base64decode" => ("base64decode", 1, fn_base64_decode),
        "base64encode" => ("base64encode", 1, fn_base64_encode),
        "boolean" => ("boolean", 1, fn_boolean),
        "ceil" => ("ceil", 1, fn_ceil),
        "clone" => ("clone", 1, fn_clone),
        "contains" => ("contains", 2, fn_contains),
        "count" => ("count", 1, fn_count),
        "decodeUrl" => ("decodeUrl", 1, fn_decode_url),
        "decodeUrlComponent" => ("decodeUrlComponent", 1, fn_decode_url_component),
        "distinct" => ("distinct", 1, fn_distinct),
        "each" => ("each", 2, fn_each),
        "encodeUrl" => ("encodeUrl", 1, fn_encode_url),
        "encodeUrlComponent" => ("encodeUrlComponent", 1, fn_encode_url_component),
        "error" => ("error", 1, fn_error),
        "eval" => ("eval", 2, fn_eval),
        "exists" => ("exists", 1, fn_exists),
        "fromMillis" => ("fromMillis", 3, from_millis),
        "toMillis" => ("toMillis", 2, to_millis),
        "single" => ("single", 2, single),
        "filter" => ("filter", 2, fn_filter),
        "floor" => ("floor", 1, fn_floor),
        "formatBase" => ("formatBase", 2, fn_format_base),
        "formatInteger" => ("formatInteger", 2, fn_format_integer),
        "formatNumber" => ("formatNumber", 3, fn_format_number),
        "join" => ("join", 2, fn_join),
        "keys" => ("keys", 1, fn_keys),
        "length" => ("length", 1, fn_length),
        "lookup" => ("lookup", 2, fn_lookup),
        "lowercase" => ("lowercase", 1, fn_lowercase),
        "map" => ("map", 2, fn_map),
        "match" => ("match", 2, fn_match),
        "max" => ("max", 1, fn_max),
        "merge" => ("merge", 1, fn_merge),
        "min" => ("min", 1, fn_min),
        "not" => ("not", 1, fn_not),
        "now" => ("now", 2, fn_now),
        "number" => ("number", 1, fn_number),
        "pad" => ("pad", 2, fn_pad),
        "parseInteger" => ("parseInteger", 2, fn_parse_integer),
        "power" => ("power", 2, fn_power),
        "random" => ("random", 0, fn_random),
        "reduce" => ("reduce", 3, fn_reduce),
        "replace" => ("replace", 4, fn_replace),
        "reverse" => ("reverse", 1, fn_reverse),
        "round" => ("round", 2, fn_round),
        "shuffle" => ("shuffle", 1, fn_shuffle),
        "sift" => ("sift", 2, fn_sift),
        "sort" => ("sort", 2, fn_sort),
        "split" => ("split", 3, fn_split),
        "spread" => ("spread", 1, fn_spread),
        "sqrt" => ("sqrt", 1, fn_sqrt),
        "string" => ("string", 1, fn_string),
        "substring" => ("substring", 3, fn_substring),
        "substringBefore" => ("substringBefore", 2, fn_substring_before),
        "substringAfter" => ("substringAfter", 2, fn_substring_after),
        "sum" => ("sum", 1, fn_sum),
        "trim" => ("trim", 1, fn_trim),
        "type" => ("type", 1, fn_type),
        "uppercase" => ("uppercase", 1, fn_uppercase),
        "zip" => ("zip", 1, fn_zip),
        "millis" => ("millis", 0, fn_millis),
        "uuid" => ("uuid", 0, fn_uuid),
        _ => return None,
    })
}

#[allow(clippy::needless_lifetimes)]
impl<'a, 'e> FunctionContext<'a, 'e> {
    pub fn evaluate_function(
        &self,
        proc: &'a Value<'a>,
        args: &[&'a Value<'a>],
    ) -> Result<&'a Value<'a>> {
        self.evaluator
            .apply_function(self.char_index, self.input, proc, args, &self.frame)
    }

    pub fn trampoline_evaluate_value(&self, value: &'a Value<'a>) -> Result<&'a Value<'a>> {
        self.evaluator.trampoline_evaluate_value(value)
    }

    fn apply_callback(
        &self,
        func: &'a Value<'a>,
        value: &'a Value<'a>,
        key: impl FnOnce() -> &'a Value<'a>,
        collection: &'a Value<'a>,
    ) -> Result<&'a Value<'a>> {
        let result = match func.arity() {
            0 | 1 => self.evaluate_function(func, &[value]),
            2 => self.evaluate_function(func, &[value, key()]),
            _ => self.evaluate_function(func, &[value, key(), collection]),
        }?;
        self.trampoline_evaluate_value(result)
    }
}

/// Extend the given values with value.
///
/// If the value is a single value then, append the value as is.
/// If the value is an array, extends values with the value's members.
pub fn fn_append_internal<'a>(values: &mut BumpVec<&'a Value<'a>>, value: &'a Value<'a>) {
    if value.is_undefined() {
        return;
    }

    match value {
        Value::Array(a, _) => values.extend_from_slice(a),
        Value::Range(_) => values.extend(value.members()),
        _ => values.push(value),
    }
}

pub fn fn_append<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (arg1, arg2) = match args {
        [arg1, arg2] => (*arg1, *arg2),
        [] => bad_arg!(context, 1),
        _ => bad_arg!(context, 2),
    };

    if arg1.is_undefined() {
        return Ok(arg2);
    }

    if arg2.is_undefined() {
        return Ok(arg1);
    }

    let flags = match arg1 {
        Value::Array(_, flags) => *flags,
        Value::Range(_) => ArrayFlags::empty(),
        _ => ArrayFlags::SEQUENCE,
    };

    let mut values = BumpVec::new_in(context.arena);
    fn_append_internal(&mut values, arg1);
    fn_append_internal(&mut values, arg2);

    Ok(Value::array_from(context.arena, values, flags))
}

pub fn fn_boolean<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let arg = args
        .first()
        .copied()
        .unwrap_or_else(|| context.input.unwrap_wrapped());
    if arg.is_undefined() {
        return Ok(Value::undefined());
    }
    Ok(Value::bool(arg.is_truthy_checked()?))
}

pub fn fn_map<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };
    let func = args.get(1).copied().unwrap_or_else(Value::undefined);
    assert_arg!(func.is_function(), context, 2);

    if arr.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arr, ArrayFlags::empty());

    let result = Value::array_with_capacity(context.arena, arr.len(), ArrayFlags::SEQUENCE);

    for (index, item) in arr.members().enumerate() {
        let mapped = context.apply_callback(
            func,
            item,
            || Value::number(context.arena, index as f64),
            arr,
        )?;

        if !mapped.is_undefined() {
            result.push(mapped);
        }
    }

    Ok(result)
}

pub fn fn_filter<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };
    let func = args.get(1).copied().unwrap_or_else(Value::undefined);
    assert_arg!(func.is_function(), context, 2);

    if arr.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arr, ArrayFlags::empty());

    let result = Value::array(context.arena, ArrayFlags::SEQUENCE);

    for (index, item) in arr.members().enumerate() {
        let include = context.apply_callback(
            func,
            item,
            || Value::number(context.arena, index as f64),
            arr,
        )?;

        if include.is_truthy_checked()? {
            result.push(item);
        }
    }

    Ok(result)
}

pub fn fn_each<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (obj, func) = arguments::each(&context, args)?;
    if obj.is_undefined() {
        return Ok(Value::undefined());
    }
    let result = Value::array(context.arena, ArrayFlags::SEQUENCE);
    for (key, value) in obj.entries() {
        let mapped =
            context.apply_callback(func, value, || Value::string(context.arena, key), obj)?;
        if !mapped.is_undefined() {
            result.push(mapped);
        }
    }
    Ok(result)
}

fn collect_keys<'a>(
    arena: &'a Bump,
    value: &'a Value<'a>,
    seen: &mut HashSet<&'a str>,
    result: &mut Value<'a>,
) {
    match value {
        Value::Object(map) => {
            for key in map.keys() {
                let key_str = key.as_str();
                if seen.insert(key_str) {
                    result.push(Value::string(arena, key_str));
                }
            }
        }
        Value::Array(members, _) => {
            for member in members {
                collect_keys(arena, member, seen, result);
            }
        }
        _ => {}
    }
}

pub fn fn_keys<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let obj = if args.is_empty() {
        context.input.unwrap_wrapped()
    } else {
        args[0]
    };

    if obj.is_undefined() {
        return Ok(Value::undefined());
    }

    let result = Value::array(context.arena, ArrayFlags::SEQUENCE);
    let mut seen = HashSet::new();
    collect_keys(context.arena, obj, &mut seen, result);
    Ok(result)
}

pub fn fn_merge<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&first) = args.first() else {
        bad_arg!(context, 1);
    };
    let mut array_of_objects = first;

    if array_of_objects.is_undefined() {
        return Ok(Value::undefined());
    }

    if array_of_objects.is_object() {
        array_of_objects =
            Value::wrap_in_array(context.arena, array_of_objects, ArrayFlags::empty());
    }

    assert_array_of_type!(
        array_of_objects.is_array() && array_of_objects.members().all(|member| member.is_object()),
        context,
        1,
        "objects"
    );

    let result = Value::object(context.arena);

    for obj in array_of_objects.members() {
        for (key, value) in obj.entries() {
            result.insert(key, value);
        }
    }

    Ok(result)
}

pub fn fn_string<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (input, pretty) = arguments::stringify(&context, args)?;

    if input.is_undefined() {
        return Ok(Value::undefined());
    }

    if input.is_string() {
        Ok(input)
    } else if input.is_function() {
        Ok(Value::string(context.arena, ""))
    } else if input.is_number() && !input.is_finite() {
        Err(Error::D3001StringNotFinite(context.char_index))
    } else if pretty {
        let serializer = Serializer::new(PrettyFormatter::default(), true);
        let output = serializer.serialize(input)?;
        Ok(Value::string(context.arena, &output))
    } else {
        let serializer = Serializer::new(DumpFormatter, true);
        let output = serializer.serialize(input)?;
        Ok(Value::string(context.arena, &output))
    }
}

pub fn fn_substring_before<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (Value::String(text), separator) = arguments::string(&context, args, |a| a.text())? else {
        return Ok(Value::undefined());
    };
    let slice = text.as_wtf8();
    let (before, _) = slice
        .split_once_wtf8(separator.unwrap_or(Wtf8Slice::from_str("undefined")))
        .unwrap_or((slice, slice));
    Ok(Value::string_wtf8(context.arena, before))
}

pub fn fn_substring_after<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (Value::String(text), separator) = arguments::string(&context, args, |a| a.text())? else {
        return Ok(Value::undefined());
    };
    let slice = text.as_wtf8();
    let (_, after) = slice
        .split_once_wtf8(separator.unwrap_or(Wtf8Slice::from_str("undefined")))
        .unwrap_or((slice, slice));
    Ok(Value::string_wtf8(context.arena, after))
}

pub fn fn_not<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let booled = fn_boolean(context, args)?;

    Ok(if booled.is_undefined() {
        Value::undefined()
    } else {
        Value::bool(!booled.as_bool())
    })
}

pub fn fn_lowercase<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    if let Some(valid) = text.as_str() {
        return Ok(Value::string(context.arena, &valid.to_lowercase()));
    }
    let mut out = Wtf8String::with_capacity_in(text.len(), context.arena);
    for cp in text.code_points() {
        if let Some(ch) = cp.to_char() {
            for lower in ch.to_lowercase() {
                out.push_char(lower);
            }
        } else {
            out.push_code_point(cp);
        }
    }
    Ok(context.arena.alloc(Value::String(out)))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_type<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let [value] = args else {
        bad_arg!(context, 1);
    };
    let name = match value {
        Value::Undefined => return Ok(Value::undefined()),
        Value::Null => "null",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::String(_) => "string",
        Value::Array(..) | Value::Range(_) => "array",
        Value::Object(_) => "object",
        Value::Lambda { .. }
        | Value::NativeFn { .. }
        | Value::Transformer { .. }
        | Value::Regex(_)
        | Value::RegexNext { .. } => "function",
    };
    Ok(Value::string(context.arena, name))
}

pub fn fn_uppercase<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    if let Some(valid) = text.as_str() {
        return Ok(Value::string(context.arena, &valid.to_uppercase()));
    }
    let mut out = Wtf8String::with_capacity_in(text.len(), context.arena);
    for cp in text.code_points() {
        if let Some(ch) = cp.to_char() {
            for upper in ch.to_uppercase() {
                out.push_char(upper);
            }
        } else {
            out.push_code_point(cp);
        }
    }
    Ok(context.arena.alloc(Value::String(out)))
}

fn is_trim_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r')
}

pub fn fn_trim<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    if let Some(valid) = text.as_str() {
        let mut words = valid
            .split(is_trim_whitespace)
            .filter(|word| !word.is_empty());
        let trimmed = match words.next() {
            None => String::new(),
            Some(first_word) => {
                // estimate lower bound of capacity needed
                let (lower, _) = words.size_hint();
                let mut result = String::with_capacity(lower);
                result.push_str(first_word);
                for word in words {
                    result.push(' ');
                    result.push_str(word);
                }
                result
            }
        };
        return Ok(Value::string(context.arena, &trimmed));
    }
    let mut out = Wtf8String::with_capacity_in(text.len(), context.arena);
    let mut pending_space = false;
    for cp in text.code_points() {
        if cp.to_char().is_some_and(is_trim_whitespace) {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push_char(' ');
                pending_space = false;
            }
            out.push_code_point(cp);
        }
    }
    Ok(context.arena.alloc(Value::String(out)))
}

pub fn fn_substring<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (Value::String(text), (start, length)) =
        arguments::string(&context, args, |a| Ok((a.number()?, a.optional_number()?)))?
    else {
        return Ok(Value::undefined());
    };
    let Some(start) = start.filter(|s| !s.is_nan()) else {
        return Ok(Value::string(context.arena, ""));
    };
    let count = text.code_point_count();
    let start = start.max(-(count as f64));
    // JSONata calculates the end before truncating the two slice indices.
    let end = if let Some(length) = length {
        if length <= 0.0 {
            return Ok(Value::string(context.arena, ""));
        }
        let base = if start <= -1.0 {
            count as f64 + start
        } else {
            start
        };
        (base + length) as usize
    } else {
        count
    };
    let start = start.trunc();
    let start = if start < 0.0 {
        count - (-start) as usize
    } else {
        start as usize
    };
    if start >= end {
        return Ok(Value::string(context.arena, ""));
    }

    let slice = text.as_wtf8();
    let Some((begin, _)) = slice.code_point_indices().nth(start) else {
        return Ok(Value::string(context.arena, ""));
    };
    let Some(suffix) = slice.slice(begin..slice.len()) else {
        return Ok(Value::string(context.arena, ""));
    };
    let substring = if end >= count {
        suffix
    } else {
        suffix
            .code_point_indices()
            .nth(end - start)
            .and_then(|(i, _)| suffix.slice(0..i))
            .unwrap_or(suffix)
    };
    Ok(Value::string_wtf8(context.arena, substring))
}

pub fn fn_contains<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (text_input @ Value::String(text), pattern) =
        arguments::string(&context, args, |a| a.pattern())?
    else {
        return Ok(Value::undefined());
    };
    Ok(Value::bool(match pattern {
        Pattern::Undefined => return Ok(Value::undefined()),
        Pattern::Text(token) => text.as_wtf8().contains_wtf8(token),
        Pattern::Matcher(matcher) => {
            matcher.contains(&context, text_input, &text.to_string_lossy())?
        }
    }))
}

pub fn fn_replace<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (text_input @ Value::String(text), (pattern, replacement_value, limit)) =
        arguments::string(&context, args, |a| {
            Ok((a.pattern()?, a.replacement()?, a.optional_number()?))
        })?
    else {
        return Ok(Value::undefined());
    };
    let limit_value = limit.map(|n| n.ceil() as usize);
    match pattern {
        Pattern::Undefined => Ok(Value::undefined()),
        Pattern::Text(p) if p.is_empty() => Err(Error::D3010EmptyPattern(context.char_index)),
        _ if limit.is_some_and(|n| n < 0.0) => Err(Error::D3011NegativeLimit(context.char_index)),
        Pattern::Matcher(matcher) => matcher.replace(
            &context,
            text_input,
            &text.to_string_lossy(),
            replacement_value,
            limit_value,
        ),
        Pattern::Text(pattern) => {
            let slice = text.as_wtf8();
            let replacement = match replacement_value {
                Value::String(s) => s.as_wtf8(),
                Value::Undefined => Wtf8Slice::from_str("undefined"),
                _ if limit_value == Some(0) || !slice.contains_wtf8(pattern) => {
                    return Ok(text_input)
                }
                _ => return Err(Error::D3012InvalidReplacementType(context.char_index)),
            };
            let result = slice.replace_wtf8(pattern, replacement, limit_value);
            Ok(Value::string_wtf8(context.arena, result.as_wtf8()))
        }
    }
}

pub fn fn_split<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (text_input @ Value::String(text), (separator, limit)) =
        arguments::string(&context, args, |a| Ok((a.pattern()?, a.optional_number()?)))?
    else {
        return Ok(Value::undefined());
    };
    let negative = limit.is_some_and(|n| n < 0.0);
    match separator {
        Pattern::Undefined => Ok(Value::undefined()),
        _ if negative => Err(Error::D3020NegativeLimit(context.char_index)),
        Pattern::Matcher(matcher) => {
            let substrings = matcher.split(
                &context,
                text_input,
                &text.to_string_lossy(),
                limit.map(|n| n.ceil() as usize),
            )?;
            let result =
                Value::array_with_capacity(context.arena, substrings.len(), ArrayFlags::empty());
            for substring in &substrings {
                result.push(Value::string(context.arena, substring));
            }
            Ok(result)
        }
        Pattern::Text(separator) => {
            let parts = text
                .as_wtf8()
                .split_wtf8(separator, limit.map(|n| n as usize));
            let result =
                Value::array_with_capacity(context.arena, parts.len(), ArrayFlags::empty());
            for part in parts {
                result.push(Value::string_wtf8(context.arena, part));
            }
            Ok(result)
        }
    }
}

pub fn fn_abs<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(n) = arguments::unary_number(&context, args)? else {
        return Ok(Value::undefined());
    };
    Ok(Value::number(context.arena, n.abs()))
}

pub fn fn_floor<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(n) = arguments::unary_number(&context, args)? else {
        return Ok(Value::undefined());
    };
    Ok(Value::number(context.arena, n.floor()))
}

pub fn fn_ceil<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(n) = arguments::unary_number(&context, args)? else {
        return Ok(Value::undefined());
    };
    Ok(Value::number(context.arena, n.ceil()))
}

pub fn fn_lookup_internal<'a>(arena: &'a Bump, input: &'a Value<'a>, key: &str) -> &'a Value<'a> {
    match input {
        Value::Array { .. } => {
            let result = Value::array(arena, ArrayFlags::SEQUENCE);

            for input in input.members() {
                let res = fn_lookup_internal(arena, input, key);
                match res {
                    Value::Undefined => {}
                    Value::Array { .. } => {
                        res.members().for_each(|item| result.push(item));
                    }
                    _ => result.push(res),
                };
            }

            result
        }
        Value::Object(..) => input.get_entry(key),
        _ => Value::undefined(),
    }
}

pub fn fn_lookup<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (input, Some(key)) = arguments::lookup(&context, args)? else {
        return Ok(Value::undefined());
    };
    Ok(fn_lookup_internal(
        context.arena,
        input,
        &key.to_string_lossy(),
    ))
}

pub fn fn_count<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };

    let count = match arg {
        Value::Array(a, _) => a.len() as f64,
        Value::Range(r) => r.len() as f64,
        Value::Undefined => 0.0,
        _ => 1.0,
    };

    Ok(Value::number(context.arena, count))
}

pub fn fn_max<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };

    // $max(undefined) and $max([]) return undefined
    if arg.is_undefined() || (arg.is_array() && arg.is_empty()) {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arg, ArrayFlags::empty());

    let mut max = f64::NEG_INFINITY;

    for member in arr.members() {
        assert_array_of_type!(member.is_number(), context, 1, "number");
        let n = member.as_f64();
        max = if max.is_nan() || n.is_nan() {
            f64::NAN
        } else {
            max.max(n)
        };
    }
    Ok(Value::number(context.arena, max))
}

pub fn fn_min<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };

    // $min(undefined) and $min([]) return undefined
    if arg.is_undefined() || (arg.is_array() && arg.is_empty()) {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arg, ArrayFlags::empty());

    let mut min = f64::INFINITY;

    for member in arr.members() {
        assert_array_of_type!(member.is_number(), context, 1, "number");
        let n = member.as_f64();
        min = if min.is_nan() || n.is_nan() {
            f64::NAN
        } else {
            min.min(n)
        };
    }
    Ok(Value::number(context.arena, min))
}

pub fn fn_sum<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };

    // $sum(undefined) returns undefined
    if arg.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arg, ArrayFlags::empty());

    let mut sum = 0.0;

    for member in arr.members() {
        assert_array_of_type!(member.is_number(), context, 1, "number");
        sum += member.as_f64();
    }
    Ok(Value::number(context.arena, sum))
}

pub fn fn_number<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let (arg, from_context) = if let Some(&arg) = args.first() {
        (arg, false)
    } else {
        (context.input.unwrap_wrapped(), true)
    };

    match arg {
        Value::Undefined => Ok(Value::undefined()),
        Value::Number(..) => Ok(arg),
        Value::Bool(true) => Ok(Value::number(context.arena, 1)),
        Value::Bool(false) => Ok(Value::number(context.arena, 0)),
        Value::String(s) => match s.as_str().and_then(parse_number_string) {
            Some(result) => Ok(Value::number(context.arena, result)),
            None => Err(Error::D3030NonNumericCast(
                context.char_index,
                arg.to_string(),
            )),
        },
        _ if from_context => Err(Error::T0411IncompatibleContext(
            context.char_index,
            1,
            context.name.to_string(),
        )),
        _ => bad_arg!(context, 1),
    }
}

fn parse_number_string(s: &str) -> Option<f64> {
    let number = match s.split_at_checked(2) {
        Some(("0x" | "0X", digits)) => parse_prefixed_integer(digits, 16)?,
        Some(("0o" | "0O", digits)) => parse_prefixed_integer(digits, 8)?,
        Some(("0b" | "0B", digits)) => parse_prefixed_integer(digits, 2)?,
        _ => {
            // Rust also accepts a leading plus and missing digits on either
            // side of a decimal point. Let it validate the rest, including exponents.
            let starts_with_digit =
                |part: &str| part.as_bytes().first().is_some_and(u8::is_ascii_digit);
            if !starts_with_digit(s.strip_prefix('-').unwrap_or(s))
                || s.split_once('.')
                    .is_some_and(|(_, fraction)| !starts_with_digit(fraction))
            {
                return None;
            }
            s.parse().ok()?
        }
    };
    number.is_finite().then_some(number)
}

fn parse_prefixed_integer(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }

    let bits = radix.ilog2() as i32;
    let (mut n, mut scale) = (0u128, 0i32);
    for c in digits.chars() {
        let digit = u128::from(c.to_digit(radix)?);
        if n >> (128 - bits) == 0 {
            n = (n << bits) + digit;
        } else {
            // Keep a sticky low bit so the cast can distinguish an exact
            // halfway value from one with nonzero digits beyond the u128.
            scale = scale.saturating_add(bits);
            if digit != 0 {
                n |= 1;
            }
        }
    }
    Some(n as f64 * 2f64.powi(scale))
}

pub fn fn_random<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 0);

    let v: f32 = rand::rng().random();
    Ok(Value::number(context.arena, v))
}

pub fn fn_now<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let picture = optional_string_arg!(context, args, 1);
    let timezone = optional_string_arg!(context, args, 2);
    let offset = match timezone.as_deref() {
        Some(zone) => datetime::parse_timezone_offset(zone).ok_or_else(|| {
            Error::T0410ArgumentNotValid(
                context.char_index,
                2,
                context.name.to_string(),
                args.get(1).map(|v| v.serialize(false)),
            )
        })?,
        None => 0,
    };
    let formatted = datetime::format_date(
        context.evaluator.timestamp_millis() as f64,
        picture.as_deref(),
        Some(offset),
    )?;
    Ok(Value::string(context.arena, &formatted))
}

pub fn fn_exists<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    min_args!(context, args, 1);
    max_args!(context, args, 1);

    let arg = args.first().copied().unwrap_or_else(Value::undefined);

    match arg {
        Value::Undefined => Ok(Value::bool(false)),
        _ => Ok(Value::bool(true)),
    }
}

pub fn from_millis<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (millis, (picture, timezone)) = arguments::number(&context, args, |a| {
        Ok((a.optional_text()?, a.optional_text()?))
    })?;
    let Value::Number(millis) = millis else {
        return Ok(Value::undefined());
    };
    let offset = match timezone {
        Some(zone) => datetime::parse_timezone_offset(&zone.to_string_lossy()),
        None => Some(0),
    };
    let picture = picture.map(|p| p.to_string_lossy());
    let formatted = datetime::format_date(*millis, picture.as_deref(), offset)?;
    Ok(Value::string(context.arena, &formatted))
}

pub fn fn_millis<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 0);

    Ok(Value::number(
        context.arena,
        context.evaluator.timestamp_millis() as f64,
    ))
}

pub fn fn_uuid<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 0);

    Ok(Value::string(
        context.arena,
        Uuid::new_v4().to_string().as_str(),
    ))
}

pub fn to_millis<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (timestamp, picture) = arguments::string(&context, args, |a| a.optional_text())?;
    let Value::String(timestamp) = timestamp else {
        return Ok(Value::undefined());
    };
    let picture = picture.map(|p| p.to_string_lossy());
    match datetime::to_millis(&timestamp.to_string_lossy(), picture.as_deref())? {
        Some(millis) => Ok(Value::number(context.arena, millis as f64)),
        None => Ok(Value::undefined()),
    }
}

pub fn fn_zip<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    min_args!(context, args, 1);

    if args.iter().any(|arg| arg.is_undefined()) {
        return Ok(Value::array(context.arena, ArrayFlags::empty()));
    }

    let min_length = args
        .iter()
        .map(|arg| if arg.is_array() { arg.len() } else { 1 })
        .min()
        .unwrap_or(0);

    let mut result = BumpVec::with_capacity_in(min_length, context.arena);
    for i in 0..min_length {
        let mut tuple = BumpVec::with_capacity_in(args.len(), context.arena);
        for &arg in args {
            let elem = if arg.is_array() {
                arg.get_member(i)
            } else {
                arg
            };
            tuple.push(elem);
        }
        result.push(Value::array_from(context.arena, tuple, ArrayFlags::empty()) as &Value<'a>);
    }

    Ok(Value::array_from(
        context.arena,
        result,
        ArrayFlags::empty(),
    ))
}

pub fn single<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };
    let func = if let Some(&func) = args.get(1) {
        assert_arg!(func.is_function(), context, 2);
        Some(func)
    } else {
        None
    };

    if arr.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arr, ArrayFlags::empty());

    let mut result: Option<&'a Value<'a>> = None;

    for (index, entry) in arr.members().enumerate() {
        let matched = if let Some(func) = func {
            let arity = func.arity();
            let mut func_args = Vec::with_capacity(arity.clamp(1, 3));
            func_args.push(entry);
            if arity >= 2 {
                func_args.push(Value::number(context.arena, index as f64));
            }
            if arity >= 3 {
                func_args.push(arr);
            }

            let res = context.evaluate_function(func, &func_args)?;
            let res = context.trampoline_evaluate_value(res)?;
            fn_boolean(context.clone(), &[res])?.is_truthy()
        } else {
            true
        };

        if matched {
            if result.is_some() {
                return Err(Error::D3138Error(format!(
                    "More than one value matched the predicate at index {}",
                    index
                )));
            } else {
                result = Some(entry);
            }
        }
    }

    result.ok_or_else(|| Error::D3139Error("No values matched the predicate.".to_string()))
}

pub fn fn_assert<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(&condition) = args.first() else {
        bad_arg!(context, 1);
    };
    assert_arg!(condition.is_bool() || condition.is_undefined(), context, 1);
    let message = optional_string_arg!(context, args, 2);
    if args.len() > 2 {
        bad_arg!(context, 3);
    }

    if let Value::Bool(true) = condition {
        Ok(Value::undefined())
    } else {
        Err(Error::D3141Assert(
            context.char_index,
            message
                .as_deref()
                .unwrap_or("$assert() statement failed")
                .to_string(),
        ))
    }
}

pub fn fn_error<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    if args.len() > 1 {
        bad_arg!(context, 2);
    }
    let message = optional_string_arg!(context, args, 1);

    Err(Error::D3137Error(
        context.char_index,
        message
            .as_deref()
            .unwrap_or("$error() function evaluated")
            .to_string(),
    ))
}

pub fn fn_length<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    Ok(Value::number(context.arena, text.code_point_count() as f64))
}

pub fn fn_sqrt<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(n) = arguments::unary_number(&context, args)? else {
        return Ok(Value::undefined());
    };

    if n.is_sign_negative() {
        Err(Error::D3060SqrtNegative(context.char_index, n.to_string()))
    } else {
        Ok(Value::number(context.arena, n.sqrt()))
    }
}

pub fn fn_power<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (input, exp) = arguments::number(&context, args, |a| a.number())?;
    let Value::Number(number) = input else {
        return Ok(Value::undefined());
    };

    let Some(exp) = exp else {
        return Err(Error::D3061PowUnrepresentable(
            context.char_index,
            number.to_string(),
            "undefined".to_string(),
        ));
    };

    let result = number.powf(exp);

    if exp.is_nan() || (exp.is_infinite() && number.abs() == 1.0) || !result.is_finite() {
        Err(Error::D3061PowUnrepresentable(
            context.char_index,
            number.to_string(),
            exp.to_string(),
        ))
    } else {
        Ok(Value::number(context.arena, result))
    }
}

pub fn fn_reverse<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };

    if arr.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arr, ArrayFlags::empty());

    let result = Value::array_with_capacity(context.arena, arr.len(), ArrayFlags::empty());
    arr.members().rev().for_each(|member| result.push(member));
    Ok(result)
}

#[allow(clippy::mutable_key_type)]
pub fn fn_distinct<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };
    if !arr.is_array() || arr.len() <= 1 {
        return Ok(arr);
    }

    let cap = arr.len().min(4096);
    let mut out = BumpVec::with_capacity_in(cap, context.arena);
    let mut set: HashSet<&'a Value<'a>> = HashSet::with_capacity(cap);
    match arr {
        Value::Array(items, _) => {
            for &member in items.iter() {
                if set.insert(member) {
                    out.push(member);
                }
            }
        }
        Value::Range(_) => {
            for member in arr.members() {
                if set.insert(member) {
                    out.push(member);
                }
            }
        }
        _ => unreachable!(),
    }

    Ok(Value::array_from(context.arena, out, ArrayFlags::empty()))
}

pub fn fn_join<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (strings, separator) = arguments::join(&context, args)?;
    if strings.is_undefined() || strings.is_string() {
        return Ok(strings);
    }
    assert_array_of_type!(strings.is_array(), context, 1, "string");

    let mut result = Wtf8String::with_capacity_in(1024, context.arena);
    for (index, member) in strings.members().enumerate() {
        let Value::String(text) = member else {
            return Err(Error::T0412ArgumentMustBeArrayOfType(
                context.char_index,
                1,
                context.name.to_string(),
                "string".to_string(),
            ));
        };
        if index > 0 {
            result.push_wtf8(separator);
        }
        result.push_wtf8(text.as_wtf8());
    }
    Ok(context.arena.alloc(Value::String(result)))
}

pub fn fn_sort<'a, 'e>(
    context: FunctionContext<'a, 'e>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let Some(&arr) = args.first() else {
        bad_arg!(context, 1);
    };
    let comparator = if let Some(&comp) = args.get(1) {
        assert_arg!(comp.is_function(), context, 2);
        Some(comp)
    } else {
        None
    };

    if arr.is_undefined() {
        return Ok(Value::undefined());
    }

    if !arr.is_array() || arr.len() <= 1 {
        return Ok(Value::wrap_in_array_if_needed(
            context.arena,
            arr,
            ArrayFlags::empty(),
        ));
    }

    let mut items = BumpVec::with_capacity_in(arr.len(), context.arena);
    items.extend(arr.members());
    if let Some(comparator) = comparator {
        merge_sort(
            context.arena,
            &mut items,
            &|a: &'a Value<'a>, b: &'a Value<'a>| {
                let result = context.evaluate_function(comparator, &[a, b])?;
                let result = context.trampoline_evaluate_value(result)?;
                Ok(result.is_truthy())
            },
        )?;
    } else {
        let mut all_valid_numbers = true;
        let mut all_strings = true;
        for item in &items {
            if !item.is_valid_number()? {
                all_valid_numbers = false;
            }
            if !item.is_string() {
                all_strings = false;
            }
        }
        if !all_valid_numbers && !all_strings {
            return Err(Error::D3070InvalidDefaultSort(context.char_index));
        }

        merge_sort(
            context.arena,
            &mut items,
            &|a: &'a Value<'a>, b: &'a Value<'a>| match (a, b) {
                (Value::Number(a), Value::Number(b)) => Ok(a > b),
                (Value::String(a), Value::String(b)) => Ok(a > b),
                _ => Err(Error::D3070InvalidDefaultSort(context.char_index)),
            },
        )?;
    }

    Ok(Value::array_from(context.arena, items, ArrayFlags::empty()))
}

pub fn merge_sort<'a, F>(arena: &'a Bump, items: &mut [&'a Value<'a>], comp: &F) -> Result<()>
where
    F: Fn(&'a Value<'a>, &'a Value<'a>) -> Result<bool>,
{
    fn sort_slice<'a, F>(
        items: &mut [&'a Value<'a>],
        scratch: &mut [&'a Value<'a>],
        comp: &F,
    ) -> Result<()>
    where
        F: Fn(&'a Value<'a>, &'a Value<'a>) -> Result<bool>,
    {
        let len = items.len();
        if len <= 1 {
            return Ok(());
        }
        let mid = len / 2;
        let (items_left, items_right) = items.split_at_mut(mid);
        let (scratch_left, scratch_right) = scratch.split_at_mut(mid);
        sort_slice(items_left, scratch_left, comp)?;
        sort_slice(items_right, scratch_right, comp)?;

        let (left, right) = items.split_at(mid);
        let mut left_iter = left.iter().copied().peekable();
        let mut right_iter = right.iter().copied().peekable();
        let mut out = scratch.iter_mut();
        while let (Some(&l), Some(&r)) = (left_iter.peek(), right_iter.peek()) {
            let next = if comp(l, r)? {
                right_iter.next()
            } else {
                left_iter.next()
            };
            if let (Some(slot), Some(val)) = (out.next(), next) {
                *slot = val;
            }
        }
        for (slot, val) in out.zip(left_iter.chain(right_iter)) {
            *slot = val;
        }
        items.copy_from_slice(scratch);
        Ok(())
    }

    let len = items.len();
    if len <= 1 {
        return Ok(());
    }
    let mut scratch = BumpVec::with_capacity_in(len, arena);
    scratch.resize(len, Value::undefined());
    sort_slice(items, &mut scratch, comp)
}

pub fn fn_base64_encode<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };

    let base64 = base64::engine::general_purpose::STANDARD;

    let encoded = base64.encode(text.as_bytes());

    Ok(Value::string(context.arena, &encoded))
}

pub fn fn_base64_decode<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };

    let base64 = base64::engine::general_purpose::STANDARD;

    let decoded = base64.decode(text.as_bytes());
    let data = decoded.map_err(|e| Error::D3137Error(context.char_index, e.to_string()))?;
    let decoded = String::from_utf8(data)
        .map_err(|e| Error::D3137Error(context.char_index, e.to_string()))?;

    Ok(Value::string(context.arena, &decoded))
}

pub fn fn_round<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (input, precision) = arguments::number(&context, args, |a| a.optional_number())?;
    let Value::Number(number) = input else {
        return Ok(Value::undefined());
    };

    let num = match precision.filter(|&p| !p.is_nan() && p != 0.0) {
        None => number.round_ties_even(),
        Some(p) if p.fract() != 0.0 => f64::NAN,
        Some(p) => {
            let pow = p.clamp(-1000.0, 1000.0) as i32;
            let shifted = multiply_by_pow10(*number, pow);
            multiply_by_pow10(shifted.round_ties_even(), -pow)
        }
    };
    let num = if num == 0.0 { 0.0 } else { num };

    Ok(Value::number(context.arena, num))
}

pub fn fn_reduce<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 3);

    let Some(&sequence) = args.first() else {
        bad_arg!(context, 1);
    };
    let func = args.get(1).copied().unwrap_or_else(Value::undefined);
    assert_arg!(func.is_function(), context, 2);

    if sequence.is_undefined() {
        return Ok(Value::undefined());
    }

    let arity = func.arity();
    if arity < 2 {
        return Err(Error::D3050SecondArguement(context.name.to_string()));
    }

    let sequence = Value::wrap_in_array_if_needed(context.arena, sequence, ArrayFlags::empty());

    let init = args.get(2).copied().filter(|v| !v.is_undefined());

    let mut members = sequence.members().enumerate();
    let mut accumulator = match init {
        Some(init) => init,
        None => match members.next() {
            Some((_, first)) => first,
            None => return Ok(Value::undefined()),
        },
    };

    for (index, value) in members {
        let mut callback_args = Vec::with_capacity(arity.min(4));
        callback_args.push(accumulator);
        callback_args.push(value);
        if arity >= 3 {
            callback_args.push(Value::number(context.arena, index as f64));
        }
        if arity >= 4 {
            callback_args.push(sequence);
        }

        let next = context.evaluate_function(func, &callback_args)?;
        accumulator = context.trampoline_evaluate_value(next)?;
    }

    Ok(accumulator)
}

// Shift the decimal point in base-10 scientific notation to avoid binary
// floating-point rounding drift before round-ties-even.
fn multiply_by_pow10(num: f64, pow: i32) -> f64 {
    let formatted = format!("{num:e}");
    let Some((mantissa, exp_str)) = formatted.split_once('e') else {
        return f64::NAN;
    };
    let Ok(exp) = exp_str.parse::<i32>() else {
        return f64::NAN;
    };
    format!("{mantissa}e{}", exp + pow)
        .parse::<f64>()
        .unwrap_or(f64::NAN)
}

pub fn fn_pad<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (str_value, (width, pad_char)) =
        arguments::string(&context, args, |a| Ok((a.number()?, a.optional_text()?)))?;
    let Value::String(str_to_pad) = str_value else {
        return Ok(Value::undefined());
    };
    let width = width.unwrap_or_default().trunc();
    let pad_length = width.abs() - str_to_pad.code_point_count() as f64;
    if pad_length <= 0.0 {
        return Ok(str_value);
    }
    // Check the added characters before narrowing to usize on 32-bit targets.
    if pad_length > 10_000_000.0 {
        return Err(Error::D2016PaddingTooLong(context.char_index, pad_length));
    }

    let pad_char = pad_char
        .filter(|c| !c.is_empty())
        .unwrap_or(Wtf8Slice::from_str(" "));
    let pad_count = pad_length as usize;
    let mut result =
        Wtf8String::with_capacity_in(str_to_pad.len().saturating_add(pad_count), context.arena);
    if width.is_sign_positive() {
        result.push_wtf8(str_to_pad.as_wtf8());
        for cp in pad_char.code_points().cycle().take(pad_count) {
            result.push_code_point(cp);
        }
    } else {
        for cp in pad_char.code_points().cycle().take(pad_count) {
            result.push_code_point(cp);
        }
        result.push_wtf8(str_to_pad.as_wtf8());
    }

    Ok(context.arena.alloc(Value::String(result)))
}

pub fn fn_match<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (text_input @ Value::String(text), (matcher, limit)) =
        arguments::string(&context, args, |a| Ok((a.matcher()?, a.optional_number()?)))?
    else {
        return Ok(Value::undefined());
    };
    if limit.is_some_and(|n| n < 0.0) {
        return Err(Error::D3040NegativeLimit(context.char_index));
    }
    matcher.find_matches(
        &context,
        text_input,
        &text.to_string_lossy(),
        limit.map(|n| n.ceil() as usize),
    )
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_eval<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let Some(&expr) = args.first() else {
        bad_arg!(context, 1);
    };
    if expr.is_undefined() {
        return Ok(Value::undefined());
    }
    let Value::String(expr_str) = expr else {
        bad_arg!(context, 1);
    };

    let focus = args
        .get(1)
        .copied()
        .filter(|v| !v.is_undefined())
        .unwrap_or(context.input);

    let input = if focus.is_array()
        && !focus.has_flags(ArrayFlags::SEQUENCE)
        && !focus.has_flags(ArrayFlags::WRAPPED)
    {
        Value::wrap_in_array(context.arena, focus, ArrayFlags::WRAPPED)
    } else {
        focus
    };

    let ast = crate::parser::parse(&expr_str.to_escaped_utf8())
        .map_err(|err| Error::D3120EvalSyntaxError(context.char_index, err.to_string()))?;

    context
        .evaluator
        .evaluate(&ast, input, &context.frame)
        .map_err(|err| Error::D3121EvalDynamicError(context.char_index, err.to_string()))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_average<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);
    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };

    if arg.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arg, ArrayFlags::empty());

    if arr.is_empty() {
        return Ok(Value::undefined());
    }

    let mut sum = 0.0;
    let mut count = 0usize;

    for member in arr.members() {
        assert_array_of_type!(member.is_number(), context, 1, "number");
        sum += member.as_f64();
        count += 1;
    }

    Ok(Value::number(context.arena, sum / count as f64))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_shuffle<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);
    let Some(&arg) = args.first() else {
        bad_arg!(context, 1);
    };
    if arg.is_undefined() {
        return Ok(Value::undefined());
    }

    let arr = Value::wrap_in_array_if_needed(context.arena, arg, ArrayFlags::empty());
    let mut items: Vec<&'a Value<'a>> = arr.members().collect();
    let mut rng = rand::rng();
    for i in (1..items.len()).rev() {
        let j = rng.random_range(0..=i);
        items.swap(i, j);
    }

    let result = Value::array_with_capacity(context.arena, items.len(), ArrayFlags::empty());
    for item in items {
        result.push(item);
    }
    Ok(result)
}

fn spread_inner<'a>(arena: &'a Bump, arg: &'a Value<'a>) -> &'a Value<'a> {
    if arg.is_array() {
        let result = Value::array(arena, ArrayFlags::empty());
        let mut has_non_undefined = false;
        for member in arg.members() {
            let spread = spread_inner(arena, member);
            if spread.is_undefined() {
                continue;
            }
            has_non_undefined = true;
            if spread.is_array() {
                for sub in spread.members() {
                    result.push(sub);
                }
            } else {
                result.push(spread);
            }
        }
        if has_non_undefined {
            result
        } else {
            Value::undefined()
        }
    } else if arg.is_object() {
        let result = Value::array(arena, ArrayFlags::SEQUENCE);
        for (k, v) in arg.entries() {
            let obj = Value::object_with_capacity(arena, 1);
            obj.insert(k, v);
            result.push(obj);
        }
        result
    } else {
        arg
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_spread<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 1);

    let arg = if let Some(&arg) = args.first() {
        arg
    } else if context.input.has_flags(ArrayFlags::WRAPPED) {
        context.input.get_member(0)
    } else {
        context.input
    };

    if arg.is_undefined() {
        return Ok(Value::undefined());
    }

    Ok(spread_inner(context.arena, arg))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_format_base<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (value, radix) = arguments::number(&context, args, |a| a.optional_number())?;
    let Value::Number(value) = value else {
        return Ok(Value::undefined());
    };

    let radix = radix.map_or(10.0, f64::round_ties_even);

    if !(2.0..=36.0).contains(&radix) {
        return Err(Error::D3100InvalidRadix(context.char_index, radix));
    }

    let radix_u = radix as u32;
    let rounded = value.round_ties_even();
    if !rounded.is_finite() {
        return Err(Error::D3001StringNotFinite(context.char_index));
    }

    if rounded == 0.0 {
        return Ok(Value::string(context.arena, "0"));
    }

    let negative = rounded.is_sign_negative();
    let mut mag = rounded.abs();
    let base = f64::from(radix_u);
    let mut digits = Vec::new();

    // Every finite f64 integer fits in at most 1024 base-2 digits (f64::MAX < 2^1024).
    for _ in 0..1024 {
        if mag < 1.0 {
            break;
        }
        if let Some(ch) = char::from_digit((mag % base) as u32, radix_u) {
            digits.push(ch);
        }
        mag = (mag / base).floor();
    }

    let mut out = String::with_capacity(digits.len() + usize::from(negative));
    if negative {
        out.push('-');
    }
    for ch in digits.into_iter().rev() {
        out.push(ch);
    }

    Ok(Value::string(context.arena, &out))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_sift<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (obj, func) = arguments::sift(&context, args)?;
    if obj.is_undefined() {
        return Ok(Value::undefined());
    }

    let Some(func) = func else {
        if obj.entries().len() == 0 {
            return Ok(Value::undefined());
        }
        bad_arg!(context, 2);
    };

    let result = Value::object(context.arena);
    let max_params = func.arity().min(3);
    let mut has_entries = false;

    for (key, value) in obj.entries() {
        let key_val: &'a Value<'a> = Value::string(context.arena, key);
        let all_args = [*value, key_val, obj];
        let call_args = all_args.get(..max_params).unwrap_or(&all_args);
        let keep = context.evaluate_function(func, call_args)?;
        let keep = context.trampoline_evaluate_value(keep)?;
        if keep.is_truthy_checked()? {
            result.insert(key, value);
            has_entries = true;
        }
    }

    if !has_entries {
        Ok(Value::undefined())
    } else {
        Ok(result)
    }
}

fn deep_clone_value<'a>(arena: &'a Bump, value: &'a Value<'a>) -> &'a Value<'a> {
    match value {
        Value::Array(items, flags) => {
            let cloned = Value::array_with_capacity(arena, items.len(), *flags);
            for item in items.iter() {
                cloned.push(deep_clone_value(arena, item));
            }
            cloned
        }
        Value::Object(map) => {
            let cloned = Value::object_with_capacity(arena, map.len());
            for (k, v) in map.iter() {
                cloned.insert(k.as_str(), deep_clone_value(arena, v));
            }
            cloned
        }
        _ => value.clone(arena),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_clone<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let arg = arguments::clone(&context, args)?;
    if arg.is_undefined() {
        return Ok(Value::undefined());
    }
    Ok(deep_clone_value(context.arena, arg))
}

fn is_uri_unescaped(b: u8, encode_component: bool) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
        || (!encode_component
            && matches!(
                b,
                b';' | b',' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b'#'
            ))
}

fn is_uri_reserved(b: u8) -> bool {
    matches!(
        b,
        b';' | b',' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b'#'
    )
}

fn encode_uri_impl(
    input: Wtf8Slice<'_>,
    encode_component: bool,
    char_index: usize,
    func_name: &str,
) -> Result<String> {
    let Some(valid_utf8) = input.as_str() else {
        let mut raw = Wtf8Buf::with_capacity(input.len());
        raw.push_wtf8(input);
        return Err(Error::D3140MalformedUrl(
            char_index,
            func_name.to_string(),
            raw,
        ));
    };

    let mut out = String::with_capacity(valid_utf8.len());
    let mut buf = [0u8; 4];
    for ch in valid_utf8.chars() {
        if ch.is_ascii() && is_uri_unescaped(ch as u8, encode_component) {
            out.push(ch);
        } else {
            for &b in ch.encode_utf8(&mut buf).as_bytes() {
                let hi = char::from_digit(u32::from(b >> 4), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase();
                let lo = char::from_digit(u32::from(b & 0x0F), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase();
                out.push('%');
                out.push(hi);
                out.push(lo);
            }
        }
    }
    Ok(out)
}

fn next_hex_byte(code_points: &mut crate::wtf8::CodePoints<'_>) -> Option<(u8, char, char)> {
    let c1 = code_points.next()?.to_char()?;
    let c2 = code_points.next()?.to_char()?;
    let hi = u8::try_from(c1.to_digit(16)?).ok()?;
    let lo = u8::try_from(c2.to_digit(16)?).ok()?;
    Some(((hi << 4) + lo, c1, c2))
}

fn decode_uri_impl<'a>(
    arena: &'a Bump,
    input: Wtf8Slice<'_>,
    decode_component: bool,
    char_index: usize,
    func_name: &str,
) -> Result<Wtf8String<'a>> {
    let malformed = || {
        let mut raw = Wtf8Buf::with_capacity(input.len());
        raw.push_wtf8(input);
        Error::D3140MalformedUrl(char_index, func_name.to_string(), raw)
    };
    let mut out = Wtf8String::with_capacity_in(input.len(), arena);
    let mut code_points = input.code_points();

    while let Some(cp) = code_points.next() {
        if cp != CodePoint::from_char('%') {
            out.push_code_point(cp);
            continue;
        }

        let (first, c1, c2) = next_hex_byte(&mut code_points).ok_or_else(malformed)?;
        if first < 0x80 {
            if !decode_component && is_uri_reserved(first) {
                out.push_char('%');
                out.push_char(c1);
                out.push_char(c2);
            } else {
                out.push_char(char::from(first));
            }
            continue;
        }

        let seq_len = match first {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return Err(malformed()),
        };

        let mut utf8_buf = [0u8; 4];
        utf8_buf[0] = first;
        for slot in utf8_buf.get_mut(1..seq_len).ok_or_else(malformed)? {
            if code_points.next() != Some(CodePoint::from_char('%')) {
                return Err(malformed());
            }
            let (cont, _, _) = next_hex_byte(&mut code_points).ok_or_else(malformed)?;
            *slot = cont;
        }

        let slice = utf8_buf.get(..seq_len).ok_or_else(malformed)?;
        let decoded = std::str::from_utf8(slice).map_err(|_| malformed())?;
        out.push_str(decoded);
    }

    Ok(out)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_encode_url<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    let encoded = encode_uri_impl(text, false, context.char_index, "encodeUrl")?;
    Ok(Value::string(context.arena, &encoded))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_encode_url_component<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    let encoded = encode_uri_impl(text, true, context.char_index, "encodeUrlComponent")?;
    Ok(Value::string(context.arena, &encoded))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_decode_url<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    let decoded = decode_uri_impl(context.arena, text, false, context.char_index, "decodeUrl")?;
    Ok(context.arena.alloc(Value::String(decoded)))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_decode_url_component<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let Some(text) = arguments::unary(&context, args)? else {
        return Ok(Value::undefined());
    };
    let decoded = decode_uri_impl(
        context.arena,
        text,
        true,
        context.char_index,
        "decodeUrlComponent",
    )?;
    Ok(context.arena.alloc(Value::String(decoded)))
}

#[cfg(test)]
mod eval_tests {
    use bumpalo::Bump;

    use crate::JsonAta;

    #[test]
    fn eval_with_explicit_undefined_focus_uses_context_input() {
        let arena = Bump::new();
        let expr = JsonAta::new(r#"$eval("a", missing)"#, &arena).unwrap();
        let out = expr.evaluate(Some(r#"{"a": 10}"#), None).unwrap();
        assert_eq!(out.serialize(false), "10");
    }

    #[test]
    fn eval_with_non_array_focus_preserves_scalar_context() {
        let arena = Bump::new();
        let expr = JsonAta::new(r#"$eval("$length()", "hello")"#, &arena).unwrap();
        let out = expr.evaluate(Some("{}"), None).unwrap();
        assert_eq!(out.serialize(false), "5");

        let expr = JsonAta::new(r#"$eval("$string()", {"a": 1})"#, &arena).unwrap();
        let out = expr.evaluate(Some("{}"), None).unwrap();
        assert_eq!(out.serialize(false), r#""{\"a\":1}""#);
    }

    #[test]
    fn eval_with_json_array_focus_wraps_as_single_document() {
        let arena = Bump::new();
        let expr = JsonAta::new(r#"$eval("a[0]", [{"a": 1}, {"a": 2}])"#, &arena).unwrap();
        let out = expr.evaluate(Some("{}"), None).unwrap();
        assert_eq!(out.serialize(false), "1");

        let expr = JsonAta::new(r#"groups.$eval("a[0]")"#, &arena).unwrap();
        let out = expr
            .evaluate(
                Some(r#"{"groups": [[{"a": 1}, {"a": 2}], [{"a": 3}, {"a": 4}]]}"#),
                None,
            )
            .unwrap();
        assert_eq!(out.serialize(false), "[1,3]");
    }

    #[test]
    fn eval_with_sequence_focus_iterates_sequence_items() {
        let arena = Bump::new();
        let expr = JsonAta::new(r#"$eval("a[0]", items[a > 0])"#, &arena).unwrap();
        let out = expr
            .evaluate(Some(r#"{"items": [{"a": 1}, {"a": 2}]}"#), None)
            .unwrap();
        assert_eq!(out.serialize(false), "[1,2]");
    }

    #[test]
    fn eval_with_already_wrapped_input_does_not_double_wrap() {
        let arena = Bump::new();
        let input = r#"[{"a": 1}, {"a": 2}]"#;

        let expr = JsonAta::new(r#"$eval("$")"#, &arena).unwrap();
        let out = expr.evaluate(Some(input), None).unwrap();
        assert_eq!(out.serialize(false), r#"[{"a":1},{"a":2}]"#);

        let expr = JsonAta::new(r#"$eval("a[0]")"#, &arena).unwrap();
        let out = expr.evaluate(Some(input), None).unwrap();
        assert_eq!(out.serialize(false), "1");

        let expr = JsonAta::new(r#"$eval("$", $$)"#, &arena).unwrap();
        let out = expr.evaluate(Some(input), None).unwrap();
        assert_eq!(out.serialize(false), r#"[{"a":1},{"a":2}]"#);
    }

    #[test]
    fn eval_validates_arguments_and_formats_errors() {
        let arena = Bump::new();

        let expr = JsonAta::new(r#"$eval(123)"#, &arena).unwrap();
        let err = expr.evaluate(Some("{}"), None).unwrap_err();
        assert_eq!(err.code(), "T0410");

        let expr = JsonAta::new(r#"$eval("1", {}, 3)"#, &arena).unwrap();
        let err = expr.evaluate(Some("{}"), None).unwrap_err();
        assert_eq!(err.code(), "T0410");

        let expr = JsonAta::new(r#"$eval("[1,#2]")"#, &arena).unwrap();
        let err = expr.evaluate(Some("{}"), None).unwrap_err();
        assert_eq!(err.code(), "D3120");
        assert!(err
            .to_string()
            .contains("Syntax error in expression passed to function eval"));

        let expr = JsonAta::new(r#"$eval("$assert(false, 'boom')")"#, &arena).unwrap();
        let err = expr.evaluate(Some("{}"), None).unwrap_err();
        assert_eq!(err.code(), "D3121");
        assert!(err
            .to_string()
            .contains("Dynamic error evaluating the expression passed to function eval"));
    }
}

#[cfg(test)]
mod datetime_tests {
    use bumpalo::Bump;

    use crate::JsonAta;

    #[test]
    fn from_millis_and_to_millis_ignore_undefined_optional_args() {
        let arena = Bump::new();
        let expr = JsonAta::new("$fromMillis(0, '[Y0001]', nonexistent)", &arena);
        assert!(expr.is_ok());
        if let Ok(expr) = expr {
            let result = expr.evaluate(Some("{}"), None);
            assert!(result.is_ok());
            if let Ok(val) = result {
                assert_eq!(val.as_str(), "1970");
            }
        }

        let expr = JsonAta::new("$toMillis('1970-01-01', nonexistent)", &arena);
        assert!(expr.is_ok());
        if let Ok(expr) = expr {
            let result = expr.evaluate(Some("{}"), None);
            assert!(result.is_ok());
            if let Ok(val) = result {
                assert_eq!(val.as_f64(), 0.0);
            }
        }
    }
}

#[cfg(test)]
mod simple_builtin_tests {
    use bumpalo::Bump;

    use crate::JsonAta;

    #[test]
    fn spread_array_preserves_singleton_and_average_shuffle_require_arg() {
        let arena = Bump::new();
        for (expr_src, expected) in [
            (r#"$spread([{}, {"a": 1}])"#, r#"[{"a":1}]"#),
            (r#"$spread([{"a": 1}])"#, r#"[{"a":1}]"#),
            (r#"$spread([{}])"#, r#"[]"#),
            (r#"$spread({"a": 1})"#, r#"{"a":1}"#),
            (r#"$spread([1])"#, r#"[1]"#),
        ] {
            let expr = JsonAta::new(expr_src, &arena).unwrap();
            let out = expr.evaluate(Some("{}"), None).unwrap();
            assert_eq!(out.serialize(false), expected, "for {expr_src}");
        }

        for expr_src in ["$spread([])", "$spread({})", "$spread([missing])"] {
            let expr = JsonAta::new(expr_src, &arena).unwrap();
            assert!(
                expr.evaluate(Some("{}"), None).unwrap().is_undefined(),
                "expected undefined for {expr_src}"
            );
        }

        for expr_src in ["$average()", "$shuffle()"] {
            let expr = JsonAta::new(expr_src, &arena).unwrap();
            let err = expr.evaluate(Some("{}"), None).unwrap_err();
            assert_eq!(err.code(), "T0410", "expected T0410 for {expr_src}");
        }
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use crate::{Error, JsonAta, Value};

    fn eval_ok<'a>(arena: &'a Bump, expr: &str, input: Option<&str>) -> &'a Value<'a> {
        let parsed = JsonAta::new(expr, arena).expect("expression should parse");
        parsed
            .evaluate(input, None)
            .expect("expression should evaluate")
    }

    fn eval_err(expr: &str, input: Option<&str>) -> Error {
        let arena = Bump::new();
        let parsed = JsonAta::new(expr, &arena).expect("expression should parse");
        parsed
            .evaluate(input, None)
            .expect_err("expression should fail")
    }

    #[test]
    fn append_preserves_array_and_range_flags_and_validates_args() {
        let arena = Bump::new();

        assert_eq!(
            eval_ok(&arena, "$append([], 1)", None).serialize(false),
            "[1]"
        );
        assert_eq!(
            eval_ok(&arena, "$append([], [])", None).serialize(false),
            "[]"
        );

        let single_range = JsonAta::new("$append($r, [])", &arena).expect("parse");
        single_range.assign_var("r", Value::range(&arena, 1, 1));
        assert_eq!(
            single_range
                .evaluate(None, None)
                .expect("eval")
                .serialize(false),
            "[1]"
        );

        let multi_range = JsonAta::new("$append($r, 9)", &arena).expect("parse");
        multi_range.assign_var("r", Value::range(&arena, 1, 3));
        assert_eq!(
            multi_range
                .evaluate(None, None)
                .expect("eval")
                .serialize(false),
            "[1,2,3,9]"
        );

        assert!(matches!(
            eval_err("$append()", Some("{}")),
            Error::T0410ArgumentNotValid(_, 1, _, _)
        ));
        assert!(matches!(
            eval_err("$append(1)", Some("{}")),
            Error::T0410ArgumentNotValid(_, 2, _, _)
        ));
        assert!(matches!(
            eval_err("$append(1, 2, 3)", Some("{}")),
            Error::T0410ArgumentNotValid(_, 2, _, _)
        ));
    }

    #[test]
    fn boolean_handles_range_variants_and_implicit_context() {
        let arena = Bump::new();

        for (start, end, expected) in [(0, 0, false), (1, 1, true), (0, 1, true), (1, 3, true)] {
            let expr = JsonAta::new("$boolean($r)", &arena).expect("parse");
            expr.assign_var("r", Value::range(&arena, start, end));
            assert_eq!(
                expr.evaluate(None, None).expect("eval").as_bool(),
                expected,
                "for range {start}..{end}"
            );
        }

        assert!(eval_ok(&arena, "$boolean()", Some(r#"{"k":1}"#)).as_bool());
        assert!(!eval_ok(&arena, "$boolean()", Some("{}")).as_bool());
        assert!(eval_ok(&arena, "$boolean()", Some("[1]")).as_bool());
        assert!(!eval_ok(&arena, "$boolean()", Some("[]")).as_bool());
        assert!(!eval_ok(&arena, "$not()", Some(r#"{"k":1}"#)).as_bool());
        assert!(eval_ok(&arena, "$not()", Some("{}")).as_bool());
    }

    #[test]
    fn lookup_validates_args_and_handles_undefined_key() {
        let arena = Bump::new();

        assert!(eval_ok(&arena, r#"$lookup({"a": 1}, missing)"#, Some("{}")).is_undefined());
        assert!(eval_ok(&arena, r#"$lookup(missing, "a")"#, Some("{}")).is_undefined());

        assert!(matches!(
            eval_err("$lookup()", Some("{}")),
            Error::T0410ArgumentNotValid(_, 1, _, _)
        ));
        assert!(matches!(
            eval_err(r#"$lookup({"a": 1})"#, Some("{}")),
            Error::T0410ArgumentNotValid(_, 2, _, _)
        ));
        assert!(matches!(
            eval_err(r#"$lookup({"a": 1}, "a", "extra")"#, Some("{}")),
            Error::T0410ArgumentNotValid(_, 3, _, _)
        ));
        assert!(matches!(
            eval_err("$lookup(missing, 123)", Some("{}")),
            Error::T0410ArgumentNotValid(_, 2, _, _)
        ));
    }

    #[test]
    fn count_handles_range_and_required_arg_checks() {
        let arena = Bump::new();

        let count_range = JsonAta::new("$count($r)", &arena).expect("parse");
        count_range.assign_var("r", Value::range(&arena, 1, 5));
        assert_eq!(
            count_range.evaluate(None, None).expect("eval").as_f64(),
            5.0
        );

        for expr in [
            "$count()",
            "$max()",
            "$min()",
            "$merge()",
            "$reverse()",
            "$sort()",
            "$single()",
            "$reduce()",
        ] {
            assert!(
                matches!(
                    eval_err(expr, Some("{}")),
                    Error::T0410ArgumentNotValid(_, 1, _, _)
                ),
                "expected T0410 arg 1 for {expr}"
            );
        }

        assert_eq!(
            eval_ok(&arena, "$reverse(42)", Some("{}")).serialize(false),
            "[42]"
        );
        assert_eq!(
            eval_err(r#"$merge([{"a": 1}, 2])"#, Some("{}")).code(),
            "T0412"
        );
    }
}

#[cfg(test)]
mod pattern_tests {
    use bumpalo::Bump;

    use crate::{Error, JsonAta};

    #[test]
    fn literal_replace_rejects_non_string_replacement_when_applied() {
        let arena = Bump::new();
        for expr in [
            "$replace('abc', 'b', /x/, 1)",
            "$replace('abc', 'b', function($m) { 'x' })",
        ] {
            let result = JsonAta::new(expr, &arena).unwrap().evaluate(None, None);
            assert!(
                matches!(result, Err(Error::D3012InvalidReplacementType(_))),
                "{expr} expected D3012, got {result:?}"
            );
        }

        for expr in [
            "$replace('abc', 'z', /x/, 1)",
            "$replace('abc', 'b', /x/, 0)",
        ] {
            let value = JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(None, None)
                .unwrap();
            assert_eq!(value.as_str(), "abc", "{expr}");
        }
    }

    #[test]
    fn custom_matcher_replace_handles_string_and_rejects_invalid_replacement() {
        let arena = Bump::new();
        let replaced = JsonAta::new(
            "($m := function($s){{'match':'b','start':1,'end':2,'groups':[]}}; $replace('abc', $m, 'X'))",
            &arena,
        )
        .unwrap()
        .evaluate(None, None)
        .unwrap();
        assert_eq!(replaced.as_str(), "aXc");

        let invalid = JsonAta::new(
            "($m := function($s){{'match':'b','start':1,'end':2,'groups':[]}}; $replace('abc', $m, /x/))",
            &arena,
        )
        .unwrap()
        .evaluate(None, None);
        assert!(
            matches!(invalid, Err(Error::D3012InvalidReplacementType(_))),
            "expected D3012, got {invalid:?}"
        );
    }

    #[test]
    fn custom_matcher_split_includes_tail_and_skips_matcher_at_zero_limit() {
        let arena = Bump::new();
        let full = JsonAta::new(
            "($m := function($s){{'match':',','start':1,'end':2,'groups':[],'next':function(){{'match':',','start':3,'end':4,'groups':[]}}}}; $split('a,b,c', $m))",
            &arena,
        )
        .unwrap()
        .evaluate(None, None)
        .unwrap();
        assert_eq!(full.serialize(false), r#"["a","b","c"]"#);

        let zero = JsonAta::new("($m := function($s){42}; $split('a,b,c', $m, 0))", &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        assert_eq!(zero.serialize(false), "[]");
    }

    #[test]
    fn custom_matcher_accepts_any_recognized_match_field() {
        let arena = Bump::new();
        for matcher in [
            "function($s){{'start': 0}}",
            "function($s){{'end': 1}}",
            "function($s){{'groups': []}}",
            "function($s){{'next': function(){undefined}}}",
        ] {
            let expr = format!("$contains('abc', {matcher})");
            let value = JsonAta::new(&expr, &arena)
                .unwrap()
                .evaluate(None, None)
                .unwrap();
            assert_eq!(value.serialize(false), "true", "{expr}");
        }
    }
}

#[cfg(test)]
mod url_sift_clone_tests {
    use bumpalo::Bump;

    use crate::{Error, JsonAta};

    #[test]
    fn clone_deep_copies_nested_objects_and_arrays() {
        let arena = Bump::new();
        let obj_expr = r#"($orig := {"nested": {"a": 1}}; {"orig": $orig, "copy": $clone($orig)})"#;
        let obj_pair = JsonAta::new(obj_expr, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        let orig_obj = obj_pair.get_entry("orig");
        let copy_obj = obj_pair.get_entry("copy");
        assert!(!std::ptr::eq(orig_obj, copy_obj));
        assert!(!std::ptr::eq(
            orig_obj.get_entry("nested"),
            copy_obj.get_entry("nested")
        ));
        assert_eq!(copy_obj.serialize(false), r#"{"nested":{"a":1}}"#);

        let arr_expr = r#"($orig := [[{"a": 1}]]; {"orig": $orig, "copy": $clone($orig)})"#;
        let arr_pair = JsonAta::new(arr_expr, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        let orig_arr = arr_pair.get_entry("orig");
        let copy_arr = arr_pair.get_entry("copy");
        assert!(!std::ptr::eq(orig_arr, copy_arr));
        assert!(!std::ptr::eq(
            orig_arr.get_member(0),
            copy_arr.get_member(0)
        ));
        assert_eq!(copy_arr.serialize(false), r#"[[{"a":1}]]"#);
    }

    #[test]
    fn decode_url_handles_utf8_boundaries_and_reserved_case() {
        let arena = Bump::new();
        let eval_str = |expr: &str| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(None, None)
                .unwrap()
                .as_str()
                .into_owned()
        };

        assert_eq!(eval_str(r#"$decodeUrl("%C3%A9")"#), "é");
        assert_eq!(eval_str(r#"$decodeUrl("%E2%82%AC")"#), "€");
        assert_eq!(eval_str(r#"$decodeUrl("%F0%9F%98%80")"#), "😀");
        assert_eq!(eval_str(r#"$decodeUrl("%2f")"#), "%2f");
        assert_eq!(eval_str(r#"$decodeUrlComponent("%2f")"#), "/");

        let err = JsonAta::new(r#"$decodeUrl("%80")"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap_err();
        assert!(matches!(err, Error::D3140MalformedUrl(..)));
    }

    #[test]
    fn regex_next_reports_function_type_and_zero_arity() {
        let arena = Bump::new();
        let typ = JsonAta::new(r#"$type((/a/("abac")).next)"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        assert_eq!(typ.as_str(), "function");

        let mapped = JsonAta::new(r#"$map(["x"], (/a/("abac")).next).match"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap();
        assert_eq!(mapped.as_str(), "a");

        let err = JsonAta::new(r#"$reduce([1, 2], (/a/("abac")).next)"#, &arena)
            .unwrap()
            .evaluate(None, None)
            .unwrap_err();
        assert!(matches!(err, Error::D3050SecondArguement(_)));
    }

    #[test]
    fn round_handles_context_missing_precision_overflow_and_neg_zero() {
        let arena = Bump::new();
        let eval = |expr: &str, data: Option<&str>| {
            JsonAta::new(expr, &arena).unwrap().evaluate(data, None)
        };

        assert_eq!(eval("$round()", Some("3.7")).unwrap().as_f64(), 4.0);
        assert!(eval("$round()", None).unwrap().is_undefined());
        assert!(matches!(
            eval("$round()", Some("{}")),
            Err(Error::T0411IncompatibleContext(_, 1, _))
        ));
        assert_eq!(
            eval("x.$round()", Some(r#"{"x": 3.74}"#)).unwrap().as_f64(),
            4.0
        );
        assert_eq!(
            eval("x.$round(1)", Some(r#"{"x": 3.74}"#))
                .unwrap()
                .as_f64(),
            1.0
        );
        assert_eq!(
            eval("$round(1.2345, missing)", Some("{}"))
                .unwrap()
                .as_f64(),
            1.0
        );
        assert!(matches!(
            eval(r#"$round(missing, "bad")"#, Some("{}")),
            Err(Error::T0410ArgumentNotValid(_, 2, _, _))
        ));
        assert!(matches!(
            eval("$round(1.23, 1, 2)", Some("{}")),
            Err(Error::T0410ArgumentNotValid(_, 3, _, _))
        ));

        // Non-negative zero normalization (no -0.0)
        let neg_zero = eval("$round(-0.1, 0)", None).unwrap().as_f64();
        assert_eq!(neg_zero, 0.0);
        assert!(!neg_zero.is_sign_negative());
        let neg_zero_no_prec = eval("$round(-0.1)", None).unwrap().as_f64();
        assert_eq!(neg_zero_no_prec, 0.0);
        assert!(!neg_zero_no_prec.is_sign_negative());
        let neg_zero_scaled = eval("$round(-0.001, 2)", None).unwrap().as_f64();
        assert_eq!(neg_zero_scaled, 0.0);
        assert!(!neg_zero_scaled.is_sign_negative());

        // Large / extreme precision (including isize::MIN magnitude) without overflow or panic
        assert!(eval("$round(1.23, 500)", None).unwrap().is_nan());
        assert_eq!(eval("$round(1.23, -500)", None).unwrap().as_f64(), 0.0);
        assert_eq!(eval("$round(0, 500)", None).unwrap().as_f64(), 0.0);
        assert!(eval("$round(1e300, 10)", None).unwrap().is_nan());
        assert_eq!(eval("$round(1e-300, 500)", None).unwrap().as_f64(), 1e-300);
        assert_eq!(
            eval("$round(1.23, -9223372036854775808)", None)
                .unwrap()
                .as_f64(),
            0.0
        );
        assert!(eval("$round(1.23, 9223372036854775807)", None)
            .unwrap()
            .is_nan());
        assert!(eval("$round(1.2345, 2.9)", None).unwrap().is_nan());
    }

    #[test]
    fn builtins_enforce_arity_context_and_undefined_signatures() {
        let arena = Bump::new();
        let eval = |expr: &str, data: Option<&str>| {
            JsonAta::new(expr, &arena).unwrap().evaluate(data, None)
        };

        // 0-arg implicit context raises T0411 on incompatible object context
        for expr in [
            "$abs()",
            "$ceil()",
            "$floor()",
            "$sqrt()",
            "$formatBase()",
            "$fromMillis()",
            "$toMillis()",
            "$encodeUrl()",
            "$encodeUrlComponent()",
            "$decodeUrl()",
            "$decodeUrlComponent()",
            "$formatInteger(missing)",
            "$formatNumber(missing)",
            "$parseInteger(missing)",
            "$power(missing)",
        ] {
            assert!(
                matches!(
                    eval(expr, Some("{}")),
                    Err(Error::T0411IncompatibleContext(_, 1, _))
                ),
                "{expr} expected T0411, got {:?}",
                eval(expr, Some("{}"))
            );
        }

        // 0-arg / 1-arg implicit context succeeds on compatible context values
        assert_eq!(eval("$abs()", Some("-3")).unwrap().as_f64(), 3.0);
        assert_eq!(eval("$ceil()", Some("1.2")).unwrap().as_f64(), 2.0);
        assert_eq!(eval("$floor()", Some("1.8")).unwrap().as_f64(), 1.0);
        assert_eq!(eval("$sqrt()", Some("9")).unwrap().as_f64(), 3.0);
        assert_eq!(eval("$formatBase()", Some("42")).unwrap().as_str(), "42");
        assert_eq!(
            eval("$fromMillis('[Y0001]')", Some("0")).unwrap().as_str(),
            "1970"
        );
        assert_eq!(
            eval("$toMillis()", Some(r#""1970-01-01T00:00:00Z""#))
                .unwrap()
                .as_f64(),
            0.0
        );
        assert_eq!(
            eval("$encodeUrl()", Some(r#""a b""#)).unwrap().as_str(),
            "a%20b"
        );
        assert_eq!(
            eval("$encodeUrlComponent()", Some(r#""a/b""#))
                .unwrap()
                .as_str(),
            "a%2Fb"
        );
        assert_eq!(
            eval("$decodeUrl()", Some(r#""a%20b""#)).unwrap().as_str(),
            "a b"
        );
        assert_eq!(
            eval("$decodeUrlComponent()", Some(r#""a%2Fb""#))
                .unwrap()
                .as_str(),
            "a/b"
        );
        assert_eq!(
            eval("$formatInteger('000')", Some("42")).unwrap().as_str(),
            "042"
        );
        assert_eq!(
            eval("$formatNumber('#,##0')", Some("1234"))
                .unwrap()
                .as_str(),
            "1,234"
        );
        assert_eq!(
            eval("$parseInteger('0')", Some(r#""42""#))
                .unwrap()
                .as_f64(),
            42.0
        );
        assert_eq!(eval("$power(2)", Some("3")).unwrap().as_f64(), 9.0);
        assert_eq!(
            eval("$lookup('a')", Some(r#"{"a": 7}"#)).unwrap().as_f64(),
            7.0
        );
        assert!(eval("$lookup(missing)", Some(r#"{"a": 7}"#))
            .unwrap()
            .is_undefined());

        // $clone() raises T0411 on incompatible context, T0410 on incompatible explicit arg
        assert!(matches!(
            eval("$clone()", Some("42")),
            Err(Error::T0411IncompatibleContext(_, 1, _))
        ));
        assert!(matches!(
            eval("$clone(42)", Some("{}")),
            Err(Error::T0410ArgumentNotValid(_, 1, _, _))
        ));

        // $sift optional predicate & context behavior
        assert!(eval("$sift()", Some("{}")).unwrap().is_undefined());
        assert!(eval("$sift(missing)", Some("{}")).unwrap().is_undefined());
        assert!(matches!(
            eval("$sift()", Some("42")),
            Err(Error::T0411IncompatibleContext(_, 1, _))
        ));
        assert!(matches!(
            eval("$sift()", Some(r#"{"a": 1}"#)),
            Err(Error::T0410ArgumentNotValid(_, 2, _, _))
        ));
        assert!(matches!(
            eval("$sift(missing, missing)", Some("{}")),
            Err(Error::T0410ArgumentNotValid(_, 2, _, _))
        ));

        // $assert, $error, $eval, $distinct, $keys, $map, $filter arity & undefined handling
        for (expr, expected_idx) in [
            ("$assert()", 1),
            ("$assert(true, 123)", 2),
            ("$assert(true, 'ok', 'extra')", 3),
            ("$error(missing, missing)", 2),
            ("$eval()", 1),
            ("$distinct()", 1),
            ("$keys(missing, missing)", 2),
            ("$map()", 1),
            ("$map(missing)", 2),
            ("$map(missing, missing)", 2),
            ("$map([1], function($x){$x}, 1)", 3),
            ("$filter()", 1),
            ("$filter(missing)", 2),
            ("$filter(missing, missing)", 2),
            ("$filter([1], function($x){true}, 1)", 3),
            ("$abs(missing, missing)", 2),
            ("$ceil(missing, missing)", 2),
            ("$floor(missing, missing)", 2),
            ("$formatInteger()", 1),
            ("$formatInteger(42, missing)", 2),
            ("$formatNumber()", 1),
            ("$formatNumber(42, missing)", 2),
            ("$formatNumber(42, '0', 123)", 3),
            ("$parseInteger()", 1),
            ("$parseInteger('42', missing)", 2),
            ("$power()", 1),
        ] {
            assert!(
                matches!(
                    eval(expr, Some("{}")),
                    Err(Error::T0410ArgumentNotValid(_, actual, _, _)) if actual == expected_idx
                ),
                "{expr} expected T0410 at arg {expected_idx}, got {:?}",
                eval(expr, Some("{}"))
            );
        }

        // $assert(missing) triggers D3141 with default or custom message
        assert!(matches!(
            eval("$assert(missing)", Some("{}")),
            Err(Error::D3141Assert(_, ref msg)) if msg == "$assert() statement failed"
        ));
        assert!(matches!(
            eval("$assert(missing, 'custom')", Some("{}")),
            Err(Error::D3141Assert(_, ref msg)) if msg == "custom"
        ));
        assert!(eval("$assert(true, missing)", Some("{}"))
            .unwrap()
            .is_undefined());

        // $power with undefined exponent raises D3061 (even for base 1)
        assert!(matches!(
            eval("$power(2, missing)", Some("{}")),
            Err(Error::D3061PowUnrepresentable(..))
        ));
        assert!(matches!(
            eval("$power(1, missing)", Some("{}")),
            Err(Error::D3061PowUnrepresentable(..))
        ));

        // $formatNumber with undefined options still formats with defaults
        assert_eq!(
            eval("$formatNumber(1234, '#,##0', missing)", Some("{}"))
                .unwrap()
                .as_str(),
            "1,234"
        );
    }

    #[test]
    fn non_finite_numeric_and_substring_builtins() {
        let arena = Bump::new();
        let eval = |expr: &str| JsonAta::new(expr, &arena).unwrap().evaluate(None, None);

        assert_eq!(eval("$substring('hello', 0/0)").unwrap().as_str(), "");
        assert_eq!(eval("$substring('hello', 0/0, 2)").unwrap().as_str(), "");
        assert_eq!(eval("$substring('hello', 0, 0/0)").unwrap().as_str(), "");
        assert_eq!(eval("$substring('hello', 1, 0/0)").unwrap().as_str(), "");

        assert_eq!(eval("$round(1.5, 0/0)").unwrap().as_f64(), 2.0);
        assert!(eval("$round(1.5, 1e308*10)").unwrap().is_nan());
        assert!(eval("$round(1.5, -1e308*10)").unwrap().is_nan());
        assert_eq!(eval("$round(1e308*10, 0)").unwrap().as_f64(), f64::INFINITY);
        assert_eq!(
            eval("$round(1e308*10, 0/0)").unwrap().as_f64(),
            f64::INFINITY
        );

        for expr in [
            "$power(1, 1e308*10)",
            "$power(1, -1e308*10)",
            "$power(-1, 1e308*10)",
            "$power(-1, -1e308*10)",
            "$power(1, 0/0)",
            "$power(0, 0/0)",
        ] {
            assert!(
                matches!(eval(expr), Err(Error::D3061PowUnrepresentable(..))),
                "{expr} should fail with D3061"
            );
        }
        assert_eq!(eval("$power(0/0, 0)").unwrap().as_f64(), 1.0);
        assert_eq!(eval("$power(0.5, 1e308*10)").unwrap().as_f64(), 0.0);
        assert_eq!(eval("$power(2, -1e308*10)").unwrap().as_f64(), 0.0);

        assert!(eval("$max([1, 0/0, 2])").unwrap().is_nan());
        assert!(eval("$min([1, 0/0, 2])").unwrap().is_nan());
        assert!(eval("$max([0/0])").unwrap().is_nan());
        assert!(eval("$min([0/0])").unwrap().is_nan());
        assert!(eval("$max([0/0, 2])").unwrap().is_nan());
        assert!(eval("$min([0/0, 2])").unwrap().is_nan());
        assert_eq!(eval("$max([-1e308 * 10, 1])").unwrap().as_f64(), 1.0);
        assert_eq!(eval("$min([1e308 * 10, 1])").unwrap().as_f64(), 1.0);
        assert_eq!(
            eval("$max([-1e308 * 10])").unwrap().as_f64(),
            f64::NEG_INFINITY
        );
        assert_eq!(eval("$min([1e308 * 10])").unwrap().as_f64(), f64::INFINITY);
    }

    #[test]
    fn trim_uses_jsonata_whitespace_only() {
        let arena = Bump::new();
        let eval = |expr: &str, data: Option<&str>| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(data, None)
                .unwrap()
        };

        for (input, expected) in [
            (r#"" \t\n\rhello \t\n\r world \t\n\r""#, "hello world"),
            (r#"" \t\n\r ""#, ""),
            (r#""\ta\tb\t""#, "a b"),
            (r#""\na\nb\n""#, "a b"),
            (r#""\ra\rb\r""#, "a b"),
            (
                r#""\u00A0hello\u00A0\u00A0world\u00A0""#,
                "\u{00A0}hello\u{00A0}\u{00A0}world\u{00A0}",
            ),
            (
                r#""\fhello\f\fworld\f""#,
                "\u{000C}hello\u{000C}\u{000C}world\u{000C}",
            ),
            (
                r#""\u000Bhello\u000B\u000Bworld\u000B""#,
                "\u{000B}hello\u{000B}\u{000B}world\u{000B}",
            ),
            (
                r#""\u2003hello\u2003\u2003world\u2003""#,
                "\u{2003}hello\u{2003}\u{2003}world\u{2003}",
            ),
            (
                r#""\u2028hello\u2028\u2028world\u2028""#,
                "\u{2028}hello\u{2028}\u{2028}world\u{2028}",
            ),
            (
                r#"" \t\u00A0 \n hello \r\u000B\f  world \u2003 \t ""#,
                "\u{00A0} hello \u{000B}\u{000C} world \u{2003}",
            ),
        ] {
            assert_eq!(eval("$trim()", Some(input)).as_str(), expected);
        }

        for (expr, expected) in [
            (
                r#"$trim(' \t\uD800 \n\r\t \uDC00 \r\n')"#,
                r#""\ud800 \udc00""#,
            ),
            (r#"$trim('\t\uD800\t\uD800\t')"#, r#""\ud800 \ud800""#),
            (r#"$trim('\n\uD800\n\uD800\n')"#, r#""\ud800 \ud800""#),
            (r#"$trim('\r\uD800\r\uD800\r')"#, r#""\ud800 \ud800""#),
            (
                r#"$trim('\u00A0\uD800\u00A0\u00A0\uDC00\u00A0')"#,
                "\"\u{00A0}\\ud800\u{00A0}\u{00A0}\\udc00\u{00A0}\"",
            ),
            (
                r#"$trim('\f\uD800\f\f\uDC00\f')"#,
                r#""\f\ud800\f\f\udc00\f""#,
            ),
            (
                r#"$trim('\u000B\uD800\u000B\u000B\uDC00\u000B')"#,
                r#""\u000b\ud800\u000b\u000b\udc00\u000b""#,
            ),
            (
                r#"$trim('\u2003\uD800\u2003\u2003\uDC00\u2003')"#,
                "\"\u{2003}\\ud800\u{2003}\u{2003}\\udc00\u{2003}\"",
            ),
            (
                r#"$trim('\u2028\uD800\u2028\u2028\uDC00\u2028')"#,
                "\"\u{2028}\\ud800\u{2028}\u{2028}\\udc00\u{2028}\"",
            ),
            (
                r#"$trim(' \t\u00A0\uD800\u00A0 \n\r \u000B\f\uDC00\u2003 \t')"#,
                "\"\u{00A0}\\ud800\u{00A0} \\u000b\\f\\udc00\u{2003}\"",
            ),
        ] {
            assert_eq!(eval(expr, None).serialize(false), expected, "{expr}");
        }
    }

    #[test]
    fn distinct_preserves_order_for_arrays_ranges_objects_and_large_sets() {
        for (expr, input, expected) in [
            (
                "$distinct($)",
                r#"[3, 1, 2, 1, "a", true, "a", null, false, true, null, 3]"#,
                r#"[3,1,2,"a",true,null,false]"#,
            ),
            ("$distinct([-0, 0, 1])", "{}", "[0,1]"),
            ("$distinct([1..5])", "{}", "[1,2,3,4,5]"),
            ("$distinct([1..1])", "{}", "[1]"),
            (
                "$distinct($)",
                r#"[{"a":1,"b":[2,3]},{"b":[2,3],"a":1},{"a":1,"b":[3,2]}]"#,
                r#"[{"a":1,"b":[2,3]},{"a":1,"b":[3,2]}]"#,
            ),
        ] {
            let arena = Bump::new();
            let parsed = JsonAta::new(expr, &arena).unwrap();
            let out = parsed.evaluate(Some(input), None).unwrap();
            assert_eq!(out.serialize(false), expected, "for {expr}");
        }

        // Direct Value::Range input (not expanded by array constructor)
        {
            let arena = Bump::new();
            let parsed = JsonAta::new("$distinct($r)", &arena).unwrap();
            parsed.assign_var("r", crate::Value::range(&arena, 1, 5));
            let out = parsed.evaluate(None, None).unwrap();
            assert_eq!(out.serialize(false), "[1,2,3,4,5]");
        }

        // > 4096 unique items with interleaved duplicates must preserve exact order
        let unique_count = 5000usize;
        let mut items = Vec::with_capacity(unique_count * 2);
        for i in 0..unique_count {
            items.push(format!("\"k{i}\""));
        }
        for i in (0..unique_count).step_by(2) {
            items.push(format!("\"k{i}\""));
        }
        let input = format!("[{}]", items.join(","));
        let arena = Bump::new();
        let parsed = JsonAta::new("$distinct($)", &arena).unwrap();
        let out = parsed.evaluate(Some(&input), None).unwrap();
        assert_eq!(out.len(), unique_count);
        assert_eq!(out.get_member(0).as_str(), "k0");
        assert_eq!(out.get_member(4095).as_str(), "k4095");
        assert_eq!(out.get_member(4096).as_str(), "k4096");
        assert_eq!(out.get_member(4999).as_str(), "k4999");
    }
}
