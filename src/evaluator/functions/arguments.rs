use super::matcher::Matcher;
use super::{ArrayFlags, Error, FunctionContext, Result, Value};
use crate::Wtf8Slice;

// Keep the one-based position on failure. Trying the context form of a call
// shouldn't allocate an error for the explicit form.
type Parsed<T> = std::result::Result<T, usize>;

pub(super) struct Arguments<'s, 'a> {
    rest: &'s [&'a Value<'a>],
    index: usize,
}

pub(super) enum Pattern<'a> {
    Undefined,
    Text(Wtf8Slice<'a>),
    Matcher(Matcher<'a>),
}

impl<'a> Arguments<'_, 'a> {
    fn next(&mut self) -> Parsed<&'a Value<'a>> {
        self.index += 1;
        let Some((&value, rest)) = self.rest.split_first() else {
            return Err(self.index);
        };
        self.rest = rest;
        Ok(value)
    }

    pub(super) fn number(&mut self) -> Parsed<Option<f64>> {
        match self.next()? {
            Value::Number(n) => Ok(Some(*n)),
            Value::Undefined => Ok(None),
            _ => Err(self.index),
        }
    }

    pub(super) fn text(&mut self) -> Parsed<Option<Wtf8Slice<'a>>> {
        match self.next()? {
            Value::String(s) => Ok(Some(s.as_wtf8())),
            Value::Undefined => Ok(None),
            _ => Err(self.index),
        }
    }

    pub(super) fn optional_number(&mut self) -> Parsed<Option<f64>> {
        if self.rest.is_empty() {
            Ok(None)
        } else {
            self.number()
        }
    }

    pub(super) fn optional_text(&mut self) -> Parsed<Option<Wtf8Slice<'a>>> {
        if self.rest.is_empty() {
            Ok(None)
        } else {
            self.text()
        }
    }

    pub(super) fn optional_object(&mut self) -> Parsed<Option<&'a Value<'a>>> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        match self.next()? {
            value if value.is_object() => Ok(Some(value)),
            Value::Undefined => Ok(None),
            _ => Err(self.index),
        }
    }

    pub(super) fn pattern(&mut self) -> Parsed<Pattern<'a>> {
        match self.next()? {
            Value::String(text) => Ok(Pattern::Text(text.as_wtf8())),
            Value::Regex(regex) => Ok(Pattern::Matcher(Matcher::Regex(regex))),
            Value::Undefined => Ok(Pattern::Undefined),
            value if value.is_function() => Ok(Pattern::Matcher(Matcher::Custom(value))),
            _ => Err(self.index),
        }
    }

    pub(super) fn matcher(&mut self) -> Parsed<Matcher<'a>> {
        match self.next()? {
            Value::Regex(regex) => Ok(Matcher::Regex(regex)),
            value if value.is_function() => Ok(Matcher::Custom(value)),
            _ => Err(self.index),
        }
    }

    pub(super) fn replacement(&mut self) -> Parsed<&'a Value<'a>> {
        let value = self.next()?;
        if matches!(value, Value::String(_) | Value::Regex(_) | Value::Undefined)
            || value.is_function()
        {
            Ok(value)
        } else {
            Err(self.index)
        }
    }
}

fn parse<'a, T>(
    rest: &[&'a Value<'a>],
    index: usize,
    read: impl FnOnce(&mut Arguments<'_, 'a>) -> Parsed<T>,
) -> Parsed<T> {
    let mut args = Arguments { rest, index };
    let result = read(&mut args)?;
    if !args.rest.is_empty() {
        return Err(args.index + 1);
    }
    Ok(result)
}

fn invalid<'a>(context: &FunctionContext<'a, '_>, args: &[&'a Value<'a>], index: usize) -> Error {
    let value = args
        .get(index.saturating_sub(1))
        .copied()
        .filter(|v| !v.is_undefined())
        .map(|v| v.serialize(false));
    Error::T0410ArgumentNotValid(context.char_index, index, context.name.to_string(), value)
}

fn with_context<'a, T>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
    accepts: impl Fn(&Value<'a>) -> bool,
    read: impl Fn(&mut Arguments<'_, 'a>) -> Parsed<T>,
) -> Result<(&'a Value<'a>, T)> {
    // Prefer the explicit input if the entire call fits. For example,
    // $split("a", ",") has an input, but $split(",", 2) uses the context.
    let mut failed_at = 1;
    if let Some((&input, rest)) = args.split_first() {
        if accepts(input) || input.is_undefined() {
            match parse(rest, 1, &read) {
                Ok(tail) => return Ok((input, tail)),
                Err(index) => failed_at = index,
            }
        }
    }
    // Report the first argument that neither form could consume.
    let tail =
        parse(args, 0, read).map_err(|index| invalid(context, args, failed_at.max(index)))?;
    let input = if context.input.has_flags(ArrayFlags::WRAPPED) {
        context.input.get_member(0)
    } else {
        context.input
    };
    if !accepts(input) && !input.is_undefined() {
        return Err(Error::T0411IncompatibleContext(
            context.char_index,
            1,
            context.name.to_string(),
        ));
    }
    Ok((input, tail))
}

pub(super) fn string<'a, T>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
    read: impl Fn(&mut Arguments<'_, 'a>) -> Parsed<T>,
) -> Result<(&'a Value<'a>, T)> {
    with_context(context, args, Value::is_string, read)
}

pub(super) fn number<'a, T>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
    read: impl Fn(&mut Arguments<'_, 'a>) -> Parsed<T>,
) -> Result<(&'a Value<'a>, T)> {
    with_context(context, args, Value::is_number, read)
}

pub(super) fn each<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<(&'a Value<'a>, &'a Value<'a>)> {
    with_context(context, args, Value::is_object, |args| {
        let func = args.next()?;
        if func.is_function() {
            Ok(func)
        } else {
            Err(args.index)
        }
    })
}

pub(super) fn unary<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<Option<Wtf8Slice<'a>>> {
    let (input, ()) = string(context, args, |_| Ok(()))?;
    Ok(match input {
        Value::String(text) => Some(text.as_wtf8()),
        _ => None,
    })
}

pub(super) fn unary_number<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<Option<f64>> {
    let (input, ()) = number(context, args, |_| Ok(()))?;
    Ok(match input {
        Value::Number(n) => Some(*n),
        _ => None,
    })
}

pub(super) fn lookup<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<(&'a Value<'a>, Option<Wtf8Slice<'a>>)> {
    with_context(context, args, |_| true, |a| a.text())
}

pub(super) fn sift<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<(&'a Value<'a>, Option<&'a Value<'a>>)> {
    with_context(context, args, Value::is_object, |args| {
        if args.rest.is_empty() {
            return Ok(None);
        }
        let func = args.next()?;
        if func.is_function() {
            Ok(Some(func))
        } else {
            Err(args.index)
        }
    })
}

pub(super) fn clone<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (input, ()) = with_context(context, args, |v| v.is_object() || v.is_array(), |_| Ok(()))?;
    Ok(input)
}

pub(super) fn join<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<(&'a Value<'a>, Wtf8Slice<'a>)> {
    parse(args, 0, |args| {
        Ok((
            args.next()?,
            args.optional_text()?.unwrap_or(Wtf8Slice::from_str("")),
        ))
    })
    .map_err(|index| invalid(context, args, index))
}

pub(super) fn stringify<'a>(
    context: &FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<(&'a Value<'a>, bool)> {
    with_context(
        context,
        args,
        |_| true,
        |args| {
            if args.rest.is_empty() {
                return Ok(false);
            }
            match args.next()? {
                Value::Bool(pretty) => Ok(*pretty),
                Value::Undefined => Ok(false),
                _ => Err(args.index),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use crate::{Error, JsonAta};

    #[test]
    fn excess_and_invalid_arguments_report_one_based_position() {
        let arena = Bump::new();
        for (expr, expected) in [
            ("$lowercase(1)", 1),
            ("$uppercase('a', 'b')", 2),
            ("$string('a', true, 'extra')", 3),
            ("$join('a', ',', 'extra')", 3),
            ("$match('abc', 'b')", 2),
            ("$each({}, function($v) { $v }, 'extra')", 3),
        ] {
            let result = JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some("\"abc\""), None);
            assert!(
                matches!(result, Err(Error::T0410ArgumentNotValid(_, actual, _, _)) if actual == expected),
                "{expr} expected T0410 at argument {expected}, got {result:?}"
            );
        }
    }
}
